//! A token with `repo:create`, as a client sees it through `api::router`: it
//! makes repos in its owner's namespace and the groups they own, only where it is
//! held, and reaches nothing by it.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::pat::{
    self, Edit, EditOutcome, GrantError, Lifetime, MAX_PLACES_PER_TOKEN, Selection, TokenRefusal, Widening,
};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CreateIn, Permissions};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::namespaces::{group_of, owned_repo, set_role};
use gitquarry_test_support::{Page, account, send};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// `team` and `team/web`, that alice owns.
struct Env {
    ctx: Arc<AppContext>,
    alice: Uid,
    bob: Uid,
    team: Group,
    web: Group,
}

fn listed(places: &[&Uid]) -> CreateIn {
    CreateIn::Listed(places.iter().map(|&uid| uid.clone()).collect())
}

fn grant(scopes: &[ApiScope], create_in: CreateIn, adds_created: bool) -> ApiGrant {
    let permissions = Permissions {
        create_in: Some(create_in),
        adds_created,
        ..Permissions::from(scopes.iter().copied().collect::<BTreeSet<_>>())
    };
    permissions.into()
}

fn creates(create_in: CreateIn) -> ApiGrant {
    grant(&[ApiScope::RepoCreate], create_in, false)
}

impl Env {
    async fn new(dir: &Path) -> Env {
        let ctx = Arc::new(gitquarry_test_support::ctx(dir));
        let alice = account(&ctx, "alice", None).await.uid;
        let bob = account(&ctx, "bob", None).await.uid;
        let team = group_of(&ctx, &alice, "team", None).await;
        let web = group_of(&ctx, &alice, "web", Some(&team)).await;
        Env {
            ctx,
            alice,
            bob,
            team,
            web,
        }
    }

    async fn make_admin(&self, username: &str) {
        let backend = self.ctx.backend();
        let (user, etag) = access::get_user(backend.as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        let mut user = user.unwrap();
        user.is_admin = true;
        let _ = access::put_user(backend.as_ref(), &self.ctx.cipher, &user, etag.as_deref())
            .await
            .unwrap();
    }

    async fn try_token(&self, owner: &Uid, grant: ApiGrant) -> anyhow::Result<(PersonalAccessToken, String)> {
        let made = pat::create_api(&self.ctx, owner, "maker", BTreeMap::new(), grant, Lifetime::Default).await;
        made.map(Option::unwrap)
    }

    async fn token(&self, owner: &Uid, grant: ApiGrant) -> String {
        self.try_token(owner, grant).await.unwrap().1
    }

    async fn call(&self, method: Method, uri: &str, secret: &str, body: String) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(format!("/_api/v1{uri}"))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(Body::from(body))
            .unwrap();
        send(&app, request).await
    }

    async fn get(&self, uri: &str, secret: &str) -> Page {
        self.call(Method::GET, uri, secret, String::new()).await
    }

    /// How `secret` is answered to a repo in `namespace`, with a dry run told the
    /// same first, and whether the repo is there afterwards told the same too.
    async fn create(&self, secret: &str, namespace: Option<&str>, name: &str) -> StatusCode {
        let body = json!({ "namespace": namespace, "name": name }).to_string();
        let dry = self
            .call(Method::POST, "/repos?dry_run=true", secret, body.clone())
            .await;
        let page = self.call(Method::POST, "/repos", secret, body).await;
        assert_eq!(dry.status.is_success(), page.status.is_success(), "{}", dry.body);
        if page.status == StatusCode::CREATED {
            assert_eq!(parsed(&page)["permission"], Value::Null, "{}", page.body);
        }
        page.status
    }

    async fn exists(&self, name: &str) -> bool {
        let uid = settings::resolve_repo_name(self.ctx.backend().as_ref(), &self.ctx.cipher, name).await;
        uid.unwrap().is_some()
    }
}

fn parsed(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap()
}

fn refused(made: anyhow::Result<(PersonalAccessToken, String)>) -> GrantError {
    *made.unwrap_err().downcast_ref().unwrap()
}

#[tokio::test]
async fn a_token_creates_where_its_owner_owns_the_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    // Hers through `team`, although somebody else runs it from inside.
    set_role(ctx, &env.web, "bob", Some("owner")).await;
    set_role(ctx, &env.web, "alice", None).await;
    group_of(ctx, &env.bob, "other", None).await;
    let secret = env.token(&env.alice, creates(CreateIn::Own)).await;

    assert_eq!(env.create(&secret, None, "mine").await, StatusCode::CREATED);
    assert_eq!(env.create(&secret, Some("team"), "app").await, StatusCode::CREATED);
    assert_eq!(env.create(&secret, Some("team/web"), "site").await, StatusCode::CREATED);
    for name in ["alice/mine", "team/app", "team/web/site"] {
        assert!(env.exists(name).await, "{name}");
    }
    let taken = env.create(&secret, Some("team"), "app").await;
    assert_eq!(taken, StatusCode::CONFLICT);

    // Bob's, bob's group, and none at all are told apart by nothing.
    let mut answers = BTreeSet::new();
    for namespace in ["bob", "other", "nothing"] {
        let body = json!({ "namespace": namespace, "name": "x" }).to_string();
        let page = env.call(Method::POST, "/repos", &secret, body).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
        answers.insert(page.body.replace(namespace, "NAME"));
        assert!(!env.exists(&format!("{namespace}/x")).await);
    }
    assert_eq!(answers.len(), 1, "{answers:?}");
}

#[tokio::test]
async fn only_an_owner_of_the_group_creates_in_it_and_only_while_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let secret = env.token(&env.bob, creates(CreateIn::Own)).await;
    for (role, expected) in [
        (Some("developer"), StatusCode::FORBIDDEN),
        (Some("maintainer"), StatusCode::FORBIDDEN),
        (Some("owner"), StatusCode::CREATED),
        (Some("maintainer"), StatusCode::FORBIDDEN),
        (None, StatusCode::FORBIDDEN),
    ] {
        set_role(&env.ctx, &env.team, "bob", role).await;
        assert_eq!(env.create(&secret, Some("team"), "app").await, expected, "{role:?}");
    }
}

/// `repo:admin` always meant creating anywhere, for an instance admin only: the
/// owner of a group gets nothing new from the tokens they have.
#[tokio::test]
async fn a_token_with_repo_admin_creates_only_for_an_instance_admin() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let repo = owned_repo(&env.ctx, "alice/seed").await;
    let named = BTreeMap::from([(repo.uid, Permission::Owner)]);
    let scopes = BTreeSet::from([ApiScope::RepoAdmin]);
    let grant = ApiGrant {
        scopes: scopes.clone(),
        ..ApiGrant::default()
    };
    let made = pat::create_api(&env.ctx, &env.alice, "admin", named, grant, Lifetime::Default).await;
    let (token, secret) = made.unwrap().unwrap();
    for older in [false, true] {
        if older {
            let backend = env.ctx.backend();
            gitquarry_test_support::stored_by_names(
                backend.as_ref(),
                &env.ctx.cipher,
                &token.uid,
                &[ApiScope::RepoAdmin],
            )
            .await;
        }
        for namespace in [None, Some("team")] {
            assert_eq!(env.create(&secret, namespace, "x").await, StatusCode::FORBIDDEN);
        }
    }
    env.make_admin("alice").await;
    assert_eq!(env.create(&secret, Some("bob"), "x").await, StatusCode::CREATED);
}

/// A leaked token of an instance admin that only creates is worth no more than
/// one of anybody's.
#[tokio::test]
async fn an_instance_admin_gives_repo_create_no_more_namespaces() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    env.make_admin("bob").await;
    let secret = env.token(&env.bob, creates(CreateIn::Own)).await;
    assert_eq!(env.create(&secret, None, "own").await, StatusCode::CREATED);
    for namespace in ["alice", "team"] {
        assert_eq!(
            env.create(&secret, Some(namespace), "x").await,
            StatusCode::FORBIDDEN,
            "{namespace}"
        );
    }
    let elsewhere = env.try_token(&env.bob, creates(listed(&[&env.team.uid]))).await;
    assert_eq!(refused(elsewhere), GrantError::UnknownPlaceToCreate);
}

#[tokio::test]
async fn a_token_held_to_some_places_creates_in_those_and_inside_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    group_of(ctx, &env.alice, "teams", None).await;
    let api = group_of(ctx, &env.alice, "api", Some(&env.web)).await;
    for (place, open) in [
        (&env.alice, vec!["alice"]),
        (&env.team.uid, vec!["team", "team/web", "team/web/api"]),
        (&env.web.uid, vec!["team/web", "team/web/api"]),
        (&api.uid, vec!["team/web/api"]),
    ] {
        let secret = env.token(&env.alice, creates(listed(&[place]))).await;
        for namespace in ["alice", "team", "team/web", "team/web/api", "teams"] {
            let body = json!({ "namespace": namespace, "name": "x" }).to_string();
            let page = env.call(Method::POST, "/repos?dry_run=true", &secret, body).await;
            assert_eq!(
                page.status == StatusCode::OK,
                open.contains(&namespace),
                "{namespace}: {}",
                page.body
            );
        }
        let whoami = parsed(&env.get("/whoami", &secret).await);
        assert_eq!(whoami["token"]["permissions"], json!({ "repo": "create" }));
        assert_eq!(whoami["token"]["create_in"], json!({ "listed": [place] }));
        assert_eq!(whoami["token"]["adds_created"], json!(false));
    }
}

/// The name goes on and the uid doesn't, whoever makes the group again.
#[tokio::test]
async fn a_group_made_again_is_no_place_of_an_older_token() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let gone = group_of(ctx, &env.alice, "gone", None).await;
    let secret = env.token(&env.alice, creates(listed(&[&gone.uid]))).await;
    assert_eq!(env.create(&secret, Some("gone/none"), "x").await, StatusCode::FORBIDDEN);
    group::delete(ctx, "gone", Locale::En).await.unwrap();
    assert_eq!(env.create(&secret, Some("gone"), "x").await, StatusCode::FORBIDDEN);
    group_of(ctx, &env.alice, "gone", None).await;
    assert_eq!(env.create(&secret, Some("gone"), "x").await, StatusCode::FORBIDDEN);

    // As a bucket may hold it where the outer group was made again around one
    // that stayed: its name is inside, and it isn't.
    let web = Group {
        uid: Uid::new(),
        name: "gone/web".to_string(),
        parent: Some(gone.uid.clone()),
        ..Group::default()
    };
    let _ = access::put_group(ctx.backend().as_ref(), &ctx.cipher, &web, None)
        .await
        .unwrap();
    let everywhere = env.token(&env.alice, creates(CreateIn::Own)).await;
    assert_eq!(
        env.create(&everywhere, Some("gone/web"), "x").await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_token_that_only_creates_reaches_nothing_not_even_what_it_makes() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let there = owned_repo(&env.ctx, "alice/there").await.uid;
    let secret = env.token(&env.alice, creates(CreateIn::Own)).await;
    let body = json!({ "name": "fresh" }).to_string();
    let page = env.call(Method::POST, "/repos", &secret, body).await;
    let fresh = parsed(&page)["uid"].as_str().unwrap().to_string();

    for uid in [fresh.as_str(), there.as_str()] {
        for path in ["", "/tree", "/commits", "/merges", "/releases"] {
            let page = env.get(&format!("/repos/{uid}{path}"), &secret).await;
            assert!(
                matches!(page.status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
                "{path}: {}",
                page.body
            );
        }
        let rename = env
            .call(Method::PATCH, &format!("/repos/{uid}"), &secret, "{}".to_string())
            .await;
        assert!(!rename.status.is_success(), "{}", rename.body);
        let body = json!({ "repos": [uid] }).to_string();
        let added = env.call(Method::POST, "/tokens/self/repos", &secret, body).await;
        assert_eq!(added.status, StatusCode::FORBIDDEN, "{}", added.body);
    }
    for uri in ["/repos", "/repos?full_name=alice/fresh", "/search?type=repos&q=fresh"] {
        let page = env.get(uri, &secret).await;
        assert!(!page.body.contains(&fresh), "{uri}: {}", page.body);
    }
}

#[tokio::test]
async fn a_token_that_adds_what_it_creates_works_on_that_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let there = owned_repo(&env.ctx, "alice/there").await.uid;
    let agent = grant(&[ApiScope::RepoCreate, ApiScope::RepoWrite], CreateIn::Own, true);
    let secret = env.token(&env.alice, agent).await;
    let body = json!({ "namespace": "team", "name": "app" }).to_string();
    let page = env.call(Method::POST, "/repos", &secret, body).await;
    let made = parsed(&page)["uid"].as_str().unwrap().to_string();

    let add = async |uid: &str| {
        let body = json!({ "repos": [uid] }).to_string();
        env.call(Method::POST, "/tokens/self/repos", &secret, body).await.status
    };
    assert_eq!(
        env.get(&format!("/repos/{made}"), &secret).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(add(there.as_str()).await, StatusCode::NOT_FOUND);
    assert_eq!(add(&made).await, StatusCode::OK);
    let repo = parsed(&env.get(&format!("/repos/{made}"), &secret).await);
    assert_eq!(repo["permission"], "developer");
    assert_eq!(
        env.get(&format!("/repos/{there}"), &secret).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_token_is_made_with_somewhere_to_create_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let other = group_of(&env.ctx, &env.bob, "other", None).await;
    let nowhere = ApiGrant {
        create_in: None,
        ..creates(CreateIn::Own)
    };
    let many: BTreeSet<Uid> = (0..=MAX_PLACES_PER_TOKEN).map(|_| Uid::new()).collect();
    for (grant, expected) in [
        (nowhere, GrantError::NoPlaceToCreate),
        (creates(listed(&[])), GrantError::NoPlaceToCreate),
        (
            creates(CreateIn::Listed(many)),
            GrantError::PlaceCount {
                max: MAX_PLACES_PER_TOKEN,
            },
        ),
        (creates(listed(&[&other.uid])), GrantError::UnknownPlaceToCreate),
        (creates(listed(&[&env.bob])), GrantError::UnknownPlaceToCreate),
        (creates(listed(&[&Uid::new()])), GrantError::UnknownPlaceToCreate),
        // With no repo, a scope on repos does nothing unless the token gets some.
        (
            grant(&[ApiScope::RepoCreate, ApiScope::RepoWrite], CreateIn::Own, false),
            GrantError::NoRepoForScope,
        ),
        (
            grant(&[ApiScope::RepoAdmin], CreateIn::Instance, true),
            GrantError::NoRepoForScope,
        ),
    ] {
        assert_eq!(refused(env.try_token(&env.alice, grant).await), expected);
    }
}

#[tokio::test]
async fn a_token_covers_creating_in_the_places_it_has_and_inside_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let made = async |create_in| env.try_token(&env.alice, creates(create_in)).await.unwrap().0;
    let own = made(CreateIn::Own).await;
    let team = made(listed(&[&env.team.uid])).await;
    let web = made(listed(&[&env.web.uid])).await;
    let mine = made(listed(&[&env.alice])).await;
    let covers = async |outer, inner| pat::covers_with_groups(&env.ctx, outer, inner).await.unwrap();
    for (outer, inner, expected) in [
        (&own, &own, true),
        (&own, &team, true),
        (&own, &mine, true),
        (&team, &web, true),
        (&team, &own, false),
        (&web, &team, false),
        (&team, &mine, false),
        (&mine, &team, false),
    ] {
        assert_eq!(covers(outer, inner).await, expected, "{:?} {:?}", outer.api, inner.api);
    }
}

#[tokio::test]
async fn an_edit_that_lets_a_token_create_elsewhere_gives_it_more() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (token, _) = env
        .try_token(&env.alice, creates(listed(&[&env.web.uid])))
        .await
        .unwrap();
    let edit = async |permissions: Permissions, widening: Widening<'_>| {
        let change = Edit {
            permissions: Some(permissions),
            ..Edit::default()
        };
        pat::edit(&env.ctx, &env.alice, token.uid.as_str(), &change, widening)
            .await
            .unwrap()
    };
    let to = |create_in: CreateIn, adds_created| Permissions {
        create_in: Some(create_in),
        adds_created,
        ..Permissions::from(BTreeSet::from([ApiScope::RepoCreate]))
    };
    for wider in [
        to(CreateIn::Own, false),
        to(listed(&[&env.team.uid]), false),
        to(listed(&[&env.web.uid]), true),
    ] {
        let outcome = edit(wider, Widening::Refused).await;
        assert!(matches!(outcome, EditOutcome::Widens(_)), "{outcome:?}");
    }
    // Another token gives no place it doesn't have.
    let scopes = [ApiScope::RepoCreate, ApiScope::AccountWrite];
    let (editor, _) = env
        .try_token(&env.alice, grant(&scopes, listed(&[&env.web.uid]), false))
        .await
        .unwrap();
    let outcome = edit(to(CreateIn::Own, false), Widening::ByToken(&editor)).await;
    assert!(
        matches!(outcome, EditOutcome::Denied(TokenRefusal::Reach)),
        "{outcome:?}"
    );
    let outcome = edit(to(listed(&[&env.bob]), false), Widening::Confirmed).await;
    assert!(matches!(outcome, EditOutcome::Refused(_)), "{outcome:?}");
    let outcome = edit(to(listed(&[&env.team.uid]), false), Widening::Confirmed).await;
    assert!(matches!(outcome, EditOutcome::Edited(_)), "{outcome:?}");
}

/// The API only names scopes, so an edit there must not take `repo:create` out of
/// the places it is held to.
#[tokio::test]
async fn an_edit_through_the_api_keeps_where_a_token_creates() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let place = listed(&[&env.team.uid]);
    let both = [ApiScope::RepoCreate, ApiScope::AccountRead];
    let (token, _) = env
        .try_token(&env.alice, grant(&both, place.clone(), false))
        .await
        .unwrap();
    let wide = [ApiScope::RepoCreate, ApiScope::AccountWrite];
    let editor = env.token(&env.alice, grant(&wide, CreateIn::Own, true)).await;
    let body = json!({ "scopes": ["repo:create"] }).to_string();
    let page = env
        .call(Method::PATCH, &format!("/tokens/{}", token.uid), &editor, body)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let edited = parsed(&page);
    assert_eq!(edited["permissions"], json!({ "repo": "create" }));
    assert_eq!(edited["create_in"], json!(place));
    assert_eq!(edited["adds_created"], json!(false));
}

#[tokio::test]
async fn a_token_in_a_group_reaches_what_it_creates_there() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let selection = Selection {
        namespaces: BTreeMap::from([(env.team.uid.clone(), Permission::Reporter)]),
        ..Selection::default()
    };
    let grant = grant(&[ApiScope::RepoCreate, ApiScope::RepoWrite], CreateIn::Own, false);
    let made = pat::create_over(&env.ctx, &env.alice, "maker", selection, Some(grant), Lifetime::Default).await;
    let secret = made.unwrap().unwrap().1;
    for (namespace, expected) in [("team", json!("reporter")), ("alice", Value::Null)] {
        let body = json!({ "namespace": namespace, "name": "app" }).to_string();
        let page = env.call(Method::POST, "/repos", &secret, body).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        assert_eq!(parsed(&page)["permission"], expected, "{namespace}");
    }
}
