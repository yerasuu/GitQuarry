//! `/_account/keys`: the logged-in account's SSH and GPG keys, split out of
//! `security` along with the section itself.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_test_support::{HYBRID_PUBKEY, PASSWORD, Session, ctx, post_form, send, user};
use std::sync::Arc;

/// The page at `uri` for `session`, which must render.
async fn page(app: &axum::Router, session: &Session, uri: &str) -> String {
    let page = session.get(app, uri).await;
    assert_eq!(page.status, StatusCode::OK, "GET {uri}");
    page.body
}

const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK787z0ABFAXS4w2j6x8H+c/+hhOEFYZwauXxV9nstMy alice@laptop";

async fn app_with_alice(root: &std::path::Path) -> (Arc<AppContext>, axum::Router, Session) {
    let ctx = ctx(root);
    user(&ctx, "alice", false).await;
    let ctx = Arc::new(ctx);
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "alice").await;
    (ctx, app, session)
}

async fn stored_pubkeys(ctx: &AppContext) -> Vec<String> {
    let (user, _etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    user.unwrap().pubkeys
}

/// Regression: `add_pubkey`/`add_gpg_key` each target their own table's
/// `id`, same as the `remove_*` forms — a page-level fragment swapped into
/// a table-only target would corrupt the DOM. Losing either attribute
/// quietly brings back the browser's "confirm resubmission" dialog on F5.
#[tokio::test]
async fn add_forms_target_their_own_table() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, session) = app_with_alice(dir.path()).await;

    let html = page(&app, &session, "/_account/keys").await;
    assert!(
        html.contains(r##"data-async data-async-target="#ssh-keys-table""##),
        "{html}"
    );
    assert!(
        html.contains(r##"data-async data-async-target="#gpg-keys-table""##),
        "{html}"
    );
}

#[tokio::test]
async fn gpg_keys_section_shows_hint_when_empty() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, session) = app_with_alice(dir.path()).await;

    let html = page(&app, &session, "/_account/keys").await;
    assert!(html.contains("no keys yet"), "{html}");
    assert!(html.contains(r#"value="add_gpg_key""#));
}

#[tokio::test]
async fn gpg_keys_section_lists_each_stored_key_by_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, session) = app_with_alice(dir.path()).await;
    let (user, etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let mut user = user.unwrap();
    user.gpg_keys = vec![gitquarry_core::auth::entities::GpgKeyEntry {
        armored: "totally-fake-armored-key-body-xyz".to_string(),
        fingerprint: "ABCD1234ABCD1234ABCD1234ABCD1234ABCD1234".to_string(),
    }];
    let _ = gitquarry_core::auth::access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();

    let html = page(&app, &session, "/_account/keys").await;
    assert!(html.contains("ABCD1234ABCD1234ABCD1234ABCD1234ABCD1234"), "{html}");
    assert!(html.contains(r#"value="remove_gpg_key""#));
    // The raw armored block itself never gets re-rendered — only the
    // already-computed fingerprint, same as the SSH table never echoes the
    // raw pubkey line back either.
    assert!(!html.contains("totally-fake-armored-key-body-xyz"), "{html}");
}

/// A stolen session cookie alone must not be able to plant an SSH key that
/// then pushes on its own: `add_pubkey` re-proves the account password.
#[tokio::test]
async fn adding_an_ssh_key_needs_the_account_password() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, session) = app_with_alice(dir.path()).await;
    let html = page(&app, &session, "/_account/keys").await;
    assert!(html.contains(r#"name="reauth""#), "{html}");

    for (reauth, refusal) in [
        ("", "type your current password"),
        ("not my password", "wrong password or code"),
    ] {
        let fields = [("keys_action", "add_pubkey"), ("pubkey", PUBKEY), ("reauth", reauth)];
        let response = session.post(&app, "/_account/keys", &fields).await;
        assert_eq!(response.status, StatusCode::OK);
        assert!(response.body.contains("flash-err"), "{}", response.body);
        assert!(response.body.contains(refusal), "{}", response.body);
    }
    assert!(stored_pubkeys(&ctx).await.is_empty());

    let fields = [
        ("csrf", session.csrf.as_str()),
        ("keys_action", "add_pubkey"),
        ("pubkey", PUBKEY),
        ("reauth", PASSWORD),
    ];
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&fields)
        .finish();
    // `style/app.js` marks a `data-async` submit this way, which gets back
    // just the fragment its target names.
    let request = Request::post("/_account/keys")
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(body))
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::OK);
    let fragment = response.body;
    assert!(fragment.starts_with(r#"<div id="ssh-keys-table">"#), "{fragment}");
    let fingerprint = gitquarry_core::auth::access::key_fingerprint(PUBKEY).unwrap();
    assert!(fragment.contains(&fingerprint), "{fragment}");
    assert_eq!(stored_pubkeys(&ctx).await.len(), 1);
}

#[tokio::test]
async fn a_keys_post_without_the_session_csrf_token_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, session) = app_with_alice(dir.path()).await;

    let fields = [
        ("csrf", "forged"),
        ("keys_action", "add_pubkey"),
        ("pubkey", PUBKEY),
        ("reauth", PASSWORD),
    ];
    let response = post_form(&app, "/_account/keys", Some(&session.cookie), &fields).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(stored_pubkeys(&ctx).await.is_empty());

    let response = post_form(&app, "/_account/keys", None, &fields).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_login?return_to=/_account/keys");
}

#[tokio::test]
async fn a_key_in_use_is_refused_without_saying_it_is_another_users() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, session) = app_with_alice(dir.path()).await;
    gitquarry_test_support::account(&ctx, "bob", None).await;
    let _ = gitquarry_core::auth::domain::user::add_pubkey(&ctx, "bob", PUBKEY, gitquarry_i18n::Locale::En)
        .await
        .unwrap();

    let fields = [("keys_action", "add_pubkey"), ("pubkey", PUBKEY), ("reauth", PASSWORD)];
    let html = session.post(&app, "/_account/keys", &fields).await.body;
    assert!(html.contains("flash-err"), "{html}");
    assert!(html.contains("check that it is yours"), "{html}");
    assert!(!html.contains("another user"), "{html}");
    assert!(stored_pubkeys(&ctx).await.is_empty());
}

#[tokio::test]
async fn a_private_key_pasted_by_mistake_is_not_echoed() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, session) = app_with_alice(dir.path()).await;
    let pasted = "-----BEGIN OPENSSH PRIVATE KEY-----\ns3cr3t\n-----END OPENSSH PRIVATE KEY-----";
    let fields = [("keys_action", "add_pubkey"), ("pubkey", pasted), ("reauth", PASSWORD)];
    let html = session.post(&app, "/_account/keys", &fields).await.body;
    assert!(html.contains("flash-err"), "{html}");
    assert!(!html.contains("s3cr3t"), "{html}");
}

/// The armored private half of a throwaway key, or `None` without `gpg`.
fn private_gpg_key() -> Option<String> {
    let homedir = gitquarry_test_support::GpgHome::new();
    let gpg = |args: &[&str]| {
        std::process::Command::new("gpg")
            .args(["--batch", "--no-tty", "--pinentry-mode", "loopback", "--passphrase", ""])
            .arg("--homedir")
            .arg(homedir.path())
            .args(args)
            .output()
    };
    let made = gpg(&["--quick-gen-key", "alice@example.com", "ed25519", "sign", "never"]).ok()?;
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let exported = gpg(&["--armor", "--export-secret-keys"]).unwrap();
    assert!(exported.status.success());
    Some(String::from_utf8(exported.stdout).unwrap())
}

#[tokio::test]
async fn a_private_gpg_key_pasted_by_mistake_is_neither_stored_nor_echoed() {
    let Some(private) = private_gpg_key() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, session) = app_with_alice(dir.path()).await;
    let fields = [
        ("keys_action", "add_gpg_key"),
        ("gpg_key", private.as_str()),
        ("reauth", PASSWORD),
    ];
    let html = session.post(&app, "/_account/keys", &fields).await.body;
    assert!(html.contains("flash-err"), "{html}");
    assert!(html.contains("not an armored OpenPGP public key"), "{html}");
    assert!(!html.contains(private.lines().nth(2).unwrap()), "{html}");
    let (user, _etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert!(user.unwrap().gpg_keys.is_empty());
}

#[tokio::test]
async fn changing_the_own_keys_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, session) = app_with_alice(dir.path()).await;
    // Stored straight away, since making a real one needs `gpg`.
    let gpg_fingerprint = "ABCD1234ABCD1234ABCD1234ABCD1234ABCD1234";
    let (user, etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let mut user = user.unwrap();
    user.gpg_keys = vec![gitquarry_core::auth::entities::GpgKeyEntry {
        armored: "a key".to_string(),
        fingerprint: gpg_fingerprint.to_string(),
    }];
    let _ = gitquarry_core::auth::access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
    let fingerprint = gitquarry_core::auth::access::key_fingerprint(PUBKEY).unwrap();

    for fields in [
        // Refused, so not an entry.
        &[("keys_action", "add_pubkey"), ("pubkey", PUBKEY), ("reauth", "guess")][..],
        &[("keys_action", "add_pubkey"), ("pubkey", PUBKEY), ("reauth", PASSWORD)],
        &[("keys_action", "remove_gpg_key"), ("gpg_fingerprint", gpg_fingerprint)],
        // Last, because it ends the session.
        &[("keys_action", "remove_pubkey"), ("fingerprint", &fingerprint)],
    ] {
        session.post(&app, "/_account/keys", fields).await;
    }

    let mut entries = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    entries.reverse();
    assert!(
        entries
            .iter()
            .all(|entry| entry.actor == "alice" && entry.target == "alice")
    );
    let found: Vec<_> = entries
        .iter()
        .map(|entry| (entry.action.as_str(), entry.detail.as_deref()))
        .collect();
    assert_eq!(
        found,
        [
            ("user.add_pubkey", Some(fingerprint.as_str())),
            ("user.remove_gpg_key", Some(gpg_fingerprint)),
            ("user.remove_pubkey", Some(fingerprint.as_str())),
        ]
    );
}

/// The armored public half of a throwaway key, or `None` without `gpg`.
fn public_gpg_key() -> Option<String> {
    let home = tempfile::tempdir().unwrap();
    let gpg = |args: &[&str]| {
        std::process::Command::new("gpg")
            .env("GNUPGHOME", home.path())
            .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", ""])
            .args(args)
            .output()
    };
    let made = gpg(&["--quick-gen-key", "alice@example.com", "ed25519", "sign", "never"]).ok()?;
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let exported = gpg(&["--armor", "--export"]).unwrap();
    String::from_utf8(exported.stdout).ok()
}

/// Browsers submit a textarea's line breaks as CRLF, which was stored as
/// sent (#1077).
#[tokio::test]
async fn a_pasted_gpg_key_is_stored_with_lf_line_breaks() {
    let Some(public) = public_gpg_key() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, session) = app_with_alice(dir.path()).await;
    let typed = public.replace('\n', "\r\n");
    let fields = [
        ("keys_action", "add_gpg_key"),
        ("gpg_key", typed.as_str()),
        ("reauth", PASSWORD),
    ];
    let stored = async || {
        let (user, _etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap();
        user.unwrap().gpg_keys
    };

    // Commits signed with one a stolen session planted would show as alice's.
    session.post(&app, "/_account/keys", &fields[..2]).await;
    assert!(stored().await.is_empty());

    session.post(&app, "/_account/keys", &fields).await;
    assert_eq!(stored().await[0].armored, public.trim());
}

#[tokio::test]
async fn a_post_quantum_hybrid_ssh_key_is_added_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, session) = app_with_alice(dir.path()).await;

    let fields = [
        ("keys_action", "add_pubkey"),
        ("pubkey", HYBRID_PUBKEY),
        ("reauth", PASSWORD),
    ];
    let response = session.post(&app, "/_account/keys", &fields).await;
    assert_eq!(response.status, StatusCode::OK);
    let fingerprint = gitquarry_core::auth::access::key_fingerprint(HYBRID_PUBKEY).unwrap();
    assert!(response.body.contains(&fingerprint), "{}", response.body);
    assert_eq!(stored_pubkeys(&ctx).await, [HYBRID_PUBKEY.trim()]);
}
