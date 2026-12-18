//! `POST /_api/v1/tokens/self/renew` and `DELETE /_api/v1/tokens/self` as a
//! client sees them through `api::router`, and an expired token's 401.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::audit::{self, format_unix_secs};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Page, account, send};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const RENEW: &str = "/_api/v1/tokens/self/renew";
const SELF: &str = "/_api/v1/tokens/self";
const WHOAMI: &str = "/_api/v1/whoami";

struct Env {
    ctx: Arc<AppContext>,
    owner: Uid,
    proj: Uid,
}

struct Token {
    uid: Uid,
    bearer: String,
}

impl Env {
    /// alice and her `alice/proj`, under `[api] max_token_lifetime_days = max`.
    async fn new(dir: &Path, max: u32) -> Env {
        let ctx = Arc::new(AppContext {
            api_limits: ApiLimits::new(&ApiSection {
                max_token_lifetime_days: max,
                ..ApiSection::default()
            }),
            ..gitquarry_test_support::ctx(dir)
        });
        let owner = account(&ctx, "alice", None).await.uid;
        let proj = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap()
            .uid;
        Env { ctx, owner, proj }
    }

    /// A `repo:read` token over `alice/proj`, confined to `docs`.
    async fn token(&self, lifetime: Lifetime) -> Token {
        let grant = ApiGrant {
            scopes: [ApiScope::RepoRead].into_iter().collect(),
            paths: BTreeMap::from([(self.proj.clone(), BTreeSet::from(["docs".to_string()]))]),
        };
        let repos = BTreeMap::from([(self.proj.clone(), Permission::Reporter)]);
        let (token, secret) = domain::pat::create_api(&self.ctx, &self.owner, "agent", repos, grant, lifetime)
            .await
            .unwrap()
            .unwrap();
        Token {
            uid: token.uid,
            bearer: format!("Bearer {secret}"),
        }
    }

    async fn call(&self, method: Method, uri: &str, bearer: &str, body: Option<&str>, key: Option<&str>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, bearer);
        if let Some(key) = key {
            request = request.header(idempotency::HEADER, key);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }

    async fn renew(&self, token: &Token, body: &str) -> Page {
        self.call(Method::POST, RENEW, &token.bearer, Some(body), None).await
    }

    async fn stored(&self, token: &Token) -> Option<PersonalAccessToken> {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
    }

    async fn actions(&self) -> Vec<(String, String)> {
        audit::list_recent(&self.ctx.backend, &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.action, e.target))
            .collect()
    }
}

fn json(page: &Page) -> Value {
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/json", "{}", page.body);
    serde_json::from_str(&page.body).unwrap()
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// `expires_at` lies `days` from a moment between `before` and now.
#[track_caller]
fn expires_in(expires_at: &str, before: u64, days: u64) {
    let earliest = format_unix_secs(before + days * 86400);
    let latest = format_unix_secs(now() + days * 86400);
    assert!(
        earliest.as_str() <= expires_at && expires_at <= latest.as_str(),
        "{expires_at} not {days} days out"
    );
}

#[tokio::test]
async fn renewing_extends_the_expiry_within_the_maximum_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 60).await;
    let token = env.token(Lifetime::Days(10)).await;
    let before_renewal = env.stored(&token).await.unwrap();
    let before = now();

    let page = env.renew(&token, "").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = json(&page);
    assert_eq!(body["token_uid"], token.uid.as_str());
    assert_eq!(
        body["previous_expires_at"].as_str(),
        before_renewal.expires_at.as_deref()
    );
    assert_eq!(body["max_lifetime_days"], 60);
    expires_in(body["expires_at"].as_str().unwrap(), before, 60);

    let page = env.renew(&token, r#"{"days":45}"#).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    expires_in(json(&page)["expires_at"].as_str().unwrap(), before, 45);

    let after = env.stored(&token).await.unwrap();
    assert_eq!(after.expires_at.as_deref(), json(&page)["expires_at"].as_str());
    assert_eq!(after.scopes, before_renewal.scopes);
    assert_eq!(after.token_hash, before_renewal.token_hash);
    assert_eq!(after.label, before_renewal.label);
    let (grant, was) = (after.api.unwrap(), before_renewal.api.unwrap());
    assert_eq!(grant.scopes, was.scopes);
    assert_eq!(grant.paths, was.paths);

    let renewals = env.actions().await;
    assert_eq!(
        renewals
            .iter()
            .filter(|(action, target)| action == "pat.renew" && target == token.uid.as_str())
            .count(),
        2,
        "{renewals:?}"
    );
}

#[tokio::test]
async fn a_renewal_past_the_maximum_or_asking_for_more_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 60).await;
    let token = env.token(Lifetime::Days(10)).await;
    let before = env.stored(&token).await.unwrap();

    for body in [
        r#"{"days":61}"#,
        r#"{"days":0}"#,
        r#"{"days":-1}"#,
        r#"{"days":30,"scopes":["repo:admin"]}"#,
        r#"{"days":30,"repos":["alice/proj"]}"#,
        r#"{"days":30,"ceiling":"owner"}"#,
    ] {
        let page = env.renew(&token, body).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{body}: {}", page.body);
        assert_eq!(json(&page)["code"], "invalid_parameter", "{body}");
    }
    let above = env.renew(&token, r#"{"days":61}"#).await;
    assert!(json(&above)["message"].as_str().unwrap().contains("at most 60 days"));
    assert_eq!(env.stored(&token).await.unwrap().expires_at, before.expires_at);
}

#[tokio::test]
async fn without_a_maximum_the_default_renewal_is_ninety_days() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 0).await;
    let token = env.token(Lifetime::NoExpiry).await;
    let before = now();

    let page = env.renew(&token, "{}").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = json(&page);
    assert_eq!(body["previous_expires_at"], Value::Null);
    assert_eq!(body["max_lifetime_days"], Value::Null);
    expires_in(body["expires_at"].as_str().unwrap(), before, 90);
}

#[tokio::test]
async fn a_dry_run_renewal_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 60).await;
    let token = env.token(Lifetime::Days(10)).await;
    let before = env.stored(&token).await.unwrap();

    let page = env
        .call(
            Method::POST,
            &format!("{RENEW}?dry_run=true"),
            &token.bearer,
            Some(r#"{"days":50}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    expires_in(json(&page)["expires_at"].as_str().unwrap(), now() - 5, 50);
    assert_eq!(env.stored(&token).await.unwrap().expires_at, before.expires_at);
    assert!(!env.actions().await.iter().any(|(action, _)| action == "pat.renew"));

    let refused = env
        .call(
            Method::POST,
            &format!("{RENEW}?dry_run=true"),
            &token.bearer,
            Some(r#"{"days":61}"#),
            None,
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
}

#[tokio::test]
async fn a_renewal_repeated_under_its_key_is_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 60).await;
    let token = env.token(Lifetime::Days(10)).await;

    let first = env
        .call(
            Method::POST,
            RENEW,
            &token.bearer,
            Some(r#"{"days":20}"#),
            Some("renew-1"),
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let again = env
        .call(
            Method::POST,
            RENEW,
            &token.bearer,
            Some(r#"{"days":20}"#),
            Some("renew-1"),
        )
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(again.headers[idempotency::REPLAYED_HEADER], "true");
    assert_eq!(again.body, first.body);
    assert_eq!(
        env.stored(&token).await.unwrap().expires_at.as_deref(),
        json(&first)["expires_at"].as_str()
    );
    let renewals = env.actions().await;
    assert_eq!(
        renewals.iter().filter(|(action, _)| action == "pat.renew").count(),
        1,
        "{renewals:?}"
    );

    let reused = env
        .call(
            Method::POST,
            RENEW,
            &token.bearer,
            Some(r#"{"days":30}"#),
            Some("renew-1"),
        )
        .await;
    assert_eq!(reused.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", reused.body);
}

/// The 401 a well-formed secret nobody holds gets.
async fn unknown_token_answer(env: &Env) -> Page {
    let unknown = format!("Bearer gqpat_{}", "0".repeat(40));
    env.call(Method::GET, WHOAMI, &unknown, None, None).await
}

#[tokio::test]
async fn a_revoked_token_gets_the_answer_an_unknown_one_gets() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 60).await;
    let token = env.token(Lifetime::Default).await;
    let other = env.token(Lifetime::Default).await;

    let dry = env
        .call(
            Method::DELETE,
            &format!("{SELF}?dry_run=true"),
            &token.bearer,
            None,
            None,
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    let whoami = env.call(Method::GET, WHOAMI, &token.bearer, None, None).await;
    assert_eq!(whoami.status, StatusCode::OK, "a dry run revokes nothing");

    let page = env
        .call(Method::DELETE, SELF, &token.bearer, None, Some("revoke-1"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["token_uid"], token.uid.as_str());
    assert_eq!(json(&page)["label"], "agent");
    assert!(env.stored(&token).await.is_none());

    let unknown = unknown_token_answer(&env).await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    for (method, uri) in [(Method::GET, WHOAMI), (Method::DELETE, SELF), (Method::POST, RENEW)] {
        let page = env.call(method, uri, &token.bearer, None, Some("revoke-1")).await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(page.body, unknown.body, "{uri}");
    }

    let still = env.call(Method::GET, WHOAMI, &other.bearer, None, None).await;
    assert_eq!(still.status, StatusCode::OK, "only the calling token is revoked");
    let revocations = env.actions().await;
    assert!(
        revocations.contains(&("pat.revoke".to_string(), token.uid.as_str().to_string())),
        "{revocations:?}"
    );
}

#[tokio::test]
async fn an_expired_token_gets_the_answer_an_unknown_one_gets_and_can_not_renew() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 0).await;
    let token = env.token(Lifetime::Days(1)).await;
    let (stored, etag) = PersonalAccessToken::get(env.ctx.backend().as_ref(), &env.ctx.cipher, token.uid.as_str())
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.expires_at = Some(format_unix_secs(now() - 1));
    stored
        .put(env.ctx.backend().as_ref(), &env.ctx.cipher, etag.as_deref())
        .await
        .unwrap();

    let unknown = unknown_token_answer(&env).await;
    for (method, uri) in [(Method::GET, WHOAMI), (Method::POST, RENEW)] {
        let page = env.call(method, uri, &token.bearer, None, None).await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(page.body, unknown.body, "{uri}");
    }
    assert_eq!(env.stored(&token).await.unwrap().expires_at, stored.expires_at);
}

#[tokio::test]
async fn a_token_without_an_expiry_keeps_working_under_a_maximum_set_later() {
    let dir = tempfile::tempdir().unwrap();
    let secret = {
        let env = Env::new(dir.path(), 0).await;
        let token = env.token(Lifetime::NoExpiry).await;
        assert_eq!(env.stored(&token).await.unwrap().expires_at, None);
        token.bearer
    };

    let ctx = Arc::new(AppContext {
        api_limits: ApiLimits::new(&ApiSection {
            max_token_lifetime_days: 30,
            ..ApiSection::default()
        }),
        ..gitquarry_test_support::ctx(dir.path())
    });
    let app = axum::Router::new()
        .merge(api::router(&ctx))
        .with_state(Arc::clone(&ctx));
    let request = Request::get(WHOAMI)
        .header(header::AUTHORIZATION, &secret)
        .body(Body::empty())
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["token"]["expires_at"], Value::Null);
}

#[tokio::test]
async fn only_the_documented_methods_are_taken() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 0).await;
    let token = env.token(Lifetime::Default).await;
    for (method, uri) in [(Method::GET, SELF), (Method::POST, SELF), (Method::GET, RENEW)] {
        let page = env.call(method, uri, &token.bearer, None, None).await;
        assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED, "{uri}");
    }
}
