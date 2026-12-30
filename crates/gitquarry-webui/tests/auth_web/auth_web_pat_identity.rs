//! Who a token is made or widened for confirms it first, whatever the account
//! signs in with: password, 2FA, passkey or OIDC.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use gitquarry_auth_crypto::webauthn::{self, NewCredential, RelyingParty};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, PersonalAccessToken, User};
use gitquarry_core::auth::{access, domain};
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::storage::{audit, settings};
use gitquarry_test_support::authenticator::{Authenticator, Key, UP, UV, live_code};
use gitquarry_test_support::fake_idp::FakeIdp;
use gitquarry_test_support::{PASSWORD, Page, Session, account, ctx, send, user};
use gitquarry_wire::time::unix_secs;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const PAT: &str = "/_account/pat";
const PUBLIC_URL: &str = "https://git.example.com";
/// The label and lifetime are there to be found again.
const CREATE: [(&str, &str); 6] = [
    ("pat_action", "create"),
    ("label", "packages for ci"),
    ("kind", "api"),
    ("permission:packages", "packages:read"),
    ("packages_in", "own"),
    ("expires_days", "17"),
];

pub(super) struct Env {
    _dir: tempfile::TempDir,
    pub(super) ctx: Arc<AppContext>,
    pub(super) app: axum::Router,
    idp: FakeIdp,
}

impl Env {
    /// Passkeys and OIDC on, and an account per way to sign in, named after
    /// it: `pass`, `code`, `key` and `oidc`, plus `nothing`.
    pub(super) async fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let idp = FakeIdp::start().await;
        let ctx = Arc::new(AppContext {
            oidc: Some(idp.client().await),
            ..ctx(dir.path())
        });
        user(&ctx, "pass", false).await;
        for name in ["code", "key", "nothing"] {
            account(&ctx, name, None).await;
        }
        for name in ["oidc", "other"] {
            account(&ctx, name, Some(&email(name))).await;
        }
        let env = Env {
            app: gitquarry_webui::webui::router(Arc::clone(&ctx)),
            _dir: dir,
            ctx,
            idp,
        };
        env.set_totp("code", true).await;
        env.add_passkey("key").await;
        let (mut stored, etag) = settings::get_settings(env.ctx.backend().as_ref(), &env.ctx.cipher)
            .await
            .unwrap();
        stored.public_url = Some(PUBLIC_URL.to_string());
        let _ = settings::put_settings(env.ctx.backend().as_ref(), &stored, etag.as_deref(), &env.ctx.cipher)
            .await
            .unwrap();
        env
    }

    pub(super) async fn user(&self, name: &str) -> User {
        access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, name)
            .await
            .unwrap()
            .0
            .unwrap()
    }

    pub(super) async fn set_totp(&self, name: &str, enabled: bool) -> String {
        let (user, etag) = access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, name)
            .await
            .unwrap();
        let mut user = user.unwrap();
        let secret = gitquarry_auth_crypto::totp::generate_secret();
        user.totp_secret = Some(secret.clone());
        user.totp_enabled = enabled;
        let _ = access::put_user(self.ctx.backend().as_ref(), &self.ctx.cipher, &user, etag.as_deref())
            .await
            .unwrap();
        secret
    }

    async fn add_passkey(&self, name: &str) {
        let key = passkey_of(name);
        let credential = NewCredential {
            public_key: key.key.cose(),
            credential_id: key.credential_id,
            algorithm: webauthn::ES256,
            sign_count: 0,
            user_verified: true,
            backup_eligible: false,
        };
        domain::passkey::register(&self.ctx, &self.user(name).await, credential, "laptop")
            .await
            .unwrap();
    }

    pub(super) fn seal(&self, name: &str, value: &Value) -> String {
        let sealed = self
            .ctx
            .cipher
            .seal(name, value.to_string().as_bytes(), CompressionStrategy::None)
            .unwrap();
        format!("{name}={}", B64.encode(sealed))
    }

    /// A live session of `name`, with `auth` in it if there is any: none is
    /// what a release before the field sealed.
    pub(super) async fn session(&self, name: &str, auth: Option<Value>) -> Session {
        let mut session = json!({
            "subject": { "Username": name },
            "exp": unix_secs() + 3600,
            "uid": self.user(name).await.uid,
        });
        if let Some(auth) = auth {
            session["auth"] = auth;
        }
        self.open(self.seal("web-session", &session)).await
    }

    pub(super) async fn open(&self, cookie: String) -> Session {
        let page = Session::get_as(&self.app, PAT, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        Session {
            csrf: page.csrf(),
            cookie,
        }
    }

    pub(super) async fn tokens(&self, name: &str) -> Vec<PersonalAccessToken> {
        let owner = self.user(name).await.uid;
        access::list_tokens_for_owner(self.ctx.backend().as_ref(), &self.ctx.cipher, &owner)
            .await
            .unwrap()
    }

    async fn create(&self, session: &Session, reauth: &str) -> Page {
        let mut fields = CREATE.to_vec();
        fields.push(("reauth", reauth));
        session.post(&self.app, PAT, &fields).await
    }

    /// Signs in through the provider from `start`, as `email`.
    pub(super) async fn round_trip(
        &self,
        session: Option<&Session>,
        start: &str,
        email: &str,
        auth_time: Option<u64>,
    ) -> Page {
        let cookie = session.map(|session| session.cookie.as_str());
        let leaving = Session::get_as(&self.app, start, cookie).await;
        assert_eq!(leaving.status, StatusCode::SEE_OTHER, "{}", leaving.body);
        let back = self.idp.sign_in(leaving.location(), email, auth_time);
        let cookies = [cookie, Some(leaving.cookie("oidc-flow").as_str())]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ");
        Session::get_as(&self.app, &back, Some(&cookies)).await
    }

    pub(super) async fn post_json(&self, session: &Session, path: &str, cookies: &str, body: &Value) -> Page {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, format!("{}; {cookies}", session.cookie))
            .body(Body::from(body.to_string()))
            .unwrap();
        send(&self.app, request).await
    }

    /// `session` answering with `name`'s passkey, as `passkey.js` does.
    async fn answer(&self, session: &Session, name: &str, flags: u8) -> Page {
        let csrf = json!({ "csrf": session.csrf });
        let begin = self
            .post_json(session, "/_account/passkeys/confirm/begin", "", &csrf)
            .await;
        assert_eq!(begin.status, StatusCode::OK, "{}", begin.body);
        let options: Value = serde_json::from_str(&begin.body).unwrap();
        assert_eq!(options["userVerification"], "required");
        let key = passkey_of(name);
        let parts = key.assert(options["challenge"].as_str().unwrap(), flags, 0);
        let body = json!({
            "csrf": session.csrf,
            "id": webauthn::encode_id(&key.credential_id),
            "clientDataJSON": webauthn::encode_id(&parts.client_data_json),
            "authenticatorData": webauthn::encode_id(&parts.authenticator_data),
            "signature": webauthn::encode_id(&parts.signature),
        });
        self.post_json(
            session,
            "/_account/passkeys/confirm/finish",
            &begin.cookie("passkey-challenge"),
            &body,
        )
        .await
    }

    pub(super) async fn proof(&self, session: &Session, name: &str) -> String {
        let page = self.answer(session, name, UP | UV).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let answer: Value = serde_json::from_str(&page.body).unwrap();
        answer["proof"].as_str().unwrap().to_string()
    }
}

pub(super) fn email(name: &str) -> String {
    format!("{name}@example.com")
}

fn passkey_of(name: &str) -> Authenticator {
    let rp = RelyingParty::from_public_url(PUBLIC_URL).unwrap();
    Authenticator::new(Key::p256(name.as_bytes()[0]), name.as_bytes(), &rp)
}

/// The link of the refused form, as the browser follows it.
pub(super) fn sign_in_link(html: &str) -> String {
    let start = html
        .find("/_login_oidc?confirm=1")
        .unwrap_or_else(|| panic!("no way to the provider in {html}"));
    html[start..].split('"').next().unwrap().replace("&amp;", "&")
}

fn sets_cookie(page: &Page, name: &str) -> bool {
    page.headers
        .get_all(header::SET_COOKIE)
        .iter()
        .any(|line| line.to_str().unwrap().starts_with(&format!("{name}=")))
}

#[tokio::test]
async fn no_kind_of_account_makes_or_widens_a_token_unconfirmed() {
    let env = Env::new().await;
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        for attempt in ["", "whatever"] {
            let page = env.create(&session, attempt).await;
            assert!(page.body.contains("flash-err"), "{name}: {}", page.body);
            assert!(
                page.body.contains(r#"value="packages for ci""#),
                "{name}: {}",
                page.body
            );
            assert!(!page.body.contains("gqpat_"), "{name}: {}", page.body);
            assert!(env.tokens(name).await.is_empty(), "{name}");
        }

        let grant = ApiGrant {
            scopes: BTreeSet::from([ApiScope::PackagesRead]),
            ..ApiGrant::default()
        };
        let owner = env.user(name).await.uid;
        let (token, _) = pat::create_api(&env.ctx, &owner, "agent", BTreeMap::new(), grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap();
        let wider = [
            ("pat_action", "edit"),
            ("uid", token.uid.as_str()),
            ("label", "agent"),
            ("packages_in", "own"),
            ("permission:packages", "packages:write"),
        ];
        let page = session.post(&env.app, PAT, &wider).await;
        assert!(page.body.contains("flash-err"), "{name}: {}", page.body);
        assert_eq!(env.tokens(name).await[0].api, token.api, "{name}");

        // Nothing to confirm in giving it less.
        let held = ("permission:packages", "packages:read");
        let shorter = [&wider[..4], &[held, ("expires_days", "2")]].concat();
        let page = session.post(&env.app, PAT, &shorter).await;
        assert!(page.body.contains("flash-ok"), "{name}: {}", page.body);
    }
}

#[tokio::test]
async fn the_password_or_a_code_of_a_finished_enrolment_confirms() {
    let env = Env::new().await;
    let pass = env.session("pass", None).await;

    // Anyone at the session can start an enrolment, and reads its secret.
    let pending = env.set_totp("pass", false).await;
    env.create(&pass, &live_code(&pending)).await;
    assert!(env.tokens("pass").await.is_empty());
    let page = env.create(&pass, PASSWORD).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);
    assert_eq!(env.tokens("pass").await.len(), 1);

    let secret = env.set_totp("code", true).await;
    let code = env.session("code", None).await;
    env.create(&code, &live_code(&secret)).await;
    assert_eq!(env.tokens("code").await.len(), 1);
}

#[tokio::test]
async fn a_passkey_confirms_once_and_only_in_its_own_session() {
    let env = Env::new().await;
    let session = env.session("key", None).await;
    let page = session.get(&env.app, PAT).await;
    assert!(page.body.contains(r#"data-passkey="confirm""#), "{}", page.body);

    // Another session of the same account.
    let elsewhere = env.session("key", None).await;
    let proof = env.proof(&elsewhere, "key").await;
    env.create(&session, &proof).await;
    assert!(env.tokens("key").await.is_empty());

    let proof = env.proof(&session, "key").await;
    let page = env.create(&session, &proof).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);
    assert!(!page.body.contains(&proof), "{}", page.body);
    env.create(&session, &proof).await;
    assert_eq!(env.tokens("key").await.len(), 1);
}

#[tokio::test]
async fn a_passkey_without_user_verification_or_of_another_account_confirms_nothing() {
    let env = Env::new().await;
    env.add_passkey("other").await;
    let session = env.session("key", None).await;

    for (owner, flags) in [("key", UP), ("other", UP | UV)] {
        let page = env.answer(&session, owner, flags).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{owner}: {}", page.body);
        assert!(!page.body.contains(r#""proof""#), "{owner}: {}", page.body);
    }
}

#[tokio::test]
async fn an_oidc_account_signs_in_again_and_finds_its_form_as_it_was() {
    let env = Env::new().await;
    let session = env.session("oidc", None).await;
    let refused = env.create(&session, "typed by mistake").await;
    let draft = refused.cookie("pat-draft");

    let sealed = B64.decode(draft.split_once('=').unwrap().1).unwrap();
    let kept = String::from_utf8(env.ctx.cipher.open("pat-draft", &sealed).unwrap()).unwrap();
    assert!(kept.contains("packages for ci"), "{kept}");
    assert!(!kept.contains("typed by mistake"), "{kept}");
    assert!(!kept.contains(&session.csrf), "{kept}");

    let start = sign_in_link(&refused.body);
    let leaving = session.get(&env.app, &start).await;
    for asked in ["prompt=login", "max_age=0"] {
        assert!(leaving.location().contains(asked), "{}", leaving.location());
    }
    // This provider doesn't say when it asked, so the return counts.
    let back = env.round_trip(Some(&session), &start, &email("oidc"), None).await;
    assert_eq!(back.location(), "/_account/pat?resume=1", "{}", back.body);

    let confirmed = back.cookie("web-session");
    assert_ne!(confirmed, session.cookie);
    let form = Session::get_as(&env.app, back.location(), Some(&format!("{confirmed}; {draft}"))).await;
    assert!(form.body.contains("flash-ok"), "{}", form.body);
    for filled in [
        r#"value="packages for ci""#,
        r#"<option value="packages:read" selected>"#,
        r#"value="17""#,
    ] {
        assert!(form.body.contains(filled), "no {filled} in {}", form.body);
    }
    assert_eq!(form.cookie("pat-draft"), "pat-draft=");
    assert!(env.tokens("oidc").await.is_empty());

    let confirmed = env.open(confirmed).await;
    env.create(&confirmed, "").await;
    assert_eq!(env.tokens("oidc").await.len(), 1);
    // The session it had before is still worth no token.
    env.create(&session, "").await;
    assert_eq!(env.tokens("oidc").await.len(), 1);
}

#[tokio::test]
async fn a_draft_opens_for_nobody_else() {
    let env = Env::new().await;
    let session = env.session("oidc", None).await;
    let draft = env.create(&session, "").await.cookie("pat-draft");

    let other = env.session("other", None).await;
    let cookies = format!("{}; {draft}", other.cookie);
    let page = Session::get_as(&env.app, "/_account/pat?resume=1", Some(&cookies)).await;
    assert!(!page.body.contains("packages for ci"), "{}", page.body);
}

#[tokio::test]
async fn the_audit_says_what_an_edit_was_confirmed_with() {
    let env = Env::new().await;
    let secret = env.set_totp("code", true).await;
    for (name, by) in [
        ("pass", "password"),
        ("code", "2fa"),
        ("key", "passkey"),
        ("oidc", "oidc"),
    ] {
        let grant = ApiGrant {
            scopes: BTreeSet::from([ApiScope::PackagesRead]),
            ..ApiGrant::default()
        };
        let owner = env.user(name).await.uid;
        let made = pat::create_api(&env.ctx, &owner, "agent", BTreeMap::new(), grant, Lifetime::Default).await;
        let (token, _) = made.unwrap().unwrap();
        let session = env
            .session(name, Some(json!({ "how": "oidc", "at": unix_secs() })))
            .await;
        let reauth = match name {
            "pass" => PASSWORD.to_string(),
            "code" => live_code(&secret),
            "key" => env.proof(&session, name).await,
            _ => String::new(),
        };
        let wider = [
            ("pat_action", "edit"),
            ("uid", token.uid.as_str()),
            ("label", "agent"),
            ("permission:packages", "packages:write"),
            ("packages_in", "own"),
            ("reauth", reauth.as_str()),
        ];

        let page = session.post(&env.app, PAT, &wider).await;

        assert!(page.body.contains("flash-ok"), "{name}: {}", page.body);
        let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
        let edit = trail
            .iter()
            .find(|entry| entry.action == "pat.edit" && entry.target == token.uid.as_str())
            .unwrap();
        let detail = edit.detail.as_deref().unwrap();
        assert!(detail.contains(&format!("widened=true by={by} ")), "{name}: {detail}");
    }
}

#[tokio::test]
async fn only_a_recent_sign_in_through_the_provider_is_enough() {
    let env = Env::new().await;
    let now = unix_secs();
    for auth in [
        json!({ "how": "oidc", "at": now - 302 }),
        json!({ "how": "oidc", "at": null }),
        json!({ "how": "passkey", "at": now }),
        // Of a later release: the session goes on.
        json!({ "how": "carrier-pigeon", "at": now }),
    ] {
        let session = env.session("oidc", Some(auth.clone())).await;
        env.create(&session, "").await;
        assert!(env.tokens("oidc").await.is_empty(), "{auth}");
    }

    // A plain login says when the person signed in only if the provider does:
    // it may just have remembered the browser.
    for (auth_time, made) in [(None, 0), (Some(now - 3600), 0), (Some(now), 1)] {
        let back = env.round_trip(None, "/_login_oidc", &email("oidc"), auth_time).await;
        let session = env.open(back.cookie("web-session")).await;
        env.create(&session, "").await;
        assert_eq!(env.tokens("oidc").await.len(), made, "{auth_time:?}");
    }
}

#[tokio::test]
async fn a_round_trip_that_confirms_nobody_leaves_the_session_as_it_was() {
    let env = Env::new().await;
    let session = env.session("oidc", None).await;
    let start = sign_in_link(&env.create(&session, "").await.body);

    let old = Some(unix_secs() - 3600);
    for (who, auth_time) in [("other", None), ("stranger", None), ("oidc", old)] {
        let back = env.round_trip(Some(&session), &start, &email(who), auth_time).await;
        assert_eq!(back.location(), "/_account/pat?resume=1", "{who}: {}", back.body);
        assert!(!sets_cookie(&back, "web-session"), "{who}");
        assert!(sets_cookie(&back, "gq_flash"), "{who}");
    }

    // Somebody else took the browser over while it was at the provider.
    let leaving = session.get(&env.app, &start).await;
    let back = env.idp.sign_in(leaving.location(), &email("oidc"), None);
    let other = env.session("other", None).await;
    let cookies = format!("{}; {}", other.cookie, leaving.cookie("oidc-flow"));
    let back = Session::get_as(&env.app, &back, Some(&cookies)).await;
    assert!(!sets_cookie(&back, "web-session"));
}

#[tokio::test]
async fn giving_up_at_the_provider_goes_back_to_the_form_and_nowhere_else() {
    let env = Env::new().await;
    let session = env.session("oidc", None).await;
    let start = sign_in_link(&env.create(&session, "").await.body);

    for (start, to) in [
        (start.as_str(), "/_account/pat?resume=1"),
        ("/_login_oidc?confirm=1&return_to=%2F%2Fevil.example", "/"),
    ] {
        let leaving = session.get(&env.app, start).await;
        let query = leaving.location().split_once('?').unwrap().1;
        let state = query.split('&').find(|pair| pair.starts_with("state=")).unwrap();
        let cookies = format!("{}; {}", session.cookie, leaving.cookie("oidc-flow"));
        let denied = format!("/_callback?error=access_denied&{state}");
        let back = Session::get_as(&env.app, &denied, Some(&cookies)).await;
        assert_eq!(back.location(), to, "{}", back.body);

        let forged = "/_callback?error=access_denied&state=forged";
        let page = Session::get_as(&env.app, forged, Some(&cookies)).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn a_form_too_long_to_keep_says_so() {
    let env = Env::new().await;
    let session = env.session("oidc", None).await;
    // Nothing that compresses.
    let long: String = (0..200).map(|_| webauthn::new_challenge()).collect();
    let mut fields = CREATE.to_vec();
    fields.push(("path_kind:0", &long));

    let page = session.post(&env.app, PAT, &fields).await;
    assert!(page.body.contains("too long to be kept"), "{}", page.body);
    assert!(!sets_cookie(&page, "pat-draft"));
    assert!(!sign_in_link(&page.body).contains("resume"), "{}", page.body);
}
