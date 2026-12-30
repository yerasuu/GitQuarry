//! A token over a group or its owner's personal namespace, as a client sees it
//! through `api::router`: it reaches the repos there, those to come included, and
//! none that left, was left there by somebody else, or its owner can't reach.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::pat::{self, Lifetime, Selection};
use gitquarry_core::auth::entities::Permission::{Developer, Owner, Reporter};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group, GroupIndexes, Permission};
use gitquarry_core::auth::token_permissions::{CreateIn, Permissions, Within};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{audit, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::bucket_reads::{BucketCalls, Call};
use gitquarry_test_support::namespaces::{group_of, move_repo, owned_repo, set_role, stored_group};
use gitquarry_test_support::{Page, Work, account, git, send};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// `team` and `team/web`, that alice owns and bob develops in.
struct Env {
    ctx: Arc<AppContext>,
    alice: Uid,
    bob: Uid,
    team: Group,
    web: Group,
}

impl Env {
    async fn new(dir: &Path) -> Env {
        let ctx = Arc::new(gitquarry_test_support::ctx(dir));
        let alice = account(&ctx, "alice", None).await.uid;
        let bob = account(&ctx, "bob", None).await.uid;
        let team = group_of(&ctx, &alice, "team", None).await;
        set_role(&ctx, &team, "bob", Some("developer")).await;
        let web = group_of(&ctx, &alice, "web", Some(&team)).await;
        Env {
            ctx,
            alice,
            bob,
            team,
            web,
        }
    }

    /// The secret of a token of bob's that writes, with `paths` of the repos
    /// there.
    async fn token(
        &self,
        repos: &[(&Uid, Permission)],
        places: &[(&Uid, Permission)],
        paths: &[(&Uid, &str)],
    ) -> String {
        let ceilings = |of: &[(&Uid, Permission)]| of.iter().map(|(uid, ceiling)| ((*uid).clone(), *ceiling)).collect();
        let selection = Selection {
            repos: ceilings(repos),
            namespaces: ceilings(places),
        };
        let paths = paths
            .iter()
            .map(|(uid, path)| ((*uid).clone(), BTreeSet::from([(*path).to_string()])));
        let grant = ApiGrant {
            scopes: BTreeSet::from([ApiScope::RepoWrite, ApiScope::TrackerWrite, ApiScope::AccountRead]),
            paths: paths.collect(),
            ..ApiGrant::default()
        };
        let made = pat::create_over(&self.ctx, &self.bob, "agent", selection, Some(grant), Lifetime::Default).await;
        made.unwrap().unwrap().1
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

    async fn get(&self, uri: &str, secret: &str) -> Value {
        let page = self.call(Method::GET, uri, secret, String::new()).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        serde_json::from_str(&page.body).unwrap()
    }

    /// What `secret` may do on the repo, and that listing, lookup by name, search
    /// and the repo itself all tell the same.
    async fn permission(&self, repo: &Uid, name: &str, secret: &str) -> Option<String> {
        let page = self
            .call(Method::GET, &format!("/repos/{repo}"), secret, String::new())
            .await;
        let permission = match page.status {
            StatusCode::OK => serde_json::from_str::<Value>(&page.body).unwrap()["permission"].take(),
            status => {
                assert_eq!(status, StatusCode::NOT_FOUND, "{}", page.body);
                Value::Null
            }
        };
        let slug = name.rsplit('/').next().unwrap();
        for uri in [
            "/repos".to_string(),
            format!("/repos?full_name={name}"),
            format!("/search?type=repos&q={slug}"),
        ] {
            let found = names(&self.get(&uri, secret).await).contains(name);
            assert_eq!(found, !permission.is_null(), "{uri}");
        }
        permission.as_str().map(str::to_string)
    }
}

fn names(body: &Value) -> BTreeSet<String> {
    let items = body["items"].as_array().unwrap();
    items
        .iter()
        .map(|item| item["full_name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_token_over_a_group_reaches_its_repos_as_they_come_and_go() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let before = owned_repo(ctx, "team/before").await;
    let secret = env.token(&[], &[(&env.team.uid, Owner)], &[]).await;
    let inside = env.token(&[], &[(&env.web.uid, Reporter)], &[]).await;
    let after = owned_repo(ctx, "team/after").await;
    let nested = owned_repo(ctx, "team/web/nested").await;
    let api = group_of(ctx, &env.alice, "api", Some(&env.web)).await;
    let deep = owned_repo(ctx, "team/web/api/deep").await;
    assert_eq!(api.parent.as_ref(), Some(&env.web.uid));
    // Being in a group with another name that starts the same is nothing.
    group_of(ctx, &env.bob, "teams", None).await;
    let elsewhere = owned_repo(ctx, "teams/app").await;
    let own = owned_repo(ctx, "bob/own").await;

    let developer = Some("developer".to_string());
    for (repo, name) in [
        (&before, "team/before"),
        (&after, "team/after"),
        (&nested, "team/web/nested"),
        (&deep, "team/web/api/deep"),
    ] {
        assert_eq!(env.permission(&repo.uid, name, &secret).await, developer, "{name}");
    }
    for (repo, name) in [(&elsewhere, "teams/app"), (&own, "bob/own")] {
        assert_eq!(env.permission(&repo.uid, name, &secret).await, None, "{name}");
    }
    let reporter = Some("reporter".to_string());
    for (repo, name, held) in [
        (&after, "team/after", None),
        (&nested, "team/web/nested", reporter.clone()),
        (&deep, "team/web/api/deep", reporter),
    ] {
        assert_eq!(env.permission(&repo.uid, name, &inside).await, held, "{name}");
    }

    move_repo(ctx, &after, "team/after", "alice/after").await;
    assert_eq!(env.permission(&after.uid, "alice/after", &secret).await, None);
    move_repo(ctx, &elsewhere, "teams/app", "team/app").await;
    assert_eq!(env.permission(&elsewhere.uid, "team/app", &secret).await, developer);
    repo::delete(ctx, &before, "team/before").await.unwrap();
    assert_eq!(env.permission(&before.uid, "team/before", &secret).await, None);
}

#[tokio::test]
async fn the_owner_leaves_no_token_behind_in_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let app = owned_repo(ctx, "team/app").await;
    let nested = owned_repo(ctx, "team/web/nested").await;
    let secret = env.token(&[], &[(&env.team.uid, Developer)], &[]).await;
    let held = async || env.permission(&app.uid, "team/app", &secret).await;
    assert_eq!(held().await.as_deref(), Some("developer"));

    for (role, expected) in [
        ("owner", Some("developer")),
        ("reporter", Some("reporter")),
        ("guest", None),
    ] {
        set_role(ctx, &env.team, "bob", Some(role)).await;
        assert_eq!(held().await.as_deref(), expected, "{role}");
    }
    // What is left is bob's, by a grant and by a subgroup, and not the token's.
    let _ = repo::set_permission(ctx, &app.uid, "bob", Some(Owner), Locale::En)
        .await
        .unwrap();
    set_role(ctx, &env.web, "bob", Some("owner")).await;
    set_role(ctx, &env.team, "bob", None).await;
    assert_eq!(held().await, None);
    assert_eq!(env.permission(&nested.uid, "team/web/nested", &secret).await, None);
    let whoami = env.get("/whoami", &secret).await;
    assert_eq!(whoami["token"]["namespaces"][0]["namespace"], Value::Null);
}

/// The names go on and the uids don't: what whoever had them left behind isn't
/// part of what the name is now, nor is the new group part of the old token.
#[tokio::test]
async fn a_reused_name_joins_no_repo_to_a_place() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let other = group_of(ctx, &env.bob, "other", None).await;
    let left = owned_repo(ctx, "other/left").await;
    let old = env.token(&[], &[(&other.uid, Owner)], &[]).await;
    assert!(env.permission(&left.uid, "other/left", &old).await.is_some());

    // As a bucket holds it where the name was taken before anyone looked at
    // what was left under it.
    let backend = ctx.backend();
    let again = Group {
        uid: Uid::new(),
        ..other.clone()
    };
    group::delete(ctx, "other", Locale::En).await.unwrap();
    let _ = access::put_group(backend.as_ref(), &ctx.cipher, &again, None)
        .await
        .unwrap();
    let _ = again.claim_uid(backend.as_ref(), &ctx.cipher).await.unwrap();
    assert_eq!(stored_group(ctx, "other").await.uid, again.uid);
    let new = env.token(&[], &[(&again.uid, Owner)], &[]).await;
    let made = owned_repo(ctx, "other/made").await;

    assert_eq!(env.permission(&left.uid, "other/left", &new).await, None);
    assert_eq!(
        env.permission(&made.uid, "other/made", &new).await.as_deref(),
        Some("developer")
    );
    for (repo, name) in [(&left, "other/left"), (&made, "other/made")] {
        assert_eq!(env.permission(&repo.uid, name, &old).await, None, "{name}");
    }
}

#[tokio::test]
async fn a_personal_namespace_holds_what_its_account_owns_there() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let secret = env.token(&[], &[(&env.bob, Reporter)], &[]).await;
    let own = owned_repo(ctx, "bob/own").await;
    let shared = owned_repo(ctx, "alice/shared").await;
    let _ = repo::set_permission(ctx, &shared.uid, "bob", Some(Owner), Locale::En)
        .await
        .unwrap();
    let app = owned_repo(ctx, "team/app").await;

    let held = async || env.permission(&own.uid, "bob/own", &secret).await;
    assert_eq!(held().await.as_deref(), Some("reporter"));
    for (repo, name) in [(&shared, "alice/shared"), (&app, "team/app")] {
        assert_eq!(env.permission(&repo.uid, name, &secret).await, None, "{name}");
    }

    // Handed to somebody else, or with nobody on record, under the same name.
    for owner in [Some(OwnerRef::User(env.alice.clone())), None] {
        let backend = ctx.backend();
        let (config, etag) = settings::find_repo_config(backend.as_ref(), own.uid.as_str(), &ctx.cipher)
            .await
            .unwrap()
            .unwrap();
        let config = settings_with(config, owner);
        let _ = settings::put_repo_config(backend.as_ref(), own.uid.as_str(), &config, Some(&etag), &ctx.cipher)
            .await
            .unwrap();
        assert_eq!(held().await, None);
    }
}

fn settings_with(
    config: gitquarry_core::storage::entities::RepoConfig,
    owner: Option<OwnerRef>,
) -> gitquarry_core::storage::entities::RepoConfig {
    gitquarry_core::storage::entities::RepoConfig { owner, ..config }
}

/// Moving a repo into a place of the token's opens no more of it, wherever the
/// token could reach the rest: files, the whole tree or what spans it.
#[tokio::test]
async fn a_path_list_still_confines_the_token_once_its_repo_is_moved_into_a_place() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let app = owned_repo(ctx, "bob/app").await;
    let work = Work::new().await;
    let head = work
        .commit(&[("src/a.txt", "one\n"), ("b.txt", "two\n")], "first")
        .await;
    // The default branch takes no commit from anybody.
    git(work.path(), &["branch", "topic"]).await;
    work.push(&app, "refs/heads/main").await;
    let secret = env
        .token(
            &[(&app.uid, Developer)],
            &[(&env.team.uid, Owner)],
            &[(&app.uid, "src")],
        )
        .await;
    let whole = env.token(&[], &[(&env.team.uid, Owner)], &[]).await;
    let read = async |path: &str| {
        let uri = format!("/repos/{}/blob?path={path}", app.uid);
        env.call(Method::GET, &uri, &secret, String::new()).await.status
    };
    let commit = async |path: &str| {
        let body = json!({
            "branch": "topic",
            "base_sha": head,
            "message": "second",
            "changes": [{ "op": "delete", "path": path }],
        });
        let uri = format!("/repos/{}/commits?dry_run=true", app.uid);
        env.call(Method::POST, &uri, &secret, body.to_string()).await
    };
    let paths = async || env.get("/whoami", &secret).await["repos"]["items"][0]["paths"].take();

    for (from, to) in [
        ("bob/app", "team/app"),
        ("team/app", "team/web/app"),
        ("team/web/app", "bob/app"),
    ] {
        for uri in ["tree", "merges", "releases"] {
            let uri = format!("/repos/{}/{uri}", app.uid);
            let page = env.call(Method::GET, &uri, &secret, String::new()).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{from} {uri}: {}", page.body);
        }
        assert_eq!(read("src/a.txt").await, StatusCode::OK, "{from}");
        assert_eq!(read("b.txt").await, StatusCode::FORBIDDEN, "{from}");
        let written = commit("src/a.txt").await;
        assert!(written.status.is_success(), "{from}: {}", written.body);
        assert_eq!(commit("b.txt").await.status, StatusCode::FORBIDDEN, "{from}");
        assert_eq!(paths().await, json!(["src"]), "{from}");
        move_repo(ctx, &app, from, to).await;
    }
    move_repo(ctx, &app, "bob/app", "team/app").await;
    let uri = format!("/repos/{}/blob?path=b.txt", app.uid);
    let page = env.call(Method::GET, &uri, &whole, String::new()).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

/// A repo named by itself as well has the higher of the two ceilings.
#[tokio::test]
async fn a_place_takes_nothing_from_a_repo_named_whole() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let app = owned_repo(&env.ctx, "team/app").await;
    for (named, place) in [(Developer, Reporter), (Reporter, Developer)] {
        let secret = env.token(&[(&app.uid, named)], &[(&env.team.uid, place)], &[]).await;
        let held = env.permission(&app.uid, "team/app", &secret).await;
        assert_eq!(held.as_deref(), Some("developer"), "{named:?} {place:?}");
        let listed = env.get("/repos", &secret).await;
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn whoami_and_tokens_tell_the_places() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let places = [(&env.team.uid, Developer), (&env.bob, Reporter)];
    let secret = env.token(&[], &places, &[]).await;

    let whoami = env.get("/whoami", &secret).await;
    assert_eq!(whoami["repos"]["items"], json!([]));
    let told = whoami["token"]["namespaces"].as_array().unwrap();
    let told: BTreeMap<_, _> = told
        .iter()
        .map(|place| (place["uid"].as_str().unwrap(), place))
        .collect();
    let (team, bob) = (env.team.uid.as_str(), env.bob.as_str());
    assert_eq!(
        *told[team],
        json!({ "uid": team, "kind": "group", "namespace": "team", "ceiling": "developer" })
    );
    assert_eq!(
        *told[bob],
        json!({ "uid": bob, "kind": "user", "namespace": "bob", "ceiling": "reporter" })
    );

    let token = &env.get("/tokens", &secret).await["items"][0];
    assert_eq!(token["repos"], json!([]));
    assert_eq!(token["namespaces"].as_array().unwrap().len(), 2);
}

/// Pages go by uid over the repos named and those of the places alike.
#[tokio::test]
async fn a_listing_pages_over_the_repos_of_a_place() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let named = owned_repo(&env.ctx, "bob/named").await;
    let mut expected = BTreeSet::from(["bob/named".to_string()]);
    for n in 0..4 {
        let name = format!("team/{}repo{n}", if n % 2 == 0 { "web/" } else { "" });
        owned_repo(&env.ctx, &name).await;
        expected.insert(name);
    }
    let places = [(&env.team.uid, Developer), (&env.web.uid, Developer)];
    let secret = env.token(&[(&named.uid, Reporter)], &places, &[]).await;

    for uri in ["/repos?limit=2", "/search?type=repos&q=e&limit=2"] {
        let mut found = Vec::new();
        let mut next = uri.to_string();
        loop {
            let page = env.get(&next, &secret).await;
            found.extend(names(&page));
            let Some(cursor) = page["next_cursor"].as_str() else {
                break;
            };
            next = format!("{uri}&cursor={cursor}");
        }
        assert_eq!(found.len(), expected.len(), "{uri}: {found:?}");
        assert_eq!(found.into_iter().collect::<BTreeSet<_>>(), expected, "{uri}");
    }
}

/// A repo the token makes is its own at once in a place of its, and waits to be
/// added anywhere else.
#[tokio::test]
async fn a_repo_made_in_a_place_answers_what_the_token_may_do_there() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    gitquarry_test_support::user(ctx, "root", true).await;
    let (root, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "root")
        .await
        .unwrap();
    let root = root.unwrap().uid;
    set_role(ctx, &env.team, "root", Some("owner")).await;
    let selection = Selection {
        namespaces: BTreeMap::from([(env.team.uid.clone(), Developer)]),
        ..Selection::default()
    };
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoAdmin]),
        ..ApiGrant::default()
    };
    let made = pat::create_over(ctx, &root, "agent", selection, Some(grant), Lifetime::Default).await;
    let secret = made.unwrap().unwrap().1;

    for (namespace, permission) in [("team", json!("developer")), ("root", Value::Null)] {
        let body = json!({ "name": "made", "namespace": namespace });
        let page = env.call(Method::POST, "/repos", &secret, body.to_string()).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        let made: Value = serde_json::from_str(&page.body).unwrap();
        assert_eq!(made["permission"], permission, "{namespace}");
        let uid = Uid::from(made["uid"].as_str().unwrap().to_string());
        let held = env.permission(&uid, &format!("{namespace}/made"), &secret).await;
        assert_eq!(held.as_deref(), permission.as_str(), "{namespace}");
    }
}

/// Each entry tells on its own all the token may do from then on, the places it
/// names included, whichever token changed it.
#[tokio::test]
async fn the_audit_says_all_a_token_may_do_once_edited_or_renewed() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let repo = owned_repo(ctx, "alice/proj").await.uid;
    let selection = Selection {
        repos: BTreeMap::from([(repo.clone(), Reporter)]),
        namespaces: BTreeMap::from([(env.alice.clone(), Reporter), (env.team.uid.clone(), Developer)]),
    };
    let scopes = [ApiScope::RepoWrite, ApiScope::RepoCreate, ApiScope::AccountWrite];
    let grant = |places: CreateIn| ApiGrant {
        create_in: Some(places),
        adds_created: true,
        ..ApiGrant::from(Permissions::from(BTreeSet::from(scopes)))
    };
    let make = async |label, places, days| {
        let made = pat::create_over(
            ctx,
            &env.alice,
            label,
            selection.clone(),
            Some(grant(places)),
            Lifetime::Days(days),
        );
        made.await.unwrap().unwrap()
    };
    let gone = group_of(ctx, &env.alice, "gone", None).await.uid;
    let places = BTreeSet::from([env.team.uid.clone(), gone.clone()]);
    let (token, _) = make("agent", CreateIn::Listed(places), 20).await;
    let (caller, secret) = make("caller", CreateIn::Own, 30).await;
    group::delete(ctx, "gone", Locale::En).await.unwrap();

    for (action, method, uri, body, changed) in [
        (
            "pat.edit",
            Method::PATCH,
            "",
            json!({ "label": "ci" }),
            r#"label: "agent" -> "ci""#,
        ),
        (
            "pat.renew",
            Method::POST,
            "/renew",
            json!({ "days": 25 }),
            "expires_at: ",
        ),
        (
            "pat.renew",
            Method::POST,
            "/renew",
            json!({ "days": 5 }),
            "expires_at: ",
        ),
    ] {
        let uri = format!("/tokens/{}{uri}", token.uid);
        let page = env.call(method, &uri, &secret, body.to_string()).await;
        assert_eq!(page.status, StatusCode::OK, "{action}: {}", page.body);

        let trail = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
        let entry = &trail[0];
        assert_eq!((entry.action.as_str(), entry.actor.as_str()), (action, "alice"));
        let detail = entry.detail.as_deref().unwrap();
        let stored = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, token.uid.as_str()).await;
        let stored = stored.unwrap().unwrap();
        let mut listed = [
            format!("{}(\"team\")", env.team.uid),
            // A group that is gone has no name left to give.
            gone.to_string(),
        ];
        listed.sort();
        let mut named = [
            format!("{}(\"alice\"):reporter", env.alice),
            format!("{}(\"team\"):developer", env.team.uid),
        ];
        named.sort();
        let expiry = stored.expires_at.as_deref().unwrap();
        for part in [
            format!("token={} owner={} widened=", token.uid, env.alice),
            format!(" by=token:{} {changed}", caller.uid),
            " kind=api ".to_string(),
            " class=sensitive ".to_string(),
            " permissions=contents:write,merge_requests:write,releases:write,fork:write,repo:create,\
             profile:write,tokens:write,groups:read "
                .to_string(),
            format!(" create_in=[{}] adds_created=true ", listed.join(", ")),
            " packages_in=none groups_in=own ".to_string(),
            format!(" repos=[{repo}:reporter] namespaces=[{}] ", named.join(", ")),
            format!(" expires_at={expiry}"),
        ] {
            assert!(detail.contains(&part), "{action}: no {part:?} in {detail}");
        }
        assert!(!detail.contains(&secret) && !detail.contains(&stored.token_hash));
    }
}

/// Revoking leaves no token to look at, so the entry tells all it could do, and
/// a group that can't be read costs it that name alone.
#[tokio::test]
async fn the_audit_says_all_a_token_could_do_once_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let repo = owned_repo(ctx, "alice/proj").await.uid;
    let selection = Selection {
        repos: BTreeMap::from([(repo.clone(), Reporter)]),
        namespaces: BTreeMap::from([(env.alice.clone(), Reporter), (env.team.uid.clone(), Developer)]),
    };
    let scopes = [ApiScope::RepoWrite, ApiScope::RepoCreate, ApiScope::AccountWrite];
    let grant = ApiGrant {
        create_in: Some(CreateIn::Listed(BTreeSet::from([env.team.uid.clone()]))),
        adds_created: true,
        ..ApiGrant::from(Permissions::from(BTreeSet::from(scopes)))
    };
    let make = async |label| {
        let grant = Some(grant.clone());
        let made = pat::create_over(ctx, &env.alice, label, selection.clone(), grant, Lifetime::Default);
        made.await.unwrap().unwrap()
    };
    let (other, _) = make("agent").await;
    let (caller, secret) = make("caller").await;

    let backend = ctx.backend();
    for (uri, token, team_is_readable) in [(other.uid.as_str(), &other, true), ("self", &caller, false)] {
        if !team_is_readable {
            let key = ".conf/groups/team.json";
            let (_, etag) = backend.get(key).await.unwrap();
            assert!(etag.is_some(), "{key} is where the group is");
            let _ = backend
                .put_cas(key, b"damaged".to_vec(), etag.as_deref())
                .await
                .unwrap();
        }
        let uri = format!("/tokens/{uri}");
        let page = env.call(Method::DELETE, &uri, &secret, String::new()).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        let stored = access::get_pat(backend.as_ref(), &ctx.cipher, token.uid.as_str()).await;
        assert!(stored.unwrap().is_none());

        let trail = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
        let entry = trail
            .iter()
            .find(|entry| entry.action == "pat.revoke" && entry.target == token.uid.as_str())
            .unwrap();
        assert_eq!(entry.actor, "alice");
        let detail = entry.detail.as_deref().unwrap();
        let team = if team_is_readable {
            format!("{}(\"team\")", env.team.uid)
        } else {
            env.team.uid.to_string()
        };
        let mut named = [
            format!("{}(\"alice\"):reporter", env.alice),
            format!("{team}:developer"),
        ];
        named.sort();
        for part in [
            format!(
                "token={} owner={} by=token:{}; grant: kind=api ",
                token.uid, env.alice, caller.uid
            ),
            format!(" label={:?} class=sensitive ", token.label),
            " permissions=contents:write,".to_string(),
            format!(" create_in=[{team}] adds_created=true "),
            format!(" repos=[{repo}:reporter] namespaces=[{}] ", named.join(", ")),
            format!(" expires_at={}", token.expires_at.as_deref().unwrap()),
        ] {
            assert!(detail.contains(&part), "no {part:?} in {detail}");
        }
        assert!(!detail.contains(&secret) && !detail.contains(&token.token_hash));
    }
}

/// An instance over the bucket of [`Env`], behind a cache as a server's is, that
/// counts what each request asks the bucket for.
struct Counted {
    server: Env,
    bucket: Arc<BucketCalls>,
}

impl Counted {
    fn over(env: &Env, root: &Path) -> Counted {
        let bucket = BucketCalls::over(env.ctx.backend());
        let config = s3db::CacheConfig::default().with_ttl(std::time::Duration::from_secs(600));
        let ctx = AppContext {
            backend: Arc::new(s3db::CachedBackend::new(bucket.clone(), config)),
            cipher: Arc::clone(&env.ctx.cipher),
            ..gitquarry_test_support::ctx(root)
        };
        let server = Env {
            ctx: Arc::new(ctx),
            alice: env.alice.clone(),
            bob: env.bob.clone(),
            team: env.team.clone(),
            web: env.web.clone(),
        };
        Counted { server, bucket }
    }

    /// The answer, and how many objects it read that are there and that aren't.
    async fn call(&self, method: Method, uri: &str, secret: &str, body: &str) -> (StatusCode, String, usize, usize) {
        self.bucket.take();
        let page = self.server.call(method, uri, secret, body.to_string()).await;
        let (mut found, mut missing) = (0, 0);
        for call in self.bucket.take() {
            if let Call::Get(key) = call {
                match self.server.ctx.backend.get(&key).await.unwrap().1 {
                    Some(_) => found += 1,
                    None => missing += 1,
                }
            }
        }
        (page.status, page.body, found, missing)
    }
}

/// Neither the answer nor what it takes to give it tells a repo the token doesn't
/// reach from none at all, the first time it is asked for or once the caches have
/// seen it.
#[tokio::test]
async fn a_repo_out_of_the_places_costs_the_bucket_what_a_missing_one_does() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let left = group_of(ctx, &env.alice, "left", None).await;
    set_role(ctx, &left, "bob", Some("developer")).await;
    let secret = env
        .token(&[], &[(&env.web.uid, Developer), (&left.uid, Developer)], &[])
        .await;
    set_role(ctx, &left, "bob", None).await;
    let other = group_of(ctx, &env.alice, "other", None).await;
    let nested = group_of(ctx, &env.alice, "nested", Some(&other)).await;
    group_of(ctx, &env.alice, "deep", Some(&nested)).await;
    let mut hidden = Vec::new();
    for name in [
        "alice/app",
        "bob/own",
        "team/app",
        "other/app",
        "other/nested/deep/app",
        "left/app",
    ] {
        hidden.push((name, owned_repo(ctx, name).await.uid));
    }
    let deleted = owned_repo(ctx, "team/web/deleted").await;
    repo::delete(ctx, &deleted, "team/web/deleted").await.unwrap();
    hidden.push(("team/web/deleted", deleted.uid));
    let reached = owned_repo(ctx, "team/web/app").await.uid;

    let counted = Counted::over(&env, &dir.path().join("counted"));
    let view = async |uid: &Uid, of: &str| {
        let uri = format!("/repos/{uid}{of}");
        counted.call(Method::GET, &uri, &secret, "").await
    };
    assert_eq!(view(&reached, "").await.0, StatusCode::OK);
    for of in ["", "/tree", "/merges", "/releases"] {
        let missing = Uid::new();
        let (first, again) = (view(&missing, of).await, view(&missing, of).await);
        assert_eq!(first.0, StatusCode::NOT_FOUND, "{}", first.1);
        for (name, uid) in &hidden {
            assert_eq!(view(uid, of).await, first, "{name}{of}");
            assert_eq!(view(uid, of).await, again, "{name}{of}, again");
        }
    }
    assert_eq!(view(&reached, "").await.0, StatusCode::OK);
}

/// The same of a group that a token would give another.
#[tokio::test]
async fn a_group_out_of_the_places_costs_the_bucket_what_a_missing_one_does() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let ctx = &env.ctx;
    let other = group_of(ctx, &env.alice, "other", None).await;
    let nested = group_of(ctx, &env.alice, "nested", Some(&other)).await;
    let team = || BTreeSet::from([env.team.uid.clone()]);
    let make = async |scopes: &[ApiScope], place: &Uid| {
        let grant = ApiGrant {
            groups: Some(Within::Listed(team())),
            ..ApiGrant::from(Permissions::from(scopes.iter().copied().collect::<BTreeSet<_>>()))
        };
        let selection = Selection {
            namespaces: BTreeMap::from([(place.clone(), Developer)]),
            ..Selection::default()
        };
        let made = pat::create_over(ctx, &env.bob, "agent", selection, Some(grant), Lifetime::Default).await;
        made.unwrap().unwrap()
    };
    let (_, secret) = make(&[ApiScope::RepoRead, ApiScope::AccountWrite], &env.team.uid).await;
    let (agent, _) = make(&[ApiScope::RepoRead, ApiScope::AccountRead], &env.web.uid).await;

    let counted = Counted::over(&env, &dir.path().join("counted"));
    let uri = format!("/tokens/{}?dry_run=true", agent.uid);
    let give = async |body: &Value| counted.call(Method::PATCH, &uri, &secret, &body.to_string()).await;
    let in_repos = |uid: &Uid| json!({ "namespaces": [{ "uid": uid, "ceiling": "reporter" }] });
    let in_groups =
        |uid: &Uid| json!({ "permissions": { "contents": "read", "groups": "read" }, "groups": { "listed": [uid] } });
    for body in [&in_repos as &dyn Fn(&Uid) -> Value, &in_groups] {
        // Fills the caches with what any of these requests reads.
        give(&body(&Uid::new())).await;
        let missing = give(&body(&Uid::new())).await;
        assert_eq!(missing.0, StatusCode::FORBIDDEN, "{}", missing.1);
        for group in [&other, &nested] {
            for _ in 0..2 {
                assert_eq!(give(&body(&group.uid)).await, missing, "{}", group.name);
            }
        }
        for group in [&env.team, &env.web] {
            let given = give(&body(&group.uid)).await;
            assert_eq!(given.0, StatusCode::OK, "{}: {}", group.name, given.1);
        }
    }
}
