//! `/_login`, `/_login_totp`, `/_login_oidc`, `/_callback` and `/_logout`,
//! driven as a browser would: real form posts through `router()`, the
//! anchor/session cookies taken from `Set-Cookie` and sent back, CSRF tokens
//! read out of the page that embeds them.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::{access, domain};
use gitquarry_core::backup::inventory::Class;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_test_support::{PASSWORD, Page, Session, ctx, post_form, send, user};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// `LoginAttempts`' `LOGIN_MAX_ATTEMPTS`: failures before the penalty starts.
const MAX_ATTEMPTS: usize = 5;

/// An OIDC client that never needs its provider: every assertion here stops
/// at the flow-cookie checks `/_callback` runs before any token exchange.
fn offline_oidc_client() -> gitquarry_auth_crypto::oidc::OidcClient {
    use openidconnect::core::{CoreClient, CoreProviderMetadata, CoreResponseType, CoreSubjectIdentifierType};
    use openidconnect::{
        AuthUrl, ClientId, ClientSecret, EmptyAdditionalProviderMetadata, IssuerUrl, JsonWebKeySetUrl, RedirectUrl,
        ResponseTypes, TokenUrl,
    };
    let metadata = CoreProviderMetadata::new(
        IssuerUrl::new("https://idp.invalid".to_string()).unwrap(),
        AuthUrl::new("https://idp.invalid/authorize".to_string()).unwrap(),
        JsonWebKeySetUrl::new("https://idp.invalid/jwks".to_string()).unwrap(),
        vec![ResponseTypes::new(vec![CoreResponseType::Code])],
        vec![CoreSubjectIdentifierType::Public],
        vec![],
        EmptyAdditionalProviderMetadata {},
    );
    CoreClient::from_provider_metadata(
        metadata,
        ClientId::new("gitquarry".to_string()),
        Some(ClientSecret::new("secret".to_string())),
    )
    .set_token_uri(TokenUrl::new("https://idp.invalid/token".to_string()).unwrap())
    .set_redirect_uri(RedirectUrl::new("https://git.invalid/_callback".to_string()).unwrap())
}

/// The full `Set-Cookie` line for `name`, attributes included.
fn set_cookie_line(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(&format!("{name}=")))
        .map(str::to_string)
}

/// A fresh `/_login` visit: the anchor cookie it plants plus the token its
/// form carries.
async fn login_form(app: &axum::Router) -> (String, String) {
    let page = Session::get_as(app, "/_login", None).await;
    assert_eq!(page.status, StatusCode::OK);
    (page.cookie("login-csrf"), page.csrf())
}

async fn submit_login(app: &axum::Router, username: &str, password: &str, return_to: &str) -> Page {
    let (anchor, csrf) = login_form(app).await;
    post_form(
        app,
        "/_login",
        Some(&anchor),
        &[
            ("csrf", &csrf),
            ("username", username),
            ("password", password),
            ("return_to", return_to),
        ],
    )
    .await
}

/// Whether `cookie` still opens an account page rather than bouncing to
/// `/_login` — the observable meaning of "this session is valid".
async fn session_is_live(app: &axum::Router, cookie: &str) -> bool {
    let response = Session::get_as(app, "/_account/security", Some(cookie)).await;
    match response.status {
        StatusCode::OK => true,
        StatusCode::SEE_OTHER => {
            assert!(response.location().starts_with("/_login?return_to="));
            false
        }
        other => panic!("unexpected {other}"),
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn sealed_cookie(ctx: &AppContext, name: &str, json: &str) -> String {
    let sealed = ctx
        .cipher
        .seal(name, json.as_bytes(), CompressionStrategy::None)
        .unwrap();
    format!("{name}={}", B64.encode(sealed))
}

fn metrics_gauge(body: &str) -> &str {
    body.lines()
        .find_map(|l| l.strip_prefix("gitquarry_login_penalised_active "))
        .unwrap()
}

async fn app_with_alice(root: &std::path::Path) -> (Arc<AppContext>, axum::Router) {
    let ctx = ctx(root);
    user(&ctx, "alice", false).await;
    let ctx = Arc::new(ctx);
    (Arc::clone(&ctx), gitquarry_webui::webui::router(ctx))
}

#[tokio::test]
async fn login_page_plants_a_short_lived_httponly_csrf_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app) = app_with_alice(dir.path()).await;

    let response = Session::get_as(&app, "/_login", None).await;
    assert_eq!(response.status, StatusCode::OK);
    let line = set_cookie_line(&response.headers, "login-csrf").unwrap();
    assert!(
        line.ends_with("; Path=/; HttpOnly; SameSite=Lax; Max-Age=600"),
        "{line}"
    );
    let html = response.body;
    assert!(html.contains(r#"action="/_login""#), "{html}");
    assert!(html.contains(r#"type="password" name="password""#), "{html}");

    // Behind a TLS-terminating proxy the cookie must refuse plain HTTP.
    let request = Request::get("/_login")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())
        .unwrap();
    let response = send(&app, request).await;
    let line = set_cookie_line(&response.headers, "login-csrf").unwrap();
    assert!(line.contains("; Secure"), "{line}");
}

#[tokio::test]
async fn correct_password_issues_a_session_and_redirects_to_return_to() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app) = app_with_alice(dir.path()).await;

    let response = submit_login(&app, "alice", PASSWORD, "/team/proj?view=log").await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/team/proj?view=log");
    let line = set_cookie_line(&response.headers, "web-session").unwrap();
    assert!(
        line.ends_with("; Path=/; HttpOnly; SameSite=Lax; Max-Age=604800"),
        "{line}"
    );

    let session = response.cookie("web-session");
    let response = Session::get_as(&app, "/_account/security", Some(&session)).await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(response.body.contains("<strong>alice</strong>"));
}

#[tokio::test]
async fn a_foreign_return_to_falls_back_to_root() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app) = app_with_alice(dir.path()).await;

    // Protocol-relative `//evil.com` resolves as `https://evil.com`, and
    // WHATWG URL parsing turns `/\evil.com` into the same thing for http(s),
    // and strips tab/CR/LF so `/\t/evil.com` lands there too.
    let hostile_paths = [
        "https://evil.com",
        "evil.com",
        "//evil.com",
        "/\\evil.com",
        "/\t/evil.com",
        "/\r\n/evil.com",
        "",
    ];
    for hostile in hostile_paths {
        let response = submit_login(&app, "alice", PASSWORD, hostile).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{hostile}");
        assert_eq!(response.location(), "/", "{hostile}");
    }

    // The landing page sanitizes too, so the hidden field it hands the form
    // never carries the hostile value forward in the first place.
    let response = Session::get_as(&app, "/_login?return_to=%2F%2Fevil.com", None).await;
    let html = response.body;
    assert!(html.contains(r#"name="return_to" value="/""#), "{html}");
    assert!(!html.contains("evil.com"), "{html}");
}

#[tokio::test]
async fn a_wrong_password_or_unknown_user_rerenders_the_form_without_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app) = app_with_alice(dir.path()).await;

    for (username, password) in [("alice", "wrong"), ("nobody", PASSWORD)] {
        let response = submit_login(&app, username, password, "/").await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{username}");
        assert!(set_cookie_line(&response.headers, "web-session").is_none());
        let html = response.body;
        // The same message and both fields flagged either way, so a guesser
        // can't tell which half was wrong; the username is kept for a retry.
        assert!(html.contains("wrong username or password"), "{html}");
        assert_eq!(html.matches(r#"class="field invalid""#).count(), 2, "{html}");
        assert!(
            html.contains(&format!(r#"name="username" size="30" value="{username}""#)),
            "{html}"
        );
        assert!(html.contains(r#"name="csrf" value=""#), "{html}");
    }
}

#[tokio::test]
async fn a_login_post_without_its_csrf_anchor_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app) = app_with_alice(dir.path()).await;
    let fields = [("username", "alice"), ("password", PASSWORD), ("csrf", "forged")];

    let response = post_form(&app, "/_login", None, &fields).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(set_cookie_line(&response.headers, "web-session").is_none());

    // A real anchor doesn't help a token that wasn't derived from it.
    let (anchor, _csrf) = login_form(&app).await;
    let response = post_form(&app, "/_login", Some(&anchor), &fields).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(set_cookie_line(&response.headers, "web-session").is_none());
}

#[tokio::test]
async fn repeated_failures_are_throttled_until_a_successful_login() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = app_with_alice(dir.path()).await;

    for _ in 0..MAX_ATTEMPTS {
        let response = submit_login(&app, "alice", "wrong", "/").await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
    }
    let metrics = Session::get_as(&app, "/_metrics", None).await.body;
    assert_eq!(metrics_gauge(&metrics), "1", "{metrics}");
    assert_eq!(ctx.login_attempts.penalty("alice"), std::time::Duration::from_secs(1));
    // Keyed per username: a different account isn't slowed by alice's.
    assert!(ctx.login_attempts.penalty("bob").is_zero());

    // Slowed, not locked: the real owner still gets in, and that clears it.
    Session::login(&app, "alice").await;
    let metrics = Session::get_as(&app, "/_metrics", None).await.body;
    assert_eq!(metrics_gauge(&metrics), "0", "{metrics}");
    assert!(ctx.login_attempts.penalty("alice").is_zero());
}

#[tokio::test]
async fn logout_needs_the_session_csrf_token_and_then_clears_the_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app) = app_with_alice(dir.path()).await;
    let session = Session::login(&app, "alice").await.cookie;

    let response = post_form(&app, "/_logout", Some(&session), &[("csrf", "forged")]).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(set_cookie_line(&response.headers, "web-session").is_none());

    // The token the topbar's own logout form carries.
    let page = Session::get_as(&app, "/", Some(&session)).await;
    assert!(page.body.contains(r#"action="/_logout""#), "{}", page.body);
    let response = post_form(&app, "/_logout", Some(&session), &[("csrf", &page.csrf())]).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/");
    let line = set_cookie_line(&response.headers, "web-session").unwrap();
    assert!(line.starts_with("web-session=; "), "{line}");
    assert!(line.ends_with("; Max-Age=0"), "{line}");
}

/// A cookie naming the account by name alone, as every one sealed before
/// the uid was stamped in did, opens nothing: the name may belong to a
/// different account by now.
#[tokio::test]
async fn a_session_cookie_without_the_account_uid_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = app_with_alice(dir.path()).await;
    let exp = now_secs() + 3600;
    let uid = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid;

    let legacy = sealed_cookie(
        &ctx,
        "web-session",
        &format!(r#"{{"subject":{{"Username":"alice"}},"exp":{exp}}}"#),
    );
    assert!(!session_is_live(&app, &legacy).await);

    let current = sealed_cookie(
        &ctx,
        "web-session",
        &format!(r#"{{"subject":{{"Username":"alice"}},"exp":{exp},"uid":"{uid}"}}"#),
    );
    assert!(session_is_live(&app, &current).await);

    // Its own `exp` is the deadline, whatever `Max-Age` the browser ignored.
    let expired = sealed_cookie(
        &ctx,
        "web-session",
        &format!(
            r#"{{"subject":{{"Username":"alice"}},"exp":{},"uid":"{uid}"}}"#,
            now_secs() - 1
        ),
    );
    assert!(!session_is_live(&app, &expired).await);

    // A password change bumps the stored epoch, revoking the old cookie.
    let _ = domain::user::set_password(
        &ctx,
        "alice",
        Some("a brand new passphrase"),
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert!(!session_is_live(&app, &current).await);
}

/// Regression for #396: a new account under a deleted one's name starts at
/// the same epoch, so the old account's cookie used to open it.
#[tokio::test]
async fn a_session_of_a_deleted_account_does_not_open_a_new_one_under_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = app_with_alice(dir.path()).await;
    let old = Session::login(&app, "alice").await;
    assert!(session_is_live(&app, &old.cookie).await);

    domain::user::delete(&ctx, "alice").await.unwrap();
    user(&ctx, "alice", false).await;
    assert!(!session_is_live(&app, &old.cookie).await);
    let new = Session::login(&app, "alice").await;
    assert!(session_is_live(&app, &new.cookie).await);
}

/// The backup brings back the account as it was when the cookie still counted.
#[tokio::test]
async fn a_session_ended_before_a_restore_stays_ended_after_it() {
    for deleted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app) = app_with_alice(dir.path()).await;
        let stolen = Session::login(&app, "alice").await;
        let (bucket, cipher) = (ctx.backend(), &ctx.cipher);
        let mut run = BackupRun::starting("self", Trigger::Cli);
        snapshot::capture(&bucket, cipher, &bucket, cipher, "s1", &[Class::Entities], 2, &mut run)
            .await
            .unwrap();
        if deleted {
            domain::user::delete(&ctx, "alice").await.unwrap();
        } else {
            domain::user::revoke_sessions(&ctx, "alice", gitquarry_i18n::Locale::En)
                .await
                .unwrap();
        }
        assert!(!session_is_live(&app, &stolen.cookie).await);

        let restored = snapshot::restore(&bucket, cipher, bucket.as_ref(), cipher, "s1", Mode::Apply).await;
        assert!(restored.unwrap().failures.is_empty());

        assert!(!session_is_live(&app, &stolen.cookie).await, "deleted: {deleted}");
        if !deleted {
            let new = Session::login(&app, "alice").await;
            assert!(session_is_live(&app, &new.cookie).await);
        }
    }
}

/// The bucket is a replica: it knows neither the sessions that ended after its last
/// copy nor how many epochs they went through.
#[tokio::test]
async fn no_session_counts_after_ending_them_all_on_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = app_with_alice(dir.path()).await;
    let ended_at_the_source = Session::login(&app, "alice").await;
    assert!(session_is_live(&app, &ended_at_the_source.cookie).await);
    let bucket = ctx.backend();
    let epoch = || async {
        let found = access::get_user(bucket.as_ref(), &ctx.cipher, "alice").await;
        found.unwrap().0.unwrap().session_epoch
    };
    let before = epoch().await;

    let ended = domain::sessions::revoke_all(&ctx).await.unwrap();

    assert_eq!((ended.accounts, ended.failures.len()), (1, 0));
    assert!(!session_is_live(&app, &ended_at_the_source.cookie).await);
    let now = epoch().await;
    assert!(now > before + 1000, "{now}: one the source may have given out");
    let new = Session::login(&app, "alice").await;
    assert!(session_is_live(&app, &new.cookie).await);
}

async fn enable_totp_with_recovery_code(ctx: &AppContext, username: &str, code: &str) {
    let (user, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    let mut user = user.unwrap();
    user.totp_secret = Some(gitquarry_auth_crypto::totp::generate_secret());
    user.totp_enabled = true;
    user.totp_recovery_codes = vec![gitquarry_auth_crypto::password::hash_password(code).unwrap()];
    let _ = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_totp_account_gets_a_pending_step_and_no_session_until_the_code_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = app_with_alice(dir.path()).await;
    enable_totp_with_recovery_code(&ctx, "alice", "aaaa-bbbb-cccc-dddd").await;

    let response = submit_login(&app, "alice", PASSWORD, "/team/proj").await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_login_totp");
    assert!(set_cookie_line(&response.headers, "web-session").is_none());
    let line = set_cookie_line(&response.headers, "pending-totp").unwrap();
    assert!(line.ends_with("; HttpOnly; SameSite=Lax; Max-Age=300"), "{line}");
    let pending = response.cookie("pending-totp");

    let page = Session::get_as(&app, "/_login_totp", Some(&pending)).await;
    assert!(page.body.contains(r#"action="/_login_totp""#), "{}", page.body);
    let csrf = page.csrf();

    let response = post_form(
        &app,
        "/_login_totp",
        Some(&pending),
        &[("csrf", "forged"), ("code", "aaaa-bbbb-cccc-dddd")],
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(set_cookie_line(&response.headers, "web-session").is_none());

    let response = post_form(
        &app,
        "/_login_totp",
        Some(&pending),
        &[("csrf", &csrf), ("code", "not-a-code")],
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(set_cookie_line(&response.headers, "web-session").is_none());

    let response = post_form(
        &app,
        "/_login_totp",
        Some(&pending),
        &[("csrf", &csrf), ("code", "aaaa-bbbb-cccc-dddd")],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/team/proj");
    let session = response.cookie("web-session");
    let cleared = set_cookie_line(&response.headers, "pending-totp").unwrap();
    assert!(
        cleared.starts_with("pending-totp=; ") && cleared.ends_with("; Max-Age=0"),
        "{cleared}"
    );
    assert!(session_is_live(&app, &session).await);

    // A recovery code is single-use, even replayed with the same pending cookie.
    let response = post_form(
        &app,
        "/_login_totp",
        Some(&pending),
        &[("csrf", &csrf), ("code", "aaaa-bbbb-cccc-dddd")],
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(set_cookie_line(&response.headers, "web-session").is_none());
}

#[tokio::test]
async fn the_totp_step_refuses_a_missing_or_expired_pending_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = app_with_alice(dir.path()).await;

    let response = Session::get_as(&app, "/_login_totp", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_login");

    // Sealed before `exp` existed: reads as `0`, already past, so it fails
    // closed rather than being a "password already matched" claim forever.
    let legacy = sealed_cookie(&ctx, "pending-totp", r#"{"username":"alice","return_to":"/"}"#);
    let csrf = Session::get_as(&app, "/_login_totp", Some(&legacy)).await.csrf();
    let response = post_form(
        &app,
        "/_login_totp",
        Some(&legacy),
        &[("csrf", &csrf), ("code", "123456")],
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(response.body.contains("no login in progress"));
}

/// Whoever had the password must not finish with it once it no longer opens the
/// account, nor in another account that took the name.
#[tokio::test]
async fn a_half_way_login_ends_with_the_password_it_was_made_with() {
    for change in ["password", "sessions", "account"] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app) = app_with_alice(dir.path()).await;
        enable_totp_with_recovery_code(&ctx, "alice", "aaaa-bbbb-cccc-dddd").await;
        let pending = submit_login(&app, "alice", PASSWORD, "/").await.cookie("pending-totp");
        let csrf = Session::get_as(&app, "/_login_totp", Some(&pending)).await.csrf();

        let locale = gitquarry_i18n::Locale::En;
        match change {
            "password" => {
                let stored = domain::user::set_password(&ctx, "alice", Some("another-long-password"), locale).await;
                assert_eq!(stored.unwrap(), gitquarry_core::storage::Cas::Ok);
            }
            "sessions" => domain::user::revoke_sessions(&ctx, "alice", locale).await.unwrap(),
            _ => {
                domain::user::delete(&ctx, "alice").await.unwrap();
                user(&ctx, "alice", false).await;
                enable_totp_with_recovery_code(&ctx, "alice", "aaaa-bbbb-cccc-dddd").await;
            }
        }

        let form = [("csrf", csrf.as_str()), ("code", "aaaa-bbbb-cccc-dddd")];
        let response = post_form(&app, "/_login_totp", Some(&pending), &form).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{change}");
        assert!(
            response.body.contains("no login in progress"),
            "{change}: {}",
            response.body
        );
        assert!(set_cookie_line(&response.headers, "web-session").is_none(), "{change}");

        // Nor was the code spent.
        let password = if change == "password" {
            "another-long-password"
        } else {
            PASSWORD
        };
        let pending = submit_login(&app, "alice", password, "/").await.cookie("pending-totp");
        let csrf = Session::get_as(&app, "/_login_totp", Some(&pending)).await.csrf();
        let form = [("csrf", csrf.as_str()), ("code", "aaaa-bbbb-cccc-dddd")];
        let response = post_form(&app, "/_login_totp", Some(&pending), &form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{change}: {}", response.body);
    }
}

/// One sealed by a release that didn't say whose it was.
#[tokio::test]
async fn a_pending_cookie_that_names_no_account_opens_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = app_with_alice(dir.path()).await;
    enable_totp_with_recovery_code(&ctx, "alice", "aaaa-bbbb-cccc-dddd").await;
    let exp = now_secs() + 200;
    let old = format!(r#"{{"username":"alice","return_to":"/","exp":{exp}}}"#);
    let old = sealed_cookie(&ctx, "pending-totp", &old);
    let csrf = Session::get_as(&app, "/_login_totp", Some(&old)).await.csrf();

    let form = [("csrf", csrf.as_str()), ("code", "aaaa-bbbb-cccc-dddd")];
    let response = post_form(&app, "/_login_totp", Some(&old), &form).await;

    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(set_cookie_line(&response.headers, "web-session").is_none());
}

#[tokio::test]
async fn the_oidc_callback_checks_its_flow_cookie_before_any_token_exchange() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(AppContext {
        oidc: Some(offline_oidc_client()),
        ..ctx(dir.path())
    });
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));

    let response = Session::get_as(&app, "/_login_oidc?return_to=%2F%2Fevil.com", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(response.location().starts_with("https://idp.invalid/authorize?"));
    let line = set_cookie_line(&response.headers, "oidc-flow").unwrap();
    assert!(line.ends_with("; HttpOnly; SameSite=Lax; Max-Age=600"), "{line}");
    let flow = response.cookie("oidc-flow");

    let response = Session::get_as(&app, "/_callback?code=c&state=s", None).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);

    // The IdP's `state` has to echo the one this browser's flow started with.
    let response = Session::get_as(&app, "/_callback?code=c&state=forged", Some(&flow)).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(response.body.contains("state mismatch"));

    // Sealed before `exp` existed: already expired, even with a matching state.
    let legacy = sealed_cookie(
        &ctx,
        "oidc-flow",
        r#"{"csrf":"s","nonce":"n","pkce_verifier":"v","return_to":"/"}"#,
    );
    let response = Session::get_as(&app, "/_callback?code=c&state=s", Some(&legacy)).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(set_cookie_line(&response.headers, "web-session").is_none());
}
