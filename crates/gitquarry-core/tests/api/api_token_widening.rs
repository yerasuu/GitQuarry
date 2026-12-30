//! `PATCH /_api/v1/tokens/{token_uid}` by another token, as a client sees it
//! through `api::router`: only by one that could do all the edited one does, and
//! giving more only by one of the owner's, never by the token itself.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Page, account, send};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

struct Env {
    ctx: Arc<AppContext>,
    alice: Uid,
    one: Uid,
    two: Uid,
}

struct Token {
    uid: Uid,
    secret: String,
}

impl Token {
    fn uri(&self) -> String {
        format!("/_api/v1/tokens/{}", self.uid)
    }
}

impl Env {
    async fn new(dir: &Path) -> Env {
        let ctx = Arc::new(gitquarry_test_support::ctx(dir));
        let alice = account(&ctx, "alice", None).await.uid;
        let one = repo(&ctx, "alice/one").await;
        let two = repo(&ctx, "alice/two").await;
        Env { ctx, alice, one, two }
    }

    async fn token(&self, owner: &Uid, scopes: &[ApiScope], repos: &[(&Uid, Permission)], days: u32) -> Token {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            ..ApiGrant::default()
        };
        let repos: BTreeMap<_, _> = repos.iter().map(|(uid, ceiling)| ((*uid).clone(), *ceiling)).collect();
        let made = domain::pat::create_api(&self.ctx, owner, "agent", repos, grant, Lifetime::Days(days)).await;
        let (token, secret) = made.unwrap().unwrap();
        Token { uid: token.uid, secret }
    }

    async fn call(&self, method: Method, uri: &str, token: &Token, body: &str) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {}", token.secret));
        send(&app, request.body(Body::from(body.to_string())).unwrap()).await
    }

    async fn patch(&self, by: &Token, token: &Token, body: &Value) -> Page {
        self.call(Method::PATCH, &token.uri(), by, &body.to_string()).await
    }

    async fn stored(&self, token: &Token) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }

    /// Refused as a dry run and as the edit itself, and nothing is written.
    async fn assert_denied(&self, by: &Token, token: &Token, body: &Value, why: &str) {
        let before = self.stored(token).await;
        for uri in [format!("{}?dry_run=true", token.uri()), token.uri()] {
            let page = self.call(Method::PATCH, &uri, by, &body.to_string()).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{body}: {}", page.body);
            assert!(page.body.contains(why), "{body}: no {why:?} in {}", page.body);
        }
        let after = self.stored(token).await;
        assert_eq!(
            (&after.label, &after.scopes, &after.api, &after.expires_at),
            (&before.label, &before.scopes, &before.api, &before.expires_at),
            "{body}"
        );
    }

    async fn edits(&self) -> Vec<(String, String)> {
        audit::list_recent(&self.ctx.backend(), &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.action == "pat.edit")
            .map(|entry| (entry.actor, entry.detail.unwrap()))
            .collect()
    }
}

async fn repo(ctx: &AppContext, name: &str) -> Uid {
    gitquarry_core::domain::repo::create(ctx, name, None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid
}

const REACH: &str = "leave another reaching anything it doesn't reach itself";
const UNCOVERED: &str = "edit another that reaches anything it doesn't reach itself";
const GIVER: &[ApiScope] = &[ApiScope::AccountWrite, ApiScope::RepoWrite];

/// The other works with the new terms from its next request, by the same
/// secret, and the trail says which token gave them.
#[tokio::test]
async fn a_token_gives_another_what_it_covers_and_the_audit_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (one, two) = (&env.one, &env.two);
    let write = Permission::Developer;
    let giver = env.token(&env.alice, GIVER, &[(one, write), (two, write)], 40).await;
    let agent = env.token(&env.alice, &[ApiScope::RepoRead], &[(one, write)], 30).await;
    let view_two = format!("/_api/v1/repos/{two}");
    assert_eq!(
        env.call(Method::GET, &view_two, &agent, "").await.status,
        StatusCode::NOT_FOUND
    );

    let body = json!({
        "scopes": ["repo:write"],
        "repos": [{ "repo_uid": one, "ceiling": "developer" }, { "repo_uid": two, "ceiling": "reporter" }],
        "expires_days": 35,
    });
    let dry = format!("{}?dry_run=true", agent.uri());
    let page = env.call(Method::PATCH, &dry, &giver, &body.to_string()).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(env.stored(&agent).await.scopes.len(), 1);
    assert!(env.edits().await.is_empty());

    let page = env.patch(&giver, &agent, &body).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer: Value = serde_json::from_str(&page.body).unwrap();
    let write = json!({ "contents": "write", "merge_requests": "write", "releases": "write", "fork": "write" });
    assert_eq!(answer["permissions"], write);
    assert_eq!(answer["repos"].as_array().unwrap().len(), 2);
    let stored = env.stored(&agent).await;
    assert!(
        !page.body.contains(&stored.token_hash) && !page.body.contains("gqpat_"),
        "{}",
        page.body
    );
    assert_eq!(
        env.call(Method::GET, &view_two, &agent, "").await.status,
        StatusCode::OK
    );

    let edits = env.edits().await;
    let [(actor, detail)] = edits.as_slice() else {
        panic!("{edits:?}")
    };
    assert_eq!(actor, "alice");
    for part in [
        format!(
            "token={} owner={} widened=true by=token:{} ",
            agent.uid, env.alice, giver.uid
        ),
        "permissions: contents:read,merge_requests:read,releases:read -> \
         contents:write,merge_requests:write,releases:write,fork:write; "
            .to_string(),
        format!("repo {two}: none -> reporter"),
    ] {
        assert!(detail.contains(&part), "no {part:?} in {detail}");
    }
    for older in ["scopes", "repo:read", "repo:write"] {
        assert!(!detail.contains(older), "{older:?} in {detail}");
    }
    assert!(
        !detail.contains(&giver.secret) && !detail.contains(&stored.token_hash),
        "{detail}"
    );

    // It is named for what it takes as well.
    let page = env.patch(&giver, &agent, &json!({ "scopes": ["repo:read"] })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let by = format!("widened=false by=token:{} ", giver.uid);
    assert!(env.edits().await.iter().any(|(_, detail)| detail.contains(&by)));
}

#[tokio::test]
async fn a_token_gives_nothing_it_does_not_have_whatever_the_body_says() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (one, two) = (&env.one, &env.two);
    let giver = env.token(&env.alice, GIVER, &[(one, Permission::Developer)], 40).await;
    let agent = env
        .token(&env.alice, &[ApiScope::RepoRead], &[(one, Permission::Reporter)], 30)
        .await;
    let repo = |uid: &str, ceiling: &str| json!({ "repo_uid": uid, "ceiling": ceiling });

    for body in [
        json!({ "scopes": ["repo:admin"] }),
        json!({ "scopes": ["repo:merge"] }),
        json!({ "scopes": ["repo:write", "admin:write"] }),
        json!({ "scopes": ["packages:read"], "packages_in": "own" }),
        json!({ "repos": [repo(one.as_str(), "maintainer")] }),
        json!({ "repos": [repo(one.as_str(), "reporter"), repo(two.as_str(), "reporter")] }),
        // One there isn't, and what is no uid, are answered as one it can't see.
        json!({ "repos": [repo(Uid::new().as_str(), "guest")] }),
        json!({ "repos": [repo("../../conf/pat", "guest")] }),
        json!({ "repos": [repo("", "guest")] }),
        json!({ "repos": [repo(env.alice.as_str(), "reporter")] }),
    ] {
        env.assert_denied(&giver, &agent, &body, REACH).await;
    }
    env.assert_denied(
        &giver,
        &agent,
        &json!({ "expires_days": 41 }),
        "lasting longer than itself",
    )
    .await;
    for days in [0_u64, 366, u64::from(u32::MAX), u64::MAX] {
        let page = env.patch(&giver, &agent, &json!({ "expires_days": days })).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{days}: {}", page.body);
    }
    // A secret, an owner, a kind or a cut aren't for a body to say.
    for field in [
        "token_hash",
        "owner_uid",
        "kind",
        "api",
        "permissions",
        "namespaces",
        "renewable_until",
    ] {
        let page = env.patch(&giver, &agent, &json!({ field: null })).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{field}: {}", page.body);
    }
    assert!(env.edits().await.is_empty());
}

#[tokio::test]
async fn a_token_that_may_not_edit_tokens_gives_none_more() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let bob = account(&env.ctx, "bob", None).await.uid;
    let owner = Permission::Owner;
    let agent = env
        .token(&env.alice, &[ApiScope::RepoRead], &[(one, Permission::Reporter)], 30)
        .await;
    let raise = json!({ "scopes": ["repo:write"] });

    let reads = [ApiScope::AccountRead, ApiScope::RepoAdmin];
    let reads = env.token(&env.alice, &reads, &[(one, owner)], 40).await;
    env.assert_denied(&reads, &agent, &raise, "`tokens:write`").await;

    // Somebody else's says nothing of whether the token is there.
    let bobs = env.token(&bob, GIVER, &[(one, owner)], 40).await;
    let page = env.patch(&bobs, &agent, &raise).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    assert_eq!(env.stored(&agent).await.updated_at, None);
}

/// An instance admin takes from anybody's token, and never gives it more, not
/// even what the admin's own reaches.
#[tokio::test]
async fn an_admin_gives_another_users_token_no_more() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let mut root = account(&env.ctx, "root", None).await;
    root.is_admin = true;
    let backend = env.ctx.backend();
    let (_, etag) = access::get_user(backend.as_ref(), &env.ctx.cipher, "root")
        .await
        .unwrap();
    let _ = access::put_user(backend.as_ref(), &env.ctx.cipher, &root, etag.as_deref())
        .await
        .unwrap();
    let all = env
        .token(&root.uid, &ApiScope::ALL, &[(one, Permission::Owner)], 30)
        .await;
    let agent = env
        .token(&env.alice, &[ApiScope::RepoRead], &[(one, Permission::Reporter)], 30)
        .await;

    for body in [json!({ "scopes": ["repo:write"] }), json!({ "expires_days": 31 })] {
        env.assert_denied(&all, &agent, &body, "another user's").await;
    }
    let page = env.patch(&all, &agent, &json!({ "expires_days": 3 })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    // Nor takes from one its own token doesn't cover, short of revoking it.
    let elsewhere = env
        .token(
            &env.alice,
            &[ApiScope::RepoRead],
            &[(&env.two, Permission::Reporter)],
            30,
        )
        .await;
    env.assert_denied(&all, &elsewhere, &json!({ "expires_days": 3 }), UNCOVERED)
        .await;
    let page = env.call(Method::DELETE, &elsewhere.uri(), &all, "").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

/// Whoever got hold of a token that manages tokens can't break one that does
/// more than it: every kind of edit is refused, one that changes nothing too.
#[tokio::test]
async fn a_token_takes_nothing_from_one_it_does_not_cover_but_may_revoke_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (one, two) = (&env.one, &env.two);
    let write = Permission::Developer;
    let manager = env.token(&env.alice, &[ApiScope::AccountWrite], &[], 40).await;
    let partial = env.token(&env.alice, GIVER, &[(one, write)], 40).await;
    let agent = env
        .token(&env.alice, &[ApiScope::RepoWrite], &[(one, write), (two, write)], 30)
        .await;
    let only_one = json!([{ "repo_uid": one, "ceiling": "developer" }]);

    for by in [&manager, &partial] {
        for body in [
            json!({ "label": "x" }),
            json!({ "scopes": ["repo:read"] }),
            json!({ "repos": only_one }),
            json!({ "expires_days": 3 }),
            json!({}),
        ] {
            env.assert_denied(by, &agent, &body, UNCOVERED).await;
        }
    }
    assert!(env.edits().await.is_empty());

    let page = env.call(Method::DELETE, &agent.uri(), &manager, "").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

#[tokio::test]
async fn an_api_token_edits_no_git_token_and_is_told_where_to() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let owner = Permission::Owner;
    let all = [ApiScope::AccountWrite, ApiScope::RepoAdmin];
    let all = env.token(&env.alice, &all, &[(&env.one, owner)], 40).await;
    let repos = BTreeMap::from([(env.one.clone(), owner)]);
    let made = domain::pat::create(&env.ctx, &env.alice, "laptop", repos, Lifetime::Days(30)).await;
    let (git, secret) = made.unwrap().unwrap();
    let git = Token { uid: git.uid, secret };

    for body in [
        json!({ "label": "x" }),
        json!({ "repos": [{ "repo_uid": env.one, "ceiling": "reporter" }] }),
        json!({ "expires_days": 3 }),
    ] {
        env.assert_denied(&all, &git, &body, "can't edit a git token").await;
    }
    let page = env.patch(&all, &git, &json!({ "expires_days": 3 })).await;
    for way in ["/_account/pat", "gitquarry token edit", "revoke"] {
        assert!(page.body.contains(way), "no {way:?} in {}", page.body);
    }
    let page = env.call(Method::DELETE, &git.uri(), &all, "").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

/// With no particular scope, as it may revoke itself; what it took from itself,
/// time included, it can't give back.
#[tokio::test]
async fn a_token_takes_from_itself_and_never_gives_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let write = Permission::Developer;
    let itself = env.token(&env.alice, &[ApiScope::RepoWrite], &[(one, write)], 30).await;

    let less = json!({ "label": "reader", "scopes": ["repo:read"], "expires_days": 7 });
    let page = env.patch(&itself, &itself, &less).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let stored = env.stored(&itself).await;
    assert_eq!(stored.label, "reader");
    assert_eq!(stored.renewable_until, stored.expires_at);

    for body in [
        json!({ "scopes": ["repo:write"] }),
        json!({ "repos": [{ "repo_uid": one, "ceiling": "owner" }] }),
        json!({ "expires_days": 8 }),
    ] {
        env.assert_denied(&itself, &itself, &body, "itself").await;
    }
    let page = env
        .call(Method::POST, "/_api/v1/tokens/self/renew", &itself, r#"{"days":8}"#)
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    let another = env.token(&env.alice, &[ApiScope::RepoRead], &[(one, write)], 30).await;
    let page = env.patch(&itself, &another, &json!({ "label": "x" })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
}

/// Two tokens that cover each other can't take turns to last for ever, nor get
/// one past what its owner cut the other to.
#[tokio::test]
async fn a_token_cut_short_does_not_live_on_in_another_it_gives_its_reach_to() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let write = Permission::Developer;
    let cut = env.token(&env.alice, GIVER, &[(one, write)], 40).await;
    let heir = env.token(&env.alice, &[ApiScope::AccountRead], &[], 5).await;
    let page = env.patch(&cut, &cut, &json!({ "expires_days": 10 })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let until = env.stored(&cut).await.expires_at.unwrap();

    let all = json!({
        "scopes": ["account:write", "repo:write"],
        "repos": [{ "repo_uid": one, "ceiling": "developer" }],
    });
    let page = env.patch(&cut, &heir, &all).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let by_itself = "/_api/v1/tokens/self/renew".to_string();
    let by_other = format!("{}/renew", heir.uri());
    for (uri, by) in [(&by_itself, &heir), (&by_other, &cut)] {
        let page = env.call(Method::POST, uri, by, r#"{"days":11}"#).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{uri}: {}", page.body);
        let page = env.call(Method::POST, uri, by, "{}").await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        assert_eq!(env.stored(&heir).await.expires_at.as_ref(), Some(&until));
    }
    // Nor does the heir take the first one past it.
    let page = env.patch(&heir, &cut, &json!({ "expires_days": 11 })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let page = env
        .call(Method::POST, &format!("{}/renew", cut.uri()), &heir, r#"{"days":11}"#)
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
}

/// Whoever holds a token with days left can't leave another working after it.
#[tokio::test]
async fn a_token_renews_another_no_further_than_its_own_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let read = [(&env.one, Permission::Reporter)];
    let short = env.token(&env.alice, GIVER, &read, 10).await;
    let until = env.stored(&short).await.expires_at;
    let renew_self = "/_api/v1/tokens/self/renew";

    for (body, within) in [("{}", false), (r#"{"days":5}"#, true)] {
        let agent = env.token(&env.alice, &[ApiScope::RepoRead], &read, 2).await;
        let uri = format!("{}/renew", agent.uri());
        let dry = format!("{uri}?dry_run=true");
        let before = env.stored(&agent).await;
        for uri in [&dry, &uri] {
            let page = env.call(Method::POST, uri, &short, r#"{"days":11}"#).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{uri}: {}", page.body);
            assert!(page.body.contains("past its own expiry"), "{}", page.body);
        }
        let planned = env.call(Method::POST, &dry, &short, body).await;
        assert_eq!(planned.status, StatusCode::OK, "{}", planned.body);
        let stored = env.stored(&agent).await;
        assert_eq!(
            (&stored.expires_at, &stored.renewable_until),
            (&before.expires_at, &None)
        );

        let page = env.call(Method::POST, &uri, &short, body).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let stored = env.stored(&agent).await;
        assert_eq!(stored.expires_at < until, within, "{body}");
        assert!(stored.expires_at <= until, "{body}");
        assert_eq!(stored.renewable_until, until, "{body}");

        // Nor does it go on by itself, or with one that lasts longer.
        let long = env.token(&env.alice, GIVER, &read, 40).await;
        for (uri, by) in [(renew_self, &agent), (uri.as_str(), &long)] {
            let page = env.call(Method::POST, uri, by, r#"{"days":11}"#).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{uri}: {}", page.body);
            let page = env.call(Method::POST, uri, by, "{}").await;
            assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
            assert_eq!(env.stored(&agent).await.expires_at, until);
        }
    }
}

/// It asked for no days, so nothing says it wants the other to end sooner.
#[tokio::test]
async fn a_renewal_without_days_does_not_shorten_a_token_that_outlasts_the_one_asking() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let read = [(&env.one, Permission::Reporter)];
    let short = env.token(&env.alice, GIVER, &read, 10).await;
    let agent = env.token(&env.alice, &[ApiScope::RepoRead], &read, 30).await;
    let expires_at = env.stored(&agent).await.expires_at;

    let page = env
        .call(Method::POST, &format!("{}/renew", agent.uri()), &short, "{}")
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let stored = env.stored(&agent).await;
    assert_eq!((stored.expires_at, stored.renewable_until), (expires_at, None));
}

/// By its uid it is still itself, which nothing but the maximum holds back.
#[tokio::test]
async fn a_token_renewing_itself_by_its_uid_is_not_held_to_its_old_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let itself = env.token(&env.alice, &[ApiScope::AccountWrite], &[], 10).await;
    let before = env.stored(&itself).await.expires_at;

    let uri = format!("{}/renew", itself.uri());
    let page = env.call(Method::POST, &uri, &itself, r#"{"days":60}"#).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let stored = env.stored(&itself).await;
    assert!(stored.expires_at > before);
    assert_eq!(stored.renewable_until, None);
}

/// Who asked is read again once its body has arrived, and a token narrowed or
/// revoked by then gives nothing.
#[tokio::test]
async fn a_token_narrowed_or_revoked_gives_no_more_what_it_had() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let write = Permission::Developer;
    let giver = env.token(&env.alice, GIVER, &[(one, write)], 40).await;
    let agent = env.token(&env.alice, &[ApiScope::RepoRead], &[(one, write)], 30).await;
    let raise = json!({ "scopes": ["repo:write"] });

    let page = env
        .patch(&giver, &giver, &json!({ "scopes": ["account:write", "repo:read"] }))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    env.assert_denied(&giver, &agent, &raise, REACH).await;

    let page = env.call(Method::DELETE, &giver.uri(), &giver, "").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = env.patch(&giver, &agent, &raise).await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{}", page.body);
    let names = env.stored(&agent).await.api.unwrap().names();
    assert_eq!(names, BTreeSet::from([ApiScope::RepoRead]));
}

/// The older names say nothing of whose packages, so a token that gets them by
/// those names is told in `packages_in`, and one that has them keeps its own.
#[tokio::test]
async fn the_older_names_give_packages_only_with_the_namespaces_said() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let held = [(&env.one, Permission::Developer)];
    let giver: Vec<_> = GIVER.iter().copied().chain([ApiScope::PackagesWrite]).collect();
    let giver = env.token(&env.alice, &giver, &held, 40).await;
    let agent = env.token(&env.alice, &[ApiScope::RepoRead], &held, 30).await;
    let listed = json!({ "listed": [env.alice] });

    for scope in ["packages:read", "packages:write"] {
        let before = env.stored(&agent).await;
        let body = json!({ "scopes": ["repo:read", scope] });
        for uri in [format!("{}?dry_run=true", agent.uri()), agent.uri()] {
            let page = env.call(Method::PATCH, &uri, &giver, &body.to_string()).await;
            assert_eq!(page.status, StatusCode::BAD_REQUEST, "{scope}: {}", page.body);
            assert!(page.body.contains("say whose in `packages_in`"), "{}", page.body);
        }
        assert_eq!(env.stored(&agent).await.api, before.api);
    }
    // Where packages are held means nothing without them.
    let body = json!({ "scopes": ["repo:read"], "packages_in": "own" });
    let page = env.patch(&giver, &agent, &body).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);

    let body = json!({ "scopes": ["repo:read", "packages:read"], "packages_in": listed });
    let page = env.patch(&giver, &agent, &body).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer: Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(answer["packages_in"], listed);
    let page = env
        .patch(&giver, &agent, &json!({ "scopes": ["repo:read", "packages:write"] }))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer: Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(
        (&answer["permissions"]["packages"], &answer["packages_in"]),
        (&json!("write"), &listed)
    );
}
