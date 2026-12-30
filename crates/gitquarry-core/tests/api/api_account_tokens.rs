//! `/_api/v1/tokens` and `/_api/v1/tokens/{token_uid}…` as a client sees
//! them, through `api::router`: the owner's own tokens under `account:*`,
//! anyone's for an instance admin under `admin:*`, never a secret or hash,
//! no token renewing one that reaches more than it does, and none giving
//! itself more than it has.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken, User};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::refusing_deletes;
use gitquarry_test_support::{Page, account, send};
use s3db::Entity;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const READ: &[ApiScope] = &[ApiScope::AccountRead];
const WRITE: &[ApiScope] = &[ApiScope::AccountWrite];

struct Env {
    ctx: Arc<AppContext>,
}

struct Token {
    uid: Uid,
    secret: String,
}

impl Env {
    fn new(dir: &Path) -> Env {
        Env {
            ctx: Arc::new(gitquarry_test_support::ctx(dir)),
        }
    }

    async fn user(&self, username: &str, is_admin: bool) -> User {
        let mut user = account(&self.ctx, username, None).await;
        if is_admin {
            user.is_admin = true;
            let (_, etag) = access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
                .await
                .unwrap();
            let _ = access::put_user(self.ctx.backend().as_ref(), &self.ctx.cipher, &user, etag.as_deref())
                .await
                .unwrap();
        }
        user
    }

    async fn repo(&self, full_name: &str) -> Uid {
        gitquarry_core::domain::repo::create(&self.ctx, full_name, None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap()
            .uid
    }

    async fn api_token(
        &self,
        owner: &Uid,
        scopes: &[ApiScope],
        repos: BTreeMap<Uid, Permission>,
        paths: BTreeMap<Uid, BTreeSet<String>>,
    ) -> Token {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths,
            ..ApiGrant::default()
        };
        let (token, secret) =
            gitquarry_test_support::token_made_as_admin(&self.ctx, owner, "agent", repos, grant, Lifetime::Default)
                .await
                .unwrap()
                .unwrap();
        Token { uid: token.uid, secret }
    }

    async fn token(&self, owner: &Uid, scopes: &[ApiScope]) -> Token {
        self.api_token(owner, scopes, BTreeMap::new(), BTreeMap::new()).await
    }

    async fn call(&self, method: Method, uri: &str, token: &Token, body: Option<&str>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {}", token.secret));
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }

    async fn stored(&self, token: &Token) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }

    /// Takes the token's expiry into the past.
    async fn expire(&self, token: &Token) {
        let backend = self.ctx.backend();
        let (stored, etag) = PersonalAccessToken::get(backend.as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap();
        let mut stored = stored.unwrap();
        stored.expires_at = Some("2020-01-01T00:00:00Z".to_string());
        let _ = stored
            .put(backend.as_ref(), &self.ctx.cipher, etag.as_deref())
            .await
            .unwrap();
    }

    async fn exists(&self, token: &Token) -> bool {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .is_some()
    }
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|_| panic!("not JSON: {}", page.body))
}

#[track_caller]
fn refused(page: &Page, status: StatusCode, code: &str) {
    assert_eq!(page.status, status, "{}", page.body);
    assert_eq!(json(page)["code"], code, "{}", page.body);
}

#[tokio::test]
async fn the_owner_lists_and_views_their_own_tokens_and_never_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let proj = env.repo("alice/proj").await;
    let reader = env.token(&alice.uid, READ).await;
    let (git, git_secret) = domain::pat::create(
        &env.ctx,
        &alice.uid,
        "laptop",
        BTreeMap::from([(proj.clone(), Permission::Developer)]),
        Lifetime::Default,
    )
    .await
    .unwrap()
    .unwrap();
    let stored_hash = git.token_hash.clone();

    let page = env.call(Method::GET, "/_api/v1/tokens", &reader, None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for secret in [&reader.secret, &git_secret, &stored_hash] {
        assert!(!page.body.contains(secret.as_str()), "{}", page.body);
    }
    assert!(!page.body.contains("token_hash"), "{}", page.body);
    let body = json(&page);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let current = items.iter().find(|t| t["current"] == true).unwrap();
    assert_eq!(current["uid"], reader.uid.as_str());
    let held = serde_json::json!({ "groups": "read", "profile": "read", "tokens": "read" });
    assert_eq!(current["permissions"], held);
    let laptop = items.iter().find(|t| t["uid"] == git.uid.as_str()).unwrap();
    assert_eq!(laptop["kind"], "git");
    assert_eq!(laptop["permissions"], Value::Null);
    assert_eq!(laptop["repos"][0]["repo_uid"], proj.as_str());
    assert_eq!(laptop["repos"][0]["ceiling"], "developer");

    let one = env
        .call(Method::GET, &format!("/_api/v1/tokens/{}", git.uid), &reader, None)
        .await;
    assert_eq!(one.status, StatusCode::OK, "{}", one.body);
    assert!(one.headers.contains_key(header::ETAG));
    assert_eq!(json(&one)["label"], "laptop");
    assert!(
        json(&one)["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/_api/v1/tokens/{}", git.uid))
    );

    let first = env.call(Method::GET, "/_api/v1/tokens?limit=1", &reader, None).await;
    let cursor = json(&first)["next_cursor"].as_str().unwrap().to_string();
    let second = env
        .call(
            Method::GET,
            &format!("/_api/v1/tokens?limit=1&cursor={cursor}"),
            &reader,
            None,
        )
        .await;
    assert_eq!(json(&second)["items"].as_array().unwrap().len(), 1);
    assert_eq!(json(&second)["next_cursor"], Value::Null);
    assert_ne!(json(&first)["items"][0]["uid"], json(&second)["items"][0]["uid"]);
}

/// As on MinIO or R2.
#[tokio::test]
async fn a_token_is_revoked_on_a_bucket_without_conditional_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = FakeS3::start().await;
    let env = Env {
        ctx: Arc::new(bucket.serve(gitquarry_test_support::ctx(dir.path()))),
    };
    let alice = env.user("alice", false).await;
    let token = env.api_token(&alice.uid, WRITE, BTreeMap::new(), BTreeMap::new()).await;
    let uri = format!("/_api/v1/tokens/{}", token.uid);

    let page = env.call(Method::DELETE, &uri, &token, None).await;

    assert!(page.status.is_success(), "{}", page.body);
    assert!(!env.exists(&token).await);
    let page = env.call(Method::DELETE, &uri, &token, None).await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{}", page.body);
}

#[tokio::test]
async fn a_token_without_an_account_scope_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", true).await;
    let proj = env.repo("alice/proj").await;
    let repo_only = env
        .api_token(
            &alice.uid,
            &[ApiScope::RepoAdmin],
            BTreeMap::from([(proj, Permission::Owner)]),
            BTreeMap::new(),
        )
        .await;
    for uri in [
        "/_api/v1/tokens".to_string(),
        format!("/_api/v1/tokens/{}", repo_only.uid),
        format!("/_api/v1/users/{}/tokens", alice.uid),
    ] {
        let page = env.call(Method::GET, &uri, &repo_only, None).await;
        refused(&page, StatusCode::FORBIDDEN, "forbidden");
    }
    let revoke = env
        .call(
            Method::DELETE,
            &format!("/_api/v1/tokens/{}", repo_only.uid),
            &repo_only,
            None,
        )
        .await;
    refused(&revoke, StatusCode::FORBIDDEN, "forbidden");
    assert!(env.exists(&repo_only).await);
}

#[tokio::test]
async fn another_users_token_is_not_found_unless_an_admin_holds_admin_read() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let bobs = env.token(&bob.uid, READ).await;
    let alice_reader = env
        .token(&alice.uid, &[ApiScope::AccountRead, ApiScope::AdminRead])
        .await;
    let root_account = env.token(&root.uid, READ).await;
    let root_admin = env.token(&root.uid, &[ApiScope::AdminRead]).await;

    let foreign = env
        .call(
            Method::GET,
            &format!("/_api/v1/tokens/{}", bobs.uid),
            &alice_reader,
            None,
        )
        .await;
    refused(&foreign, StatusCode::NOT_FOUND, "not_found");
    for missing in [Uid::new().to_string(), "not-a-uid".to_string()] {
        let page = env
            .call(Method::GET, &format!("/_api/v1/tokens/{missing}"), &alice_reader, None)
            .await;
        assert_eq!(page.status, StatusCode::NOT_FOUND);
        assert_eq!(page.body, foreign.body);
    }
    let not_admin = env
        .call(
            Method::GET,
            &format!("/_api/v1/tokens/{}", bobs.uid),
            &root_account,
            None,
        )
        .await;
    assert_eq!(not_admin.body, foreign.body);

    let seen = env
        .call(Method::GET, &format!("/_api/v1/tokens/{}", bobs.uid), &root_admin, None)
        .await;
    assert_eq!(seen.status, StatusCode::OK, "{}", seen.body);
    assert_eq!(json(&seen)["owner_uid"], bob.uid.as_str());

    let uri = format!("/_api/v1/users/{}/tokens", bob.uid);
    let listed = env.call(Method::GET, &uri, &root_admin, None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    assert_eq!(json(&listed)["items"][0]["uid"], bobs.uid.as_str());
    refused(
        &env.call(Method::GET, &uri, &alice_reader, None).await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    let own = env
        .call(
            Method::GET,
            &format!("/_api/v1/users/{}/tokens", alice.uid),
            &alice_reader,
            None,
        )
        .await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.body);
    let unknown = env
        .call(
            Method::GET,
            &format!("/_api/v1/users/{}/tokens", Uid::new()),
            &root_admin,
            None,
        )
        .await;
    refused(&unknown, StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn revoking_needs_a_write_scope_and_a_dry_run_keeps_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let reader = env.token(&alice.uid, READ).await;
    let writer = env.token(&alice.uid, WRITE).await;
    let spare = env.token(&alice.uid, READ).await;
    let bobs = env.token(&bob.uid, READ).await;
    let root_admin = env.token(&root.uid, &[ApiScope::AdminWrite]).await;
    let spare_uri = format!("/_api/v1/tokens/{}", spare.uid);

    refused(
        &env.call(Method::DELETE, &spare_uri, &reader, None).await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    let bobs_uri = format!("/_api/v1/tokens/{}", bobs.uid);
    refused(
        &env.call(Method::DELETE, &bobs_uri, &writer, None).await,
        StatusCode::NOT_FOUND,
        "not_found",
    );

    let dry = env
        .call(Method::DELETE, &format!("{spare_uri}?dry_run=true"), &writer, None)
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(json(&dry)["uid"], spare.uid.as_str());
    assert!(env.exists(&spare).await);

    let revoked = env.call(Method::DELETE, &spare_uri, &writer, None).await;
    assert_eq!(revoked.status, StatusCode::OK, "{}", revoked.body);
    assert!(!env.exists(&spare).await);
    refused(
        &env.call(Method::GET, "/_api/v1/whoami", &spare, None).await,
        StatusCode::UNAUTHORIZED,
        "invalid_token",
    );

    let by_admin = env.call(Method::DELETE, &bobs_uri, &root_admin, None).await;
    assert_eq!(by_admin.status, StatusCode::OK, "{}", by_admin.body);
    assert!(!env.exists(&bobs).await);

    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let revoked: Vec<(&str, &str)> = trail
        .iter()
        .filter(|e| e.action == "pat.revoke")
        .map(|e| (e.actor.as_str(), e.target.as_str()))
        .collect();
    assert!(revoked.contains(&("alice", spare.uid.as_str())), "{revoked:?}");
    assert!(revoked.contains(&("root", bobs.uid.as_str())), "{revoked:?}");
    let own_trail = env.call(Method::GET, "/_api/v1/tokens/self/audit", &writer, None).await;
    assert_eq!(json(&own_trail)["items"][0]["action"], "pat.revoke");
    assert_eq!(json(&own_trail)["items"][0]["repo"], Value::Null);
}

#[tokio::test]
async fn an_if_match_naming_an_old_version_revokes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let writer = env.token(&alice.uid, WRITE).await;
    let spare = env.token(&alice.uid, READ).await;
    let app = axum::Router::new()
        .merge(api::router(&env.ctx))
        .with_state(Arc::clone(&env.ctx));
    let request = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/_api/v1/tokens/{}", spare.uid))
        .header(header::AUTHORIZATION, format!("Bearer {}", writer.secret))
        .header(header::IF_MATCH, "\"0123456789abcdef0123456789abcdef\"")
        .body(Body::empty())
        .unwrap();
    refused(
        &send(&app, request).await,
        StatusCode::PRECONDITION_FAILED,
        "precondition_failed",
    );
    assert!(env.exists(&spare).await);
}

#[tokio::test]
async fn a_token_renews_only_a_token_it_covers() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let one = env.repo("alice/one").await;
    let two = env.repo("alice/two").await;
    let src = BTreeSet::from(["src".to_string()]);
    let renewer = env
        .api_token(
            &alice.uid,
            &[ApiScope::AccountWrite, ApiScope::RepoRead],
            BTreeMap::from([(one.clone(), Permission::Developer)]),
            BTreeMap::from([(one.clone(), src)]),
        )
        .await;
    let renew = |token: &Token| format!("/_api/v1/tokens/{}/renew", token.uid);
    let narrow = env
        .api_token(
            &alice.uid,
            &[ApiScope::RepoRead],
            BTreeMap::from([(one.clone(), Permission::Reporter)]),
            BTreeMap::from([(one.clone(), BTreeSet::from(["src/api".to_string()]))]),
        )
        .await;

    let dry = env
        .call(
            Method::POST,
            &format!("{}?dry_run=true", renew(&narrow)),
            &renewer,
            Some(r#"{"days":10}"#),
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    let renewed = env
        .call(Method::POST, &renew(&narrow), &renewer, Some(r#"{"days":10}"#))
        .await;
    assert_eq!(renewed.status, StatusCode::OK, "{}", renewed.body);
    assert_eq!(json(&renewed)["token_uid"], narrow.uid.as_str());
    let stored = access::get_pat(env.ctx.backend().as_ref(), &env.ctx.cipher, narrow.uid.as_str())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.expires_at.as_deref(), json(&renewed)["expires_at"].as_str());
    // `account:write` includes `account:read`.
    let implied = env.token(&alice.uid, &[ApiScope::AccountRead]).await;
    let page = env
        .call(Method::POST, &renew(&implied), &renewer, Some(r#"{"days":10}"#))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let whole_repo = env
        .api_token(
            &alice.uid,
            &[ApiScope::RepoRead],
            BTreeMap::from([(one.clone(), Permission::Reporter)]),
            BTreeMap::new(),
        )
        .await;
    let higher = env
        .api_token(
            &alice.uid,
            &[ApiScope::RepoRead],
            BTreeMap::from([(one.clone(), Permission::Owner)]),
            BTreeMap::new(),
        )
        .await;
    let other_repo = env
        .api_token(
            &alice.uid,
            &[ApiScope::RepoRead],
            BTreeMap::from([(two, Permission::Reporter)]),
            BTreeMap::new(),
        )
        .await;
    let more_scopes = env
        .token(&alice.uid, &[ApiScope::AccountWrite, ApiScope::AdminWrite])
        .await;
    for wider in [&whole_repo, &higher, &other_repo, &more_scopes] {
        let page = env.call(Method::POST, &renew(wider), &renewer, None).await;
        refused(&page, StatusCode::FORBIDDEN, "forbidden");
    }

    let bobs = env.token(&bob.uid, READ).await;
    refused(
        &env.call(Method::POST, &renew(&bobs), &renewer, None).await,
        StatusCode::NOT_FOUND,
        "not_found",
    );
    let reader = env.token(&alice.uid, READ).await;
    refused(
        &env.call(Method::POST, &renew(&narrow), &reader, None).await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    let itself = env.call(Method::POST, &renew(&renewer), &renewer, None).await;
    assert_eq!(itself.status, StatusCode::OK, "{}", itself.body);
}

/// The owner widens the token right before the renewal writes it, so the renewal
/// goes again by a token that the one renewing it no longer covers.
#[tokio::test]
async fn a_token_widened_meanwhile_is_not_renewed_by_one_that_no_longer_covers_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let one = env.repo("alice/one").await;
    let on_one = |ceiling| BTreeMap::from([(one.clone(), ceiling)]);
    let holds = [ApiScope::AccountWrite, ApiScope::RepoRead];
    let renewer = env
        .api_token(&alice.uid, &holds, on_one(Permission::Reporter), BTreeMap::new())
        .await;
    for (at, widened, status) in [
        ("kept", Permission::Reporter, StatusCode::OK),
        ("widened", Permission::Owner, StatusCode::FORBIDDEN),
    ] {
        let narrow = env
            .api_token(
                &alice.uid,
                &[ApiScope::RepoRead],
                on_one(Permission::Reporter),
                BTreeMap::new(),
            )
            .await;
        let before = env.stored(&narrow).await;
        let by_owner = {
            let (ctx, owner, uid) = (Arc::clone(&env.ctx), alice.uid.clone(), narrow.uid.clone());
            let change = domain::pat::Edit {
                label: Some(at.to_string()),
                repos: Some(on_one(widened)),
                ..Default::default()
            };
            async move {
                let confirmed = domain::pat::Widening::Confirmed;
                let edited = domain::pat::edit(&ctx, &owner, uid.as_str(), &change, confirmed).await;
                assert!(matches!(edited, Ok(domain::pat::EditOutcome::Edited(_))), "{edited:?}");
            }
        };
        let key = format!(".conf/pat/{}.json", narrow.uid);
        let racing = Arc::new(Interrupted::new(env.ctx.backend(), Before::Put, key, by_owner));
        let server = Env {
            ctx: Arc::new(AppContext {
                backend: racing.clone(),
                cipher: Arc::clone(&env.ctx.cipher),
                ..gitquarry_test_support::ctx(&dir.path().join(at))
            }),
        };

        let uri = format!("/_api/v1/tokens/{}/renew", narrow.uid);
        let page = server.call(Method::POST, &uri, &renewer, Some(r#"{"days":5}"#)).await;

        assert!(racing.happened().await, "{at}");
        assert_eq!(page.status, status, "{at}: {}", page.body);
        let after = env.stored(&narrow).await;
        assert_eq!(after.label, at);
        assert_eq!(after.expires_at != before.expires_at, status == StatusCode::OK, "{at}");
        assert_eq!(after.renewable_until.is_some(), status == StatusCode::OK, "{at}");
    }
}

#[tokio::test]
async fn an_expired_token_is_not_brought_back_by_another_token_renewing_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let writer = env.token(&alice.uid, WRITE).await;
    let expired = env.token(&alice.uid, WRITE).await;
    env.expire(&expired).await;
    let uri = format!("/_api/v1/tokens/{}/renew", expired.uid);

    for uri in [format!("{uri}?dry_run=true"), uri] {
        let page = env.call(Method::POST, &uri, &writer, Some(r#"{"days":10}"#)).await;
        refused(&page, StatusCode::FORBIDDEN, "forbidden");
        assert!(page.body.contains("expired"), "{}", page.body);
    }

    let stored = env.stored(&expired).await;
    assert_eq!(stored.expires_at.as_deref(), Some("2020-01-01T00:00:00Z"));
    let page = env.call(Method::GET, "/_api/v1/whoami", &expired, None).await;
    refused(&page, StatusCode::UNAUTHORIZED, "invalid_token");
}

/// The token opens nothing any more, whatever stays of it in the bucket, and
/// the audit trail has to say who revoked it.
#[tokio::test]
async fn a_revoked_token_is_audited_when_its_archived_copy_stays_in_the_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env {
        ctx: Arc::new(refusing_deletes(
            gitquarry_test_support::ctx(dir.path()),
            ".conf/pat/.history/",
        )),
    };
    let alice = env.user("alice", false).await;
    let caller = env.token(&alice.uid, WRITE).await;
    let other = env.token(&alice.uid, WRITE).await;

    for (uri, token) in [(other.uid.as_str(), &other), ("self", &caller)] {
        let page = env
            .call(Method::DELETE, &format!("/_api/v1/tokens/{uri}"), &caller, None)
            .await;

        refused(&page, StatusCode::INTERNAL_SERVER_ERROR, "internal");
        assert!(!env.exists(token).await);
        let audited = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
        let revoked =
            |e: &&audit::AuditEntry| e.action == "pat.revoke" && e.target == token.uid.as_str() && e.actor == "alice";
        assert_eq!(audited.iter().filter(revoked).count(), 1, "{uri}: {audited:?}");
        let told = json(&page);
        assert!(told["message"].as_str().unwrap().contains("was revoked"), "{told}");
        assert!(
            told["hint"].as_str().unwrap().contains("--archived-credentials"),
            "{told}"
        );
    }
}

#[tokio::test]
async fn an_edit_narrows_each_field_at_once_and_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let one = env.repo("alice/one").await;
    let two = env.repo("alice/two").await;
    let both = BTreeMap::from([
        (one.clone(), Permission::Developer),
        (two.clone(), Permission::Developer),
    ]);
    let holds = [ApiScope::AccountWrite, ApiScope::RepoWrite];
    let writer = env.api_token(&alice.uid, &holds, both.clone(), BTreeMap::new()).await;
    let agent = env
        .api_token(&alice.uid, &[ApiScope::RepoWrite], both, BTreeMap::new())
        .await;
    let uri = format!("/_api/v1/tokens/{}", agent.uid);
    let view = async |repo: &Uid| {
        let uri = format!("/_api/v1/repos/{repo}");
        env.call(Method::GET, &uri, &agent, None).await.status
    };
    assert_eq!(view(&two).await, StatusCode::OK);

    let body = serde_json::json!({
        "label": "reader",
        "scopes": ["repo:read"],
        "repos": [{ "repo_uid": one, "ceiling": "reporter", "paths": ["docs"] }],
        "expires_days": 7,
    })
    .to_string();
    let dry = env
        .call(Method::PATCH, &format!("{uri}?dry_run=true"), &writer, Some(&body))
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(env.stored(&agent).await.label, "agent");

    let page = env.call(Method::PATCH, &uri, &writer, Some(&body)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer = json(&page);
    assert_eq!(answer["label"], "reader");
    let held = serde_json::json!({ "contents": "read", "merge_requests": "read", "releases": "read" });
    assert_eq!(answer["permissions"], held);
    assert_eq!(
        answer["repos"],
        serde_json::json!([{ "repo_uid": one, "ceiling": "reporter", "paths": ["docs"] }])
    );
    let stored = env.stored(&agent).await;
    assert_eq!(answer["expires_at"].as_str(), stored.expires_at.as_deref());
    assert!(!page.body.contains(&stored.token_hash), "{}", page.body);

    // The same secret, by the new terms from the next request on.
    assert_eq!(view(&one).await, StatusCode::OK);
    assert_eq!(view(&two).await, StatusCode::NOT_FOUND);

    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let edits: Vec<_> = trail.iter().filter(|e| e.action == "pat.edit").collect();
    let [edit] = edits.as_slice() else { panic!("{edits:?}") };
    assert_eq!(
        (edit.actor.as_str(), edit.target.as_str()),
        ("alice", agent.uid.as_str())
    );
    let detail = edit.detail.as_deref().unwrap();
    for part in [
        "widened=false",
        r#""agent" -> "reader""#,
        "fork:write -> contents:read,",
    ] {
        assert!(detail.contains(part), "no {part} in {detail}");
    }
}

/// What another token may give it is in `api_token_widening`.
#[tokio::test]
async fn no_token_gives_itself_more_than_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.user("root", true).await;
    let one = env.repo("root/one").await;
    let two = env.repo("root/two").await;
    let docs = BTreeSet::from(["docs".to_string()]);
    let agent = env
        .api_token(
            &root.uid,
            &[ApiScope::AccountWrite, ApiScope::RepoRead],
            BTreeMap::from([(one.clone(), Permission::Reporter)]),
            BTreeMap::from([(one.clone(), docs)]),
        )
        .await;
    let uri = format!("/_api/v1/tokens/{}", agent.uid);
    let before = env.stored(&agent).await;

    for body in [
        serde_json::json!({ "scopes": ["account:write", "repo:read", "admin:write"] }),
        serde_json::json!({ "scopes": ["account:write", "repo:write"] }),
        serde_json::json!({ "repos": [{ "repo_uid": one, "ceiling": "owner" }] }),
        serde_json::json!({ "repos": [{ "repo_uid": two, "ceiling": "reporter" }] }),
        serde_json::json!({ "repos": [{ "repo_uid": Uid::new(), "ceiling": "reporter" }] }),
        serde_json::json!({ "repos": [{ "repo_uid": "not-a-uid", "ceiling": "reporter" }] }),
        serde_json::json!({ "repos": [{ "repo_uid": one, "ceiling": "reporter", "paths": null }] }),
        serde_json::json!({ "repos": [{ "repo_uid": one, "ceiling": "reporter", "paths": ["docs", "src"] }] }),
        serde_json::json!({ "expires_days": 365 }),
        serde_json::json!({ "label": "x", "expires_days": 200 }),
    ] {
        for uri in [format!("{uri}?dry_run=true"), uri.clone()] {
            let page = env.call(Method::PATCH, &uri, &agent, Some(&body.to_string())).await;
            refused(&page, StatusCode::FORBIDDEN, "forbidden");
        }
    }
    let after = env.stored(&agent).await;
    assert_eq!(
        (&after.label, &after.scopes, &after.api, &after.expires_at),
        (&before.label, &before.scopes, &before.api, &before.expires_at)
    );
}

#[tokio::test]
async fn a_token_is_edited_by_its_owner_and_narrowed_by_an_admin() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let target = env.token(&alice.uid, WRITE).await;
    let reader = env.token(&alice.uid, READ).await;
    let bobs = env.token(&bob.uid, WRITE).await;
    let admin = env
        .token(&root.uid, &[ApiScope::AccountWrite, ApiScope::AdminWrite])
        .await;
    let uri = format!("/_api/v1/tokens/{}", target.uid);
    let rename = Some(r#"{"label":"mine"}"#);

    let page = env.call(Method::PATCH, &uri, &reader, rename).await;
    refused(&page, StatusCode::FORBIDDEN, "forbidden");
    let page = env.call(Method::PATCH, &uri, &bobs, rename).await;
    refused(&page, StatusCode::NOT_FOUND, "not_found");
    let own_only = env
        .token(&root.uid, &[ApiScope::AccountWrite, ApiScope::AdminRead])
        .await;
    let sooner = Some(r#"{"expires_days":3}"#);
    let page = env.call(Method::PATCH, &uri, &own_only, sooner).await;
    refused(&page, StatusCode::FORBIDDEN, "forbidden");
    let later = Some(r#"{"expires_days":200}"#);
    let more = Some(r#"{"scopes":["account:write","admin:read"]}"#);
    for body in [rename, later, more] {
        let page = env.call(Method::PATCH, &uri, &admin, body).await;
        refused(&page, StatusCode::FORBIDDEN, "forbidden");
    }
    let before = env.stored(&target).await;
    assert_eq!((before.label.as_str(), &before.updated_at), ("agent", &None));

    let page = env.call(Method::PATCH, &uri, &admin, sooner).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let after = env.stored(&target).await;
    assert!(after.expires_at < before.expires_at);
    assert_eq!(json(&page)["updated_at"].as_str(), after.updated_at.as_deref());
    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let edit = trail.iter().find(|e| e.action == "pat.edit").unwrap();
    assert_eq!(
        (edit.actor.as_str(), edit.target.as_str()),
        ("root", target.uid.as_str())
    );

    // A token may narrow itself, and needs no scope for it.
    let narrow = Some(r#"{"scopes":["account:read"]}"#);
    let page = env.call(Method::PATCH, &uri, &target, narrow).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = env.call(Method::PATCH, &uri, &target, rename).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = env
        .call(Method::PATCH, &uri, &target, Some(r#"{"scopes":["account:write"]}"#))
        .await;
    refused(&page, StatusCode::FORBIDDEN, "forbidden");
}

#[tokio::test]
async fn an_expired_or_revoked_token_is_not_edited() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let writer = env.token(&alice.uid, WRITE).await;
    let other = env.token(&alice.uid, READ).await;
    let uri = format!("/_api/v1/tokens/{}", other.uid);
    let body = Some(r#"{"label":"back","expires_days":5}"#);

    env.expire(&other).await;
    let page = env.call(Method::PATCH, &uri, &writer, body).await;
    refused(&page, StatusCode::FORBIDDEN, "forbidden");
    assert!(page.body.contains("expired"), "{}", page.body);
    assert_eq!(env.stored(&other).await.label, "agent");

    env.call(Method::DELETE, &uri, &writer, None).await;
    let page = env.call(Method::PATCH, &uri, &writer, body).await;
    refused(&page, StatusCode::NOT_FOUND, "not_found");
    assert!(!env.exists(&other).await);
}

#[tokio::test]
async fn a_malformed_edit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let one = env.repo("alice/one").await;
    let writer = env.token(&alice.uid, WRITE).await;
    let (git, _) = domain::pat::create(
        &env.ctx,
        &alice.uid,
        "laptop",
        BTreeMap::from([(one.clone(), Permission::Developer)]),
        Lifetime::Default,
    )
    .await
    .unwrap()
    .unwrap();
    let uri = format!("/_api/v1/tokens/{}", git.uid);
    let repo = serde_json::json!({ "repo_uid": one, "ceiling": "reporter" });

    for body in [
        serde_json::json!({ "label": "" }),
        serde_json::json!({ "scopes": ["repo:read"] }),
        serde_json::json!({ "scopes": ["repo:everything"] }),
        serde_json::json!({ "repos": [] }),
        serde_json::json!({ "repos": [repo, repo] }),
        serde_json::json!({ "expires_days": 0 }),
        serde_json::json!({ "secret": "gqpat_mine" }),
    ] {
        let page = env.call(Method::PATCH, &uri, &writer, Some(&body.to_string())).await;
        refused(&page, StatusCode::BAD_REQUEST, "invalid_parameter");
    }
}
