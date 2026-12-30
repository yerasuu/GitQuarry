//! What an account signs in with, or is known by, changes only once its owner
//! confirms who they are: a session alone could otherwise plant a credential
//! and confirm everything else with it.

use super::auth_web_pat_identity::{Env, email, sign_in_link};
use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain;
use gitquarry_test_support::authenticator::live_code;
use gitquarry_test_support::{PASSWORD, Session, ctx};
use gitquarry_wire::time::unix_secs;
use serde_json::{Value, json};
use std::sync::Arc;

const SECURITY: &str = "/_account/security";
const KEYS: &str = "/_account/keys";
const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK787z0ABFAXS4w2j6x8H+c/+hhOEFYZwauXxV9nstMy alice@laptop";
const SET_PASSWORD: [(&str, &str); 3] = [
    ("security_action", "set_password"),
    ("password", "a brand new passphrase"),
    ("password_confirm", "a brand new passphrase"),
];
const START_TOTP: [(&str, &str); 1] = [("security_action", "enable_totp")];
const ADD_KEY: [(&str, &str); 2] = [("keys_action", "add_pubkey"), ("pubkey", PUBKEY)];

/// The account as it is stored.
async fn stored(env: &Env, name: &str) -> Value {
    serde_json::to_value(env.user(name).await).unwrap()
}

async fn passkeys(env: &Env, name: &str) -> Vec<String> {
    let owner = env.user(name).await.uid;
    let passkeys = domain::passkey::list(&env.ctx, &owner).await.unwrap();
    passkeys.into_iter().map(|passkey| passkey.key).collect()
}

async fn submit(env: &Env, session: &Session, path: &str, fields: &[(&str, &str)], reauth: &str) -> String {
    let fields = [fields, &[("reauth", reauth)]].concat();
    session.post(&env.app, path, &fields).await.body
}

/// The ticket of the confirm form in `html`.
fn enrolment(html: &str) -> String {
    let (_, rest) = html
        .split_once(r#"name="enrolment" value=""#)
        .unwrap_or_else(|| panic!("no enrolment in {html}"));
    rest.split('"').next().unwrap().to_string()
}

#[tokio::test]
async fn no_kind_of_account_changes_a_credential_unconfirmed() {
    let env = Env::new().await;
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        let (before, keys) = (stored(&env, name).await, passkeys(&env, name).await);
        // A guess at a password or a code makes the next one wait.
        let attempts = match name {
            "pass" | "code" => &[""][..],
            _ => &["", "whatever"],
        };
        for attempt in attempts {
            for (path, fields) in [
                (SECURITY, &SET_PASSWORD[..]),
                (SECURITY, &START_TOTP),
                (SECURITY, &[("security_action", "disable_totp")]),
                (SECURITY, &[("security_action", "regenerate_recovery_codes")]),
                (KEYS, &ADD_KEY),
            ] {
                let html = submit(&env, &session, path, fields, attempt).await;
                assert!(html.contains("flash-err"), "{name} {fields:?}: {html}");
                assert_eq!(stored(&env, name).await, before, "{name} {fields:?}");
            }

            let begin = json!({ "csrf": session.csrf, "reauth": attempt });
            let page = env.post_json(&session, "/_account/passkeys/begin", "", &begin).await;
            assert_eq!(page.status, StatusCode::BAD_REQUEST, "{name}: {}", page.body);
            for key in &keys {
                submit(&env, &session, "/_account/passkeys/remove", &[("key", key)], attempt).await;
            }
            assert_eq!(passkeys(&env, name).await, keys, "{name}");
        }
    }
}

#[tokio::test]
async fn two_factor_is_finished_only_where_its_owner_started_it() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let confirm = async |session: &Session, secret: &str, ticket: &str| {
        let fields = [
            ("security_action", "confirm_totp"),
            ("totp_code", &live_code(secret)),
            ("enrolment", ticket),
        ];
        session.post(&env.app, SECURITY, &fields).await;
        env.user("pass").await.totp_enabled
    };

    // Started by who knows whom, before starting it asked for anything.
    let planted = env.set_totp("pass", false).await;
    for ticket in ["", "forged"] {
        assert!(!confirm(&session, &planted, ticket).await, "{ticket:?}");
    }

    let first = enrolment(&submit(&env, &session, SECURITY, &START_TOTP, PASSWORD).await);
    let replaced = env.user("pass").await.totp_secret.unwrap();
    assert_ne!(replaced, planted);
    let second = enrolment(&submit(&env, &session, SECURITY, &START_TOTP, PASSWORD).await);
    let secret = env.user("pass").await.totp_secret.unwrap();
    assert!(!confirm(&session, &secret, &first).await, "of a secret since replaced");
    let elsewhere = env.session("pass", None).await;
    assert!(!confirm(&elsewhere, &secret, &second).await, "of another session");

    assert!(confirm(&session, &secret, &second).await);
}

#[tokio::test]
async fn an_oidc_account_gets_its_first_password_by_signing_in_again() {
    let env = Env::new().await;
    let session = env.session("oidc", None).await;
    let start = sign_in_link(&session.get(&env.app, SECURITY).await.body);
    let back = env.round_trip(Some(&session), &start, &email("oidc"), None).await;
    assert_eq!(back.location(), SECURITY, "{}", back.body);

    let confirmed = env.open(back.cookie("web-session")).await;
    let html = submit(&env, &confirmed, SECURITY, &SET_PASSWORD, "").await;
    assert!(html.contains("flash-ok"), "{html}");
    let password = env.user("oidc").await.password_hash;
    assert!(password.is_some());

    // From then on it takes the password, however recent the sign-in.
    let session = json!({
        "subject": { "Email": email("oidc") },
        "exp": unix_secs() + 3600,
        "uid": env.user("oidc").await.uid,
        "epoch": env.user("oidc").await.session_epoch,
        "auth": { "how": "oidc", "at": unix_secs() },
    });
    let session = env.open(env.seal("web-session", &session)).await;
    submit(&env, &session, SECURITY, &SET_PASSWORD, "").await;
    assert_eq!(env.user("oidc").await.password_hash, password);
}

/// Another process of the instance, as during a blue/green update: only the
/// bucket is shared.
fn another_process(env: &Env, dir: &std::path::Path) -> axum::Router {
    gitquarry_webui::webui::router(Arc::new(AppContext {
        backend: Arc::clone(&env.ctx.backend),
        cipher: Arc::clone(&env.ctx.cipher),
        ..ctx(dir)
    }))
}

#[tokio::test]
async fn a_code_confirms_one_change_whichever_process_it_is_sent_to() {
    let env = Env::new().await;
    let secret = env.set_totp("code", true).await;
    let session = env.session("code", None).await;
    let code = live_code(&secret);
    let html = submit(&env, &session, KEYS, &ADD_KEY, &code).await;
    assert!(html.contains("flash-ok"), "{html}");

    let dir = tempfile::tempdir().unwrap();
    let elsewhere = another_process(&env, dir.path());
    for app in [&env.app, &elsewhere] {
        let fields = [("security_action", "disable_totp"), ("totp_code", &code)];
        let html = session.post(app, SECURITY, &fields).await.body;
        assert!(html.contains("already been used"), "{html}");
        assert!(env.user("code").await.totp_enabled);
    }
}

#[tokio::test]
async fn a_code_sent_to_two_processes_at_once_confirms_one_of_them() {
    let env = Env::new().await;
    let secret = env.set_totp("code", true).await;
    let session = env.session("code", None).await;
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = another_process(&env, dir.path());
    let code = live_code(&secret);
    let fields = [
        ("pat_action", "create"),
        ("label", "ci"),
        ("kind", "api"),
        ("permission:packages", "packages:read"),
        ("packages_in", "own"),
        ("reauth", &code),
    ];

    tokio::join!(
        session.post(&env.app, "/_account/pat", &fields),
        session.post(&elsewhere, "/_account/pat", &fields),
    );

    assert_eq!(env.tokens("code").await.len(), 1);
}

#[tokio::test]
async fn a_passkey_confirms_one_change() {
    let env = Env::new().await;
    let session = env.session("key", None).await;
    let page = session.get(&env.app, KEYS).await;
    assert!(page.body.contains(r#"data-passkey="confirm""#), "{}", page.body);

    let proof = env.proof(&session, "key").await;
    let html = submit(&env, &session, KEYS, &ADD_KEY, &proof).await;
    assert!(html.contains("flash-ok"), "{html}");
    assert_eq!(env.user("key").await.pubkeys, [PUBKEY]);

    submit(&env, &session, SECURITY, &START_TOTP, &proof).await;
    assert_eq!(env.user("key").await.totp_secret, None);

    // Another passkey takes a confirmation of its own.
    let begin = json!({ "csrf": session.csrf, "reauth": env.proof(&session, "key").await });
    let page = env.post_json(&session, "/_account/passkeys/begin", "", &begin).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}
