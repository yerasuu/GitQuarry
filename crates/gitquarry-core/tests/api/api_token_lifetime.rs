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
use gitquarry_core::auth::domain::pat::{DEFAULT_MAX_LIFETIME_DAYS, Lifetime, Renewal, RenewalError};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CreateIn, Level, Permissions, Subject};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::audit::{self, format_unix_secs};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Page, account, send, set_admin};
use s3db::Entity;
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
    /// alice and her `alice/proj`, under `[api] max_token_lifetime_days = max`
    /// (`None`: the key left out).
    async fn new(dir: &Path, max: Option<u32>) -> Env {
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
        self.token_with(&[ApiScope::RepoRead], lifetime).await
    }

    /// [`Self::token`] with `scopes` instead.
    async fn token_with(&self, scopes: &[ApiScope], lifetime: Lifetime) -> Token {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths: BTreeMap::from([(self.proj.clone(), BTreeSet::from(["docs".to_string()]))]),
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([(self.proj.clone(), Permission::Reporter)]);
        let (token, secret) =
            gitquarry_test_support::token_made_as_admin(&self.ctx, &self.owner, "agent", repos, grant, lifetime)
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
    let env = Env::new(dir.path(), Some(60)).await;
    let before = now();
    let token = env.token(Lifetime::Days(10)).await;
    let before_renewal = env.stored(&token).await.unwrap();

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
    assert_eq!(grant, was);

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
    let env = Env::new(dir.path(), Some(60)).await;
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
    let env = Env::new(dir.path(), Some(0)).await;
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
    let env = Env::new(dir.path(), Some(60)).await;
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
    let env = Env::new(dir.path(), Some(60)).await;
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
    let trail = env
        .call(Method::GET, "/_api/v1/tokens/self/audit", &token.bearer, None, None)
        .await;
    assert_eq!(trail.status, StatusCode::OK, "{}", trail.body);
    let items = json(&trail)["items"].as_array().unwrap().clone();
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["action"], "pat.renew");
    assert_eq!(items[0]["repo"], Value::Null);
    assert_eq!(items[0]["request_id"], "renew-1");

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
    let env = Env::new(dir.path(), Some(60)).await;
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
    let env = Env::new(dir.path(), Some(0)).await;
    let token = env.token(Lifetime::Days(1)).await;
    let (stored, etag) = PersonalAccessToken::get(env.ctx.backend().as_ref(), &env.ctx.cipher, token.uid.as_str())
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.expires_at = Some(format_unix_secs(now() - 1));
    let _ = stored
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
        let env = Env::new(dir.path(), Some(0)).await;
        let token = env.token(Lifetime::NoExpiry).await;
        assert_eq!(env.stored(&token).await.unwrap().expires_at, None);
        token.bearer
    };

    let ctx = Arc::new(AppContext {
        api_limits: ApiLimits::new(&ApiSection {
            max_token_lifetime_days: Some(30),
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
    let env = Env::new(dir.path(), Some(0)).await;
    let token = env.token(Lifetime::Default).await;
    for (method, uri) in [(Method::GET, SELF), (Method::POST, SELF), (Method::GET, RENEW)] {
        let page = env.call(method, uri, &token.bearer, None, None).await;
        assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED, "{uri}");
    }
}

/// Writes the token back as `change` leaves it, as time or an older release
/// would have.
async fn rewrite(env: &Env, token: &Token, change: impl FnOnce(&mut PersonalAccessToken)) {
    let (stored, etag) = PersonalAccessToken::get(env.ctx.backend().as_ref(), &env.ctx.cipher, token.uid.as_str())
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    change(&mut stored);
    let _ = stored
        .put(env.ctx.backend().as_ref(), &env.ctx.cipher, etag.as_deref())
        .await
        .unwrap();
}

/// Moves the token's `created_at` back to `secs`, as if it had been created
/// then.
async fn created_at(env: &Env, token: &Token, secs: u64) {
    rewrite(env, token, |stored| stored.created_at = format_unix_secs(secs)).await;
}

/// Under a maximum of 60 days, no sum of renewals takes a token past its
/// creation plus 60 days: a token made 50 days ago (and an hour) renews for
/// 10 days, not 11, and the default renewal stops at the cap.
#[tokio::test]
async fn renewals_never_take_a_token_past_its_creation_plus_the_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), Some(60)).await;
    let token = env.token(Lifetime::Days(10)).await;
    let created = now() - 50 * 86400 + 3600;
    created_at(&env, &token, created).await;
    let cap = format_unix_secs(created + 60 * 86400);

    let up_to = env.renew(&token, r#"{"days":10}"#).await;
    assert_eq!(up_to.status, StatusCode::OK, "{}", up_to.body);
    let renewed = env.stored(&token).await.unwrap().expires_at;

    let past = env.renew(&token, r#"{"days":11}"#).await;
    assert_eq!(past.status, StatusCode::FORBIDDEN, "{}", past.body);
    let body = json(&past);
    assert_eq!(body["code"], "forbidden");
    assert!(body["message"].as_str().unwrap().contains(&cap), "{body}");
    assert!(body["hint"].as_str().unwrap().contains("/_account/pat"), "{body}");
    assert_eq!(env.stored(&token).await.unwrap().expires_at, renewed);

    let dry = env
        .call(
            Method::POST,
            &format!("{RENEW}?dry_run=true"),
            &token.bearer,
            Some(r#"{"days":11}"#),
            None,
        )
        .await;
    assert_eq!(dry.status, StatusCode::FORBIDDEN, "{}", dry.body);

    let default = env.renew(&token, "{}").await;
    assert_eq!(default.status, StatusCode::OK, "{}", default.body);
    assert_eq!(json(&default)["expires_at"], cap.as_str());

    // A token made now, as the web UI makes one, still gets the whole maximum.
    let before = now();
    let fresh = env.token(Lifetime::Default).await;
    expires_in(
        env.stored(&fresh).await.unwrap().expires_at.as_deref().unwrap(),
        before,
        60,
    );
    // Not `{"days":60}`: the cap counts from creation, so asking for the whole
    // maximum again is refused as soon as the clock's second has moved.
    let fresh_renewal = env.renew(&fresh, "{}").await;
    assert_eq!(fresh_renewal.status, StatusCode::OK, "{}", fresh_renewal.body);
    expires_in(json(&fresh_renewal)["expires_at"].as_str().unwrap(), before, 60);
}

#[tokio::test]
async fn a_token_past_its_cap_is_never_renewed_but_still_works_until_it_expires() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), Some(60)).await;
    let token = env.token(Lifetime::Days(30)).await;
    created_at(&env, &token, now() - 61 * 86400).await;
    let expires = env.stored(&token).await.unwrap().expires_at;

    for body in ["{}", r#"{"days":1}"#] {
        let page = env.renew(&token, body).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{body}: {}", page.body);
    }
    assert_eq!(env.stored(&token).await.unwrap().expires_at, expires);
    let whoami = env.call(Method::GET, WHOAMI, &token.bearer, None, None).await;
    assert_eq!(whoami.status, StatusCode::OK, "{}", whoami.body);
}

#[tokio::test]
async fn under_a_maximum_a_token_without_a_creation_time_is_never_renewed() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), Some(60)).await;
    let token = env.token(Lifetime::Days(30)).await;
    let (stored, etag) = PersonalAccessToken::get(env.ctx.backend().as_ref(), &env.ctx.cipher, token.uid.as_str())
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.created_at = String::new();
    let _ = stored
        .put(env.ctx.backend().as_ref(), &env.ctx.cipher, etag.as_deref())
        .await
        .unwrap();

    let page = env.renew(&token, r#"{"days":1}"#).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(json(&page)["hint"].as_str().unwrap().contains("/_account/pat"));
}

/// Without a maximum there is no cap: an old token renews for what it asks.
#[tokio::test]
async fn without_a_maximum_an_old_token_still_renews() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), Some(0)).await;
    let token = env.token(Lifetime::Days(30)).await;
    created_at(&env, &token, now() - 400 * 86400).await;
    let before = now();

    let page = env.renew(&token, r#"{"days":365}"#).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    expires_in(json(&page)["expires_at"].as_str().unwrap(), before, 365);
}

/// With `[api] max_token_lifetime_days` left out, renewal is capped at the
/// token's creation plus a year, and the answer names that maximum.
#[tokio::test]
async fn an_absent_maximum_caps_renewal_at_creation_plus_a_year() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), None).await;
    let max = DEFAULT_MAX_LIFETIME_DAYS;
    let token = env.token(Lifetime::Default).await;
    let created = now() - 300 * 86400;
    created_at(&env, &token, created).await;
    let cap = format_unix_secs(created + u64::from(max) * 86400);

    let past = env.renew(&token, r#"{"days":90}"#).await;
    assert_eq!(past.status, StatusCode::FORBIDDEN, "{}", past.body);
    assert!(json(&past)["message"].as_str().unwrap().contains(&cap), "{}", past.body);

    let default = env.renew(&token, "{}").await;
    assert_eq!(default.status, StatusCode::OK, "{}", default.body);
    let body = json(&default);
    assert_eq!(body["expires_at"], cap.as_str());
    assert_eq!(body["max_lifetime_days"], max);

    let fresh = env.token(Lifetime::Default).await;
    let above = env.renew(&fresh, &format!(r#"{{"days":{}}}"#, max + 1)).await;
    assert_eq!(above.status, StatusCode::BAD_REQUEST, "{}", above.body);
    assert_eq!(json(&above)["code"], "invalid_parameter");
}

/// Its owner cut it short, and the token alone can't undo that.
#[tokio::test]
async fn a_token_cut_short_does_not_renew_itself_past_the_cut() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), None).await;
    let token = env.token(Lifetime::Default).await;
    let sooner = domain::pat::Edit {
        lifetime: Some(Lifetime::Days(7)),
        ..domain::pat::Edit::default()
    };
    let refused = domain::pat::Widening::Refused;
    let edited = domain::pat::edit(&env.ctx, &env.owner, token.uid.as_str(), &sooner, refused).await;
    assert!(matches!(edited.unwrap(), domain::pat::EditOutcome::Edited(_)));
    let cut = env.stored(&token).await.unwrap().expires_at;

    for uri in [format!("{RENEW}?dry_run=true"), RENEW.to_string()] {
        let page = env
            .call(Method::POST, &uri, &token.bearer, Some(r#"{"days":90}"#), None)
            .await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
        assert!(page.body.contains(cut.as_deref().unwrap()), "{}", page.body);
        assert_eq!(env.stored(&token).await.unwrap().expires_at, cut);
    }
    let page = env.renew(&token, "{}").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["expires_at"].as_str(), cut.as_deref());
    assert_eq!(env.stored(&token).await.unwrap().expires_at, cut);
}

/// The maximum of what the token can do counts from its creation, however
/// often it renews and also where the operator lifted the general one.
#[tokio::test]
async fn a_token_that_administers_something_renews_within_its_own_maximum() {
    for operator in [None, Some(0)] {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::new(dir.path(), operator).await;
        set_admin(&env.ctx, "alice", true).await;
        for (scope, max) in [
            (ApiScope::AdminRead, 30),
            (ApiScope::AdminWrite, 30),
            (ApiScope::RepoAdmin, 90),
        ] {
            let before = now();
            let token = env.token_with(&[scope], Lifetime::Days(5)).await;

            let above = env.renew(&token, &format!(r#"{{"days":{}}}"#, max + 1)).await;
            assert_eq!(above.status, StatusCode::BAD_REQUEST, "{scope:?}: {}", above.body);
            let message = json(&above)["message"].as_str().unwrap().to_string();
            assert!(message.contains(&format!("at most {max} days")), "{message}");
            let default = env.renew(&token, "{}").await;
            assert_eq!(default.status, StatusCode::OK, "{scope:?}: {}", default.body);
            let default = json(&default);
            expires_in(default["expires_at"].as_str().unwrap(), before, 30);
            assert_eq!(default["max_lifetime_days"], max, "{scope:?}");

            let created = now() - (max - 10) * 86400;
            created_at(&env, &token, created).await;
            let cap = format_unix_secs(created + max * 86400);
            let past = env.renew(&token, r#"{"days":11}"#).await;
            assert_eq!(past.status, StatusCode::FORBIDDEN, "{scope:?}: {}", past.body);
            assert!(past.body.contains(&cap), "{}", past.body);
            let default = env.renew(&token, "{}").await;
            assert_eq!(json(&default)["expires_at"], cap.as_str(), "{scope:?}");

            created_at(&env, &token, now() - max * 86400).await;
            for body in ["{}", r#"{"days":1}"#] {
                let over = env.renew(&token, body).await;
                assert_eq!(over.status, StatusCode::FORBIDDEN, "{scope:?} {body}: {}", over.body);
            }
        }
    }
}

/// One stored before there was a maximum goes on working for as long as it was
/// given; only a renewal or a chosen lifetime brings it within.
#[tokio::test]
async fn a_token_stored_past_its_maximum_keeps_its_expiry_until_it_is_renewed() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), None).await;
    set_admin(&env.ctx, "alice", true).await;
    for expires_at in [Some(format_unix_secs(now() + 300 * 86400)), None] {
        let before = now();
        let token = env.token_with(&[ApiScope::AdminRead], Lifetime::Default).await;
        rewrite(&env, &token, |stored| stored.expires_at.clone_from(&expires_at)).await;

        let whoami = env.call(Method::GET, WHOAMI, &token.bearer, None, None).await;
        assert_eq!(whoami.status, StatusCode::OK, "{}", whoami.body);
        assert_eq!(env.stored(&token).await.unwrap().expires_at, expires_at);
        let above = env.renew(&token, r#"{"days":200}"#).await;
        assert_eq!(above.status, StatusCode::BAD_REQUEST, "{}", above.body);
        assert_eq!(env.stored(&token).await.unwrap().expires_at, expires_at);

        let renewed = env.renew(&token, "{}").await;
        assert_eq!(renewed.status, StatusCode::OK, "{}", renewed.body);
        expires_in(json(&renewed)["expires_at"].as_str().unwrap(), before, 30);
    }
}

/// Another token gives it no time a renewal wouldn't, by renewing it or by
/// editing it, even one that never expires itself.
#[tokio::test]
async fn another_token_takes_none_past_its_creation_plus_its_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), Some(0)).await;
    let scopes = [ApiScope::AccountWrite, ApiScope::RepoAdmin];
    let caller = env.token_with(&scopes, Lifetime::Default).await;
    rewrite(&env, &caller, |stored| stored.expires_at = None).await;
    let other = env.token_with(&[ApiScope::RepoAdmin], Lifetime::Days(5)).await;
    created_at(&env, &other, now() - 80 * 86400).await;
    let expires = env.stored(&other).await.unwrap().expires_at;

    let uri = format!("/_api/v1/tokens/{}", other.uid);
    let (renew, edit) = (Method::POST, Method::PATCH);
    for (method, uri, body) in [
        (&renew, format!("{uri}/renew"), r#"{"days":11}"#),
        (&edit, uri.clone(), r#"{"expires_days":11}"#),
        (&edit, format!("{uri}?dry_run=true"), r#"{"expires_days":11}"#),
    ] {
        let page = env.call(method.clone(), &uri, &caller.bearer, Some(body), None).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{method} {uri}: {}", page.body);
        assert_eq!(env.stored(&other).await.unwrap().expires_at, expires);
    }
    let within = env
        .call(edit, &uri, &caller.bearer, Some(r#"{"expires_days":9}"#), None)
        .await;
    assert_eq!(within.status, StatusCode::OK, "{}", within.body);
}

/// A `repo:admin` token that a release up to 0.8.0 made for somebody who never was
/// an instance admin, stored as creating repos in any namespace all the same.
#[tokio::test]
async fn an_ordinary_repo_admin_token_renews_and_loses_only_the_creation_it_never_had() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), None).await;
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoAdmin]),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(env.proj.clone(), Permission::Owner)]);
    let (record, secret) = domain::pat::create_api(&env.ctx, &env.owner, "agent", repos, grant, Lifetime::Days(10))
        .await
        .unwrap()
        .unwrap();
    let token = Token {
        uid: record.uid,
        bearer: format!("Bearer {secret}"),
    };
    gitquarry_test_support::stored_by_names(
        env.ctx.backend().as_ref(),
        &env.ctx.cipher,
        &token.uid,
        &[ApiScope::RepoAdmin],
    )
    .await;
    let made = env.stored(&token).await.unwrap();
    let held = made.api.as_ref().unwrap().translated().into_owned();
    assert_eq!(held.create_in, Some(CreateIn::Instance));

    let dry = format!("{RENEW}?dry_run=true");
    let page = env.call(Method::POST, &dry, &token.bearer, Some("{}"), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(env.stored(&token).await.unwrap().api, made.api);

    let page = env.renew(&token, "{}").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let renewed = env.stored(&token).await.unwrap().api.unwrap().translated().into_owned();
    let mut expected = held;
    expected.create_in = None;
    expected.permissions.remove(&Subject::RepoCreate);
    assert_eq!(renewed, expected);
    assert_eq!(env.renew(&token, "{}").await.status, StatusCode::OK);

    let trail = audit::list_recent(&env.ctx.backend, &env.ctx.cipher).await.unwrap();
    let dropped = trail
        .iter()
        .filter(|entry| entry.action == "pat.renew")
        .filter_map(|entry| entry.detail.as_deref())
        .filter(|detail| detail.contains("create_in: instance -> none"))
        .count();
    assert_eq!(dropped, 1);
}

/// Every way a token renews, for one whose owner was an instance admin when it
/// was made and isn't any more.
#[tokio::test]
async fn a_demoted_admin_token_with_admin_permissions_or_instance_creation_is_not_renewed() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), None).await;
    let caller = env.token_with(
        &[ApiScope::AccountWrite, ApiScope::AdminWrite, ApiScope::RepoRead],
        Lifetime::Default,
    );
    let caller = caller.await;
    let administers = env.token_with(&[ApiScope::AdminRead], Lifetime::Days(5)).await;
    let anywhere = env.token_with(&[ApiScope::RepoRead], Lifetime::Days(5)).await;
    rewrite(&env, &anywhere, |stored| {
        let mut grant = stored.api.take().unwrap().translated().into_owned();
        grant.permissions.insert(Subject::RepoCreate, Level::Write);
        grant.create_in = Some(CreateIn::Instance);
        stored.api = Some(grant);
    })
    .await;

    for token in [&administers, &anywhere] {
        let before = env.stored(token).await.unwrap();
        let other = format!("/_api/v1/tokens/{}/renew", token.uid);
        for (uri, bearer) in [
            (RENEW.to_string(), &token.bearer),
            (format!("{RENEW}?dry_run=true"), &token.bearer),
        ] {
            let page = env.call(Method::POST, &uri, bearer, Some("{}"), None).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{uri}: {}", page.body);
            assert!(page.body.contains("instance admin"), "{}", page.body);
        }
        for uri in [other.clone(), format!("{other}?dry_run=true")] {
            let page = env.call(Method::POST, &uri, &caller.bearer, Some("{}"), None).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{uri}: {}", page.body);
        }
        let renewed = domain::pat::renew(&env.ctx, &token.uid, None).await.unwrap();
        assert!(
            matches!(renewed, Renewal::Refused(RenewalError::OwnerNotAdmin)),
            "{renewed:?}"
        );
        let after = env.stored(token).await.unwrap();
        assert_eq!((after.api, after.expires_at), (before.api, before.expires_at));
    }
    // By a token that covers it, so that this refusal is not the coverage one.
    let page = env
        .call(
            Method::POST,
            &format!("/_api/v1/tokens/{}/renew", administers.uid),
            &caller.bearer,
            Some("{}"),
            None,
        )
        .await;
    assert!(page.body.contains("instance admin"), "{}", page.body);

    let whoami = env.call(Method::GET, WHOAMI, &administers.bearer, None, None).await;
    assert_eq!(whoami.status, StatusCode::OK, "{}", whoami.body);
    let revoked = env.call(Method::DELETE, SELF, &anywhere.bearer, None, None).await;
    assert_eq!(revoked.status, StatusCode::OK, "{}", revoked.body);
}

/// `gq mcp` drops an answer when `whoami`, asked after it, says the token was
/// given more; the two can be served by different instances.
#[tokio::test]
async fn whoami_tells_at_once_what_another_process_gave_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = Env::new(&dir.path().join("elsewhere"), None).await;
    let token = elsewhere.token(Lifetime::Default).await;
    let backend = Arc::clone(&elsewhere.ctx.backend);
    let server = Env {
        ctx: Arc::new(AppContext {
            backend: Arc::new(s3db::CachedBackend::new(backend, s3db::CacheConfig::default())),
            cipher: Arc::clone(&elsewhere.ctx.cipher),
            ..gitquarry_test_support::ctx(&dir.path().join("server"))
        }),
        owner: elsewhere.owner.clone(),
        proj: elsewhere.proj.clone(),
    };
    let held = async || {
        let page = server.call(Method::GET, WHOAMI, &token.bearer, None, None).await;
        json(&page)["token"]["permissions"].clone()
    };
    assert!(held().await["confidential_issues"].is_null());

    let widened = domain::pat::Edit {
        permissions: Some(Permissions {
            levels: BTreeMap::from([
                (Subject::Issues, Level::Read),
                (Subject::ConfidentialIssues, Level::Read),
            ]),
            ..Permissions::default()
        }),
        ..domain::pat::Edit::default()
    };
    let (edited, _) = domain::pat::edit_confirmed(&elsewhere.ctx, &elsewhere.owner, token.uid.as_str(), &widened)
        .await
        .unwrap();
    assert!(matches!(edited, domain::pat::EditOutcome::Edited(_)));
    assert_eq!(held().await["confidential_issues"], "read");
}
