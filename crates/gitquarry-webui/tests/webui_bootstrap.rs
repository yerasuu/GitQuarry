//! The first-boot gate: `/_bootstrap` trades the startup token for a grant
//! cookie, and nothing else opens the admin pages while login is
//! unconfigured.

use axum::http::{StatusCode, header};
use base64::Engine;
use gitquarry_test_support::{Page, Session, post_form};
use gitquarry_webui::webui::bootstrap::{hold_link, offer_link};
use gitquarry_webui::webui::startup_link::{LinkFile, LinkOutput};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Duration;

/// `webui::bootstrap::BOOTSTRAP_COOKIE`, private to the crate.
const BOOTSTRAP_COOKIE: &str = "bootstrap-grant";

async fn get(ctx: &Arc<gitquarry_core::app::AppContext>, path: &str, cookie: Option<&str>) -> Page {
    Session::get_as(&gitquarry_webui::webui::router(Arc::clone(ctx)), path, cookie).await
}

/// A grant sealed the way `/_bootstrap` seals one, but under `aad` and with
/// an arbitrary deadline — what a forger holding the right cipher output
/// for the wrong purpose, or a stale cookie, would present.
fn sealed_cookie(ctx: &gitquarry_core::app::AppContext, aad: &str, exp: u64) -> String {
    let sealed = ctx
        .cipher
        .seal(
            aad,
            format!(r#"{{"exp":{exp}}}"#).as_bytes(),
            gitquarry_core::crypto::CompressionStrategy::None,
        )
        .unwrap();
    format!(
        "{BOOTSTRAP_COOKIE}={}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sealed)
    )
}

/// One `fmt` layer write, forwarded to whoever holds the receiving end.
struct Capture(Sender<Vec<u8>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.send(buf.to_vec()).expect("the capture outlives its subscriber");
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn link_path(ctx: &gitquarry_core::app::AppContext) -> PathBuf {
    ctx.mirrors_root.join(".bootstrap-link")
}

/// Everything `offer_link` logs with its link stored in a file, as at startup,
/// and that file.
async fn startup(ctx: &gitquarry_core::app::AppContext) -> (String, Option<LinkFile>) {
    startup_with(ctx, LinkOutput::File(link_path(ctx))).await
}

async fn startup_with(ctx: &gitquarry_core::app::AppContext, output: LinkOutput) -> (String, Option<LinkFile>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || Capture(tx.clone()))
        .finish();
    // Thread-scoped, which covers every await below only because
    // `#[tokio::test]`'s runtime is current-thread.
    let guard = tracing::subscriber::set_default(subscriber);
    let file = offer_link(ctx, "127.0.0.1:8080", output).await;
    drop(guard);
    (String::from_utf8(rx.try_iter().flatten().collect()).unwrap(), file)
}

/// The token of the `/_bootstrap?token=…` link in `text`.
fn token_in(text: &str) -> String {
    let marker = "http://127.0.0.1:8080/_bootstrap?token=";
    let (_, rest) = text
        .split_once(marker)
        .unwrap_or_else(|| panic!("no bootstrap link in {text:?}"));
    rest.split_whitespace().next().unwrap().to_string()
}

/// The token of the stored link, read as the operator would.
async fn stored_token(ctx: &gitquarry_core::app::AppContext) -> String {
    let (log, file) = startup(ctx).await;
    let file = file.unwrap_or_else(|| panic!("no bootstrap link stored: {log}"));
    token_in(&std::fs::read_to_string(file.path()).unwrap())
}

/// The `name=value` half of the grant `/_bootstrap` hands out.
async fn exchange_token(ctx: &Arc<gitquarry_core::app::AppContext>) -> String {
    let token = stored_token(ctx).await;
    let response = get(ctx, &format!("/_bootstrap?token={token}"), None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_users");
    let set_cookie = response.headers[header::SET_COOKIE].to_str().unwrap();
    assert!(set_cookie.starts_with(&format!("{BOOTSTRAP_COOKIE}=")), "{set_cookie}");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=3600"), "{set_cookie}");
    set_cookie.split(';').next().unwrap().to_string()
}

async fn users_page_status(ctx: &Arc<gitquarry_core::app::AppContext>, cookie: Option<&str>) -> StatusCode {
    get(ctx, "/_users", cookie).await.status
}

#[tokio::test]
async fn no_cookie_is_no_grant() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    assert_eq!(users_page_status(&ctx, None).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_forged_cookie_is_no_grant() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    // Plausible-looking base64 that was never sealed by this cipher: the
    // whole point of sealing the grant rather than storing a flag.
    let cookie = format!("{BOOTSTRAP_COOKIE}=eyJleHAiOjk5OTk5OTk5OTl9");
    assert_eq!(users_page_status(&ctx, Some(&cookie)).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_cookie_sealed_under_another_name_is_no_grant() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    // Right cipher, wrong AAD — a session cookie can't be replayed as a
    // bootstrap grant.
    let cookie = sealed_cookie(&ctx, "web-session", 9_999_999_999);
    assert_eq!(users_page_status(&ctx, Some(&cookie)).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_expired_grant_is_no_grant() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let cookie = sealed_cookie(&ctx, BOOTSTRAP_COOKIE, 1);
    assert_eq!(users_page_status(&ctx, Some(&cookie)).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_startup_token_buys_a_grant_that_opens_the_admin_pages() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let cookie = exchange_token(&ctx).await;
    assert_eq!(users_page_status(&ctx, Some(&cookie)).await, StatusCode::OK);
}

/// A grant opens pages that can carry secrets, such as a webhook's URL, with no
/// session cookie to mark them.
#[tokio::test]
async fn a_page_opened_with_a_grant_is_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let cookie = exchange_token(&ctx).await;
    let page = get(&ctx, "/_users", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.headers[header::CACHE_CONTROL], "private, no-store");
}

#[tokio::test]
async fn a_wrong_token_buys_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    for path in ["/_bootstrap", "/_bootstrap?token=", "/_bootstrap?token=00"] {
        let response = get(&ctx, path, None).await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "GET {path}");
        assert!(response.headers.get(header::SET_COOKIE).is_none(), "GET {path}");
    }
}

/// Once a password user exists the window is shut: the token no longer
/// trades for a grant, and a grant obtained earlier stops opening anything.
#[tokio::test]
async fn a_configured_login_closes_the_bootstrap_window() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let token = stored_token(&ctx).await;
    let cookie = exchange_token(&ctx).await;
    gitquarry_test_support::user(&ctx, "alice", true).await;

    let (log, file) = startup(&ctx).await;
    assert_eq!(log, "", "still advertises the link");
    assert!(file.is_none());

    let response = get(&ctx, &format!("/_bootstrap?token={token}"), None).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert!(response.headers.get(header::SET_COOKIE).is_none());

    let response = get(&ctx, "/_users", Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(response.location().starts_with("/_login"), "{}", response.location());
}

/// A password-login counter that drifted to zero doesn't make a configured
/// instance a fresh one again: no bootstrap link, and admins still get in.
#[tokio::test]
async fn a_counter_drifted_to_zero_keeps_the_window_closed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "alice", true).await;
    gitquarry_core::auth::access::bump_password_login_count(ctx.backend().as_ref(), &ctx.cipher, -1).await;

    assert_eq!(startup(&ctx).await.0, "", "advertises the link");
    let response = get(&ctx, "/_users", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(response.location().starts_with("/_login"), "{}", response.location());

    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let alice = Session::login(&app, "alice").await;
    assert_eq!(alice.get(&app, "/_users").await.status, StatusCode::OK);
}

/// The last password user was deleted but the counter never heard of it: the
/// next start finds nobody has a password and offers the way in again.
#[tokio::test]
async fn a_counter_left_high_doesnt_hide_the_bootstrap_link() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "alice", true).await;
    gitquarry_core::auth::domain::user::delete(&ctx, "alice").await.unwrap();
    gitquarry_core::auth::access::bump_password_login_count(ctx.backend().as_ref(), &ctx.cipher, 1).await;

    let cookie = exchange_token(&ctx).await;
    assert_eq!(users_page_status(&ctx, Some(&cookie)).await, StatusCode::OK);
}

/// The unreadable record may be the one with the password, so a positive
/// counter stands.
#[tokio::test]
async fn an_unreadable_user_record_keeps_a_high_counter() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "alice", true).await;
    let key = ".conf/users/alice.json";
    let (_, etag) = ctx.backend.get(key).await.unwrap();
    let _ = ctx
        .backend
        .put_cas(key, b"garbage".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let (log, file) = startup(&ctx).await;

    assert!(!log.contains("bootstrap-link"), "{log}");
    assert!(file.is_none());
    let count = gitquarry_core::auth::access::password_login_count(ctx.backend().as_ref(), &ctx.cipher).await;
    assert_eq!(count.unwrap(), Some(1));
}

/// With the counter at zero and a user record unreadable, nobody can tell
/// whether login is configured, so a grant opens nothing.
#[tokio::test]
async fn an_unreadable_user_record_closes_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::account(&ctx, "alice", None).await;
    let cookie = exchange_token(&ctx).await;
    assert_eq!(users_page_status(&ctx, Some(&cookie)).await, StatusCode::OK);

    let key = ".conf/users/alice.json";
    let (_, etag) = ctx.backend.get(key).await.unwrap();
    let _ = ctx
        .backend
        .put_cas(key, b"garbage".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let response = get(&ctx, "/_users", Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(response.location().starts_with("/_login"), "{}", response.location());
}

#[tokio::test]
async fn the_token_is_long_random_hex() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let token = stored_token(&ctx).await;
    assert_eq!(token.len(), 48, "{token}");
    assert!(token.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')), "{token}");
}

/// The grant is the only credential a fresh instance has, so the admin
/// forms it opens must carry a CSRF token anchored to it — otherwise the
/// first admin account can't be created from the web at all.
#[tokio::test]
async fn the_grant_can_create_the_first_admin() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let cookie = exchange_token(&ctx).await;
    let page = get(&ctx, "/_users", Some(&cookie)).await;
    assert!(!page.body.contains("confirm it is you"), "{}", page.body);
    let csrf = page.csrf();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let fields = [
        ("csrf", csrf.as_str()),
        ("user_action", "add_user"),
        ("username", "root"),
        ("password", gitquarry_test_support::PASSWORD),
        ("is_admin", "1"),
    ];
    let response = post_form(&app, "/_users", Some(&cookie), &fields).await;
    assert!(
        response.status.is_redirection() || response.status.is_success(),
        "{}",
        response.body
    );
    Session::login(&app, "root").await;
}

#[tokio::test]
async fn the_log_names_the_file_and_never_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (log, file) = startup(&ctx).await;
    let path = file.as_ref().unwrap().path();
    let token = token_in(&std::fs::read_to_string(path).unwrap());
    assert!(log.contains(&*path.to_string_lossy()), "{log}");
    assert!(!log.contains(&token) && !log.contains("token="), "{log}");
}

#[tokio::test]
async fn asked_to_print_it_logs_the_link_and_writes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (log, file) = startup_with(&ctx, LinkOutput::Log).await;
    assert_eq!(token_in(&log).len(), 48, "{log}");
    assert!(file.is_none());
    assert!(!link_path(&ctx).exists());
}

#[tokio::test]
async fn a_link_that_cant_be_stored_is_not_logged_either() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    std::fs::create_dir_all(&ctx.mirrors_root).unwrap();
    std::fs::write(link_path(&ctx), "someone's notes").unwrap();
    let (log, file) = startup(&ctx).await;
    assert!(file.is_none());
    assert!(log.contains("GITQUARRY_PRINT_SETUP_TOKEN"), "{log}");
    assert!(!log.contains("token="), "{log}");
    assert_eq!(std::fs::read_to_string(link_path(&ctx)).unwrap(), "someone's notes");
}

#[tokio::test]
async fn a_configured_instance_deletes_the_link_of_a_killed_start() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    gitquarry_test_support::user(&ctx, "alice", true).await;
    std::fs::create_dir_all(&ctx.mirrors_root).unwrap();
    std::fs::write(link_path(&ctx), "http://127.0.0.1:8080/_bootstrap?token=00ff\n").unwrap();
    startup(&ctx).await;
    assert!(!link_path(&ctx).exists());
}

#[tokio::test]
async fn the_file_goes_once_somebody_has_a_password() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let (_, file) = startup(&ctx).await;
    let held = tokio::spawn(hold_link(Arc::clone(&ctx), file.unwrap()));

    // A user without a password leaves the window open.
    gitquarry_test_support::account(&ctx, "bob", None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!held.is_finished() && link_path(&ctx).exists());

    gitquarry_test_support::user(&ctx, "alice", true).await;
    tokio::time::timeout(Duration::from_secs(60), held)
        .await
        .unwrap()
        .unwrap();
    assert!(!link_path(&ctx).exists());
}

#[tokio::test]
async fn the_file_goes_when_the_server_drains() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let (_, file) = startup(&ctx).await;
    let held = tokio::spawn(hold_link(Arc::clone(&ctx), file.unwrap()));
    ctx.shutdown.begin_drain();
    tokio::time::timeout(Duration::from_secs(60), held)
        .await
        .unwrap()
        .unwrap();
    assert!(!link_path(&ctx).exists());
}
