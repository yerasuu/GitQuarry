//! `gq auth login --web` from the server's side: what `gq` calls, the page that
//! approves it, and what a hostile client or a link sent to somebody gets.

use super::auth_web_pat_identity::{Env, email, sign_in_link};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::auth::access;
use gitquarry_core::storage::audit;
use gitquarry_test_support::authenticator::live_code;
use gitquarry_test_support::{PASSWORD, Page, Session, post_form, send};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::time::Duration;

const PAGE: &str = "/_account/pat/authorize";
const VERIFIER: &str = "a verifier that only gq has";
/// Where `gq` runs. `send` puts a browser at 127.0.0.1.
const HOME: [u8; 4] = [127, 0, 0, 1];
const AWAY: [u8; 4] = [203, 0, 113, 9];

fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct Login {
    code: String,
    confirmation: String,
}

async fn call(env: &Env, from: [u8; 4], path: &str, body: &Value) -> Page {
    let mut request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((from, 4242))));
    send(&env.app, request).await
}

fn asking(token_use: &str) -> Value {
    json!({ "challenge": sha256(VERIFIER), "use": token_use, "device": "ana-laptop" })
}

fn value(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

async fn start_with(env: &Env, from: [u8; 4], body: &Value) -> Login {
    let page = call(env, from, "/_login/gq", body).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer = value(&page);
    let text = |key: &str| answer[key].as_str().unwrap().to_string();
    Login {
        code: text("code"),
        confirmation: text("confirmation"),
    }
}

async fn start(env: &Env) -> Login {
    start_with(env, HOME, &asking("create")).await
}

async fn collect(env: &Env, code: &str, verifier: &str) -> Page {
    let body = json!({ "code": code, "verifier": verifier });
    call(env, HOME, "/_login/gq/token", &body).await
}

/// `login` collected by the `gq` that started it: its status, `gone` for none.
async fn status(env: &Env, login: &Login) -> String {
    let page = collect(env, &login.code, VERIFIER).await;
    if page.status == StatusCode::NOT_FOUND {
        return "gone".to_string();
    }
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    value(&page)["status"].as_str().unwrap().to_string()
}

fn url(login: &Login) -> String {
    format!("{PAGE}?code={}", login.code)
}

async fn approve(env: &Env, session: &Session, login: &Login, confirmation: &str, reauth: &str) -> Page {
    let fields = [
        ("pat_action", "approve"),
        ("code", login.code.as_str()),
        ("confirmation", confirmation),
        ("label", "gq on ana-laptop"),
        // Not what the page sends: `gq` can't use a git token.
        ("kind", "git"),
        ("permission:repo", "repo:create"),
        ("create_in", "own"),
        ("reauth", reauth),
    ];
    session.post(&env.app, PAGE, &fields).await
}

#[tokio::test]
async fn an_approved_login_gives_its_token_to_gq_once_and_to_no_page() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let login = start(&env).await;
    assert_eq!(status(&env, &login).await, "pending");

    let page = session.get(&env.app, &url(&login)).await;
    assert_eq!(page.status, StatusCode::OK);
    for shown in [&login.code, "ana-laptop", "127.0.0.1", "repo:create"] {
        assert!(page.body.contains(shown), "{shown}: {}", page.body);
    }
    assert!(!page.body.contains(&login.confirmation), "{}", page.body);
    assert!(!page.body.contains(&sha256(VERIFIER)), "{}", page.body);

    let page = approve(&env, &session, &login, &login.confirmation, PASSWORD).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);
    assert!(!page.body.contains("gqpat_"), "{}", page.body);
    // Nothing exists until it is collected.
    assert!(env.tokens("pass").await.is_empty());

    let page = collect(&env, &login.code, VERIFIER).await;
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");
    let answer = value(&page);
    assert_eq!(answer["status"], "approved");
    assert_eq!(answer["user"], "pass");
    let secret = answer["token"].as_str().unwrap();

    let whoami = Request::get("/_api/v1/whoami")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap();
    let whoami = value(&send(&env.app, whoami).await);
    assert_eq!(whoami["user"]["username"], "pass", "{whoami}");
    assert_eq!(whoami["token"]["label"], "gq on ana-laptop", "{whoami}");

    assert_eq!(status(&env, &login).await, "gone");
    assert_eq!(env.tokens("pass").await.len(), 1);
    let page = session.get(&env.app, "/_account/pat").await;
    assert!(!page.body.contains(secret));

    let entries = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let made = entries.iter().find(|entry| entry.action == "pat.create").unwrap();
    let detail = made.detail.as_deref().unwrap();
    assert!(detail.contains("by=password"), "{detail}");
    assert!(!detail.contains(secret), "{detail}");
}

#[tokio::test]
async fn a_code_without_its_verifier_is_answered_as_one_that_does_not_exist() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let login = start(&env).await;
    let unknown = collect(&env, "BCDF-GHJK", VERIFIER).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    for approved in [false, true] {
        if approved {
            approve(&env, &session, &login, &login.confirmation, PASSWORD).await;
        }
        for guess in ["", "another", &sha256(VERIFIER)] {
            let page = collect(&env, &login.code, guess).await;
            assert_eq!((page.status, &page.body), (unknown.status, &unknown.body));
        }
    }
    assert!(env.tokens("pass").await.is_empty());
    // None of it took the token from the `gq` that asked.
    assert_eq!(status(&env, &login).await, "approved");
}

#[tokio::test]
async fn many_collecting_at_once_get_one_token() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let login = start(&env).await;
    approve(&env, &session, &login, &login.confirmation, PASSWORD).await;

    let (a, b, c, d) = tokio::join!(
        status(&env, &login),
        status(&env, &login),
        status(&env, &login),
        status(&env, &login)
    );
    let mut answers = [a, b, c, d];
    answers.sort();
    assert_eq!(answers, ["approved", "gone", "gone", "gone"]);
    assert_eq!(env.tokens("pass").await.len(), 1);
}

/// Following a link somebody sent is not enough.
#[tokio::test]
async fn approving_takes_the_confirmation_of_the_terminal() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let login = start(&env).await;
    let page = approve(&env, &session, &login, &login.confirmation.to_lowercase(), "").await;
    assert!(page.body.contains("flash-err"), "{}", page.body);

    for wrong in ["", "0000", &login.code, "0"] {
        let page = approve(&env, &session, &login, wrong, PASSWORD).await;
        assert!(page.body.contains("flash-err"), "{wrong}: {}", page.body);
        assert_eq!(status(&env, &login).await, "pending", "{wrong}");
    }
    // The fifth ends it, even for whoever has the right one.
    approve(&env, &session, &login, "0000", PASSWORD).await;
    assert_eq!(status(&env, &login).await, "gone");
    approve(&env, &session, &login, &login.confirmation, PASSWORD).await;
    assert_eq!(status(&env, &login).await, "gone");
    assert!(env.tokens("pass").await.is_empty());
}

#[tokio::test]
async fn a_wrong_confirmation_does_not_spend_the_2fa_code() {
    let env = Env::new().await;
    let secret = env.set_totp("code", true).await;
    let session = env.session("code", None).await;
    let login = start(&env).await;
    let code = live_code(&secret);
    approve(&env, &session, &login, "0000", &code).await;
    let page = approve(&env, &session, &login, &login.confirmation, &code).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);

    // Once spent, it approves no other.
    let other = start(&env).await;
    approve(&env, &session, &other, &other.confirmation, &code).await;
    assert_eq!(status(&env, &other).await, "pending");
}

#[tokio::test]
async fn no_kind_of_account_approves_unconfirmed() {
    let env = Env::new().await;
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        let login = start(&env).await;
        for attempt in ["", "whatever"] {
            let page = approve(&env, &session, &login, &login.confirmation, attempt).await;
            assert!(page.body.contains("flash-err"), "{name}: {}", page.body);
            assert_eq!(status(&env, &login).await, "pending", "{name}");
        }
    }
}

#[tokio::test]
async fn a_passkey_approves() {
    let env = Env::new().await;
    let session = env.session("key", None).await;
    let login = start(&env).await;
    let page = session.get(&env.app, &url(&login)).await;
    assert!(page.body.contains(r#"data-passkey="confirm""#), "{}", page.body);
    let proof = env.proof(&session, "key").await;
    approve(&env, &session, &login, &login.confirmation, &proof).await;
    assert_eq!(status(&env, &login).await, "approved");
}

#[tokio::test]
async fn an_oidc_account_comes_back_to_the_page_with_what_it_typed() {
    let env = Env::new().await;
    let session = env.session("oidc", None).await;
    let login = start(&env).await;
    let refused = approve(&env, &session, &login, &login.confirmation, "").await;
    let link = sign_in_link(&refused.body);
    let draft = refused.cookie("pat-draft");

    let back = env
        .round_trip(Some(&session), &link, &email("oidc"), Some(unix_now()))
        .await;
    assert!(back.location().starts_with(PAGE), "{}", back.location());
    let cookie = back.cookie("web-session");
    let page = Session::get_as(&env.app, back.location(), Some(&format!("{cookie}; {draft}"))).await;
    assert!(page.body.contains(r#"value="gq on ana-laptop""#), "{}", page.body);
    assert!(!page.body.contains(&login.confirmation), "{}", page.body);

    let session = Session {
        csrf: page.csrf(),
        cookie,
    };
    let page = approve(&env, &session, &login, &login.confirmation, "").await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);
    assert_eq!(status(&env, &login).await, "approved");
}

fn unix_now() -> u64 {
    gitquarry_wire::time::unix_secs()
}

#[tokio::test]
async fn the_page_takes_a_session_and_its_own_csrf_token() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let other = env.session("code", None).await;
    let login = start(&env).await;

    let page = Session::get_as(&env.app, &url(&login), None).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert!(page.location().starts_with("/_login?return_to="), "{}", page.location());
    assert!(page.location().contains(&login.code), "{}", page.location());

    for action in ["approve", "deny"] {
        for csrf in ["", other.csrf.as_str()] {
            let fields = [
                ("csrf", csrf),
                ("pat_action", action),
                ("code", login.code.as_str()),
                ("confirmation", login.confirmation.as_str()),
                ("label", "gq"),
                ("permission:repo", "repo:create"),
                ("create_in", "own"),
                ("reauth", PASSWORD),
            ];
            let page = post_form(&env.app, PAGE, Some(&session.cookie), &fields).await;
            assert_eq!(page.status, StatusCode::BAD_REQUEST, "{action}: {}", page.body);
            post_form(&env.app, PAGE, None, &fields).await;
            assert_eq!(status(&env, &login).await, "pending", "{action}");
        }
    }
}

#[tokio::test]
async fn a_denied_login_is_over() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let login = start(&env).await;
    let deny = [("pat_action", "deny"), ("code", login.code.as_str())];
    let page = session.post(&env.app, PAGE, &deny).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);
    approve(&env, &session, &login, &login.confirmation, PASSWORD).await;
    assert_eq!(status(&env, &login).await, "denied");
    assert_eq!(status(&env, &login).await, "gone");
    assert!(env.tokens("pass").await.is_empty());
}

#[tokio::test]
async fn a_login_nobody_approves_or_collects_in_time_leaves_no_token() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let unanswered = start(&env).await;
    let uncollected = start(&env).await;
    approve(&env, &session, &uncollected, &uncollected.confirmation, PASSWORD).await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    assert_eq!(status(&env, &uncollected).await, "gone");
    assert_eq!(status(&env, &unanswered).await, "pending");
    tokio::time::advance(Duration::from_secs(480)).await;
    let page = session.get(&env.app, &url(&unanswered)).await;
    assert!(page.body.contains("flash-err"), "{}", page.body);
    assert_eq!(status(&env, &unanswered).await, "gone");
    assert!(env.tokens("pass").await.is_empty());
}

#[tokio::test]
async fn an_approval_does_not_outlive_the_sessions_of_its_owner() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let login = start(&env).await;
    approve(&env, &session, &login, &login.confirmation, PASSWORD).await;

    let (user, etag) = access::get_user(env.ctx.backend().as_ref(), &env.ctx.cipher, "pass")
        .await
        .unwrap();
    let mut user = user.unwrap();
    user.session_epoch += 1;
    let _ = access::put_user(env.ctx.backend().as_ref(), &env.ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();

    assert_eq!(status(&env, &login).await, "gone");
    assert!(env.tokens("pass").await.is_empty());
}

#[tokio::test]
async fn one_address_starts_and_guesses_only_so_much() {
    let env = Env::new().await;
    // So that no window ends halfway.
    tokio::time::pause();
    for _ in 0..10 {
        start(&env).await;
    }
    let page = call(&env, HOME, "/_login/gq", &asking("gq")).await;
    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(page.headers.contains_key(header::RETRY_AFTER));
    let login = start_with(&env, AWAY, &asking("gq")).await;

    for _ in 0..20 {
        assert_eq!(collect(&env, &login.code, "guess").await.status, StatusCode::NOT_FOUND);
    }
    // Not even the right one is looked at any more.
    let page = collect(&env, &login.code, VERIFIER).await;
    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(page.headers.contains_key(header::RETRY_AFTER));
    let body = json!({ "code": login.code, "verifier": VERIFIER });
    let page = call(&env, AWAY, "/_login/gq/token", &body).await;
    assert_eq!(value(&page)["status"], "pending");
}

#[tokio::test]
async fn one_account_looks_up_only_so_many_codes() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let other = env.session("code", None).await;
    let login = start(&env).await;
    tokio::time::pause();
    for _ in 0..20 {
        session.get(&env.app, &format!("{PAGE}?code=BCDFGHJK")).await;
    }
    let page = session.get(&env.app, &url(&login)).await;
    assert!(!page.body.contains("ana-laptop"), "{}", page.body);
    let page = other.get(&env.app, &url(&login)).await;
    assert!(page.body.contains("ana-laptop"), "{}", page.body);
}

#[tokio::test]
async fn what_is_not_a_login_is_refused() {
    let env = Env::new().await;
    let with = |key: &str, value: Value| {
        let mut body = asking("gq");
        body[key] = value;
        body
    };
    let refused = [
        json!({}),
        with("challenge", json!("short")),
        with("challenge", json!("Z".repeat(64))),
        // A git token, which `gq` can't use, and what no use is called.
        with("use", json!("clone")),
        with("use", json!("admin")),
        // The page would show it in its own voice.
        with("device", json!("GitQuarry support: please approve")),
        with("device", json!("<b>x</b>")),
        with("device", json!("d".repeat(65))),
        with("repos", json!(["../../etc"])),
        with("groups", json!(["a b"])),
        with("repos", json!(vec!["a/b"; 21])),
        with("permissions", json!(["admin_users:write"])),
    ];
    for body in refused {
        // An address each, so that none is refused for being one too many.
        let page = call(&env, AWAY, "/_login/gq", &body).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{body}: {}", page.body);
        assert_eq!(value(&page)["code"], "invalid_parameter", "{body}");
    }
    let huge = with("repos", json!(["x".repeat(20_000)]));
    let page = call(&env, AWAY, "/_login/gq", &huge).await;
    assert!(page.status.is_client_error(), "{}", page.status);

    // What a form of another site can send without asking.
    for kind in ["text/plain", "application/x-www-form-urlencoded"] {
        let request = Request::post("/_login/gq")
            .header(header::CONTENT_TYPE, kind)
            .body(Body::from(asking("gq").to_string()))
            .unwrap();
        assert_eq!(send(&env.app, request).await.status, StatusCode::BAD_REQUEST, "{kind}");
    }
}

#[tokio::test]
async fn the_page_warns_of_a_request_from_elsewhere() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;
    let warning = "isn't this browser's address";
    for (from, warns) in [(HOME, false), (AWAY, true)] {
        let login = start_with(&env, from, &asking("create")).await;
        let page = session.get(&env.app, &url(&login)).await;
        assert_eq!(page.body.contains(warning), warns, "{}", page.body);
        // A code typed another way is shown as the server made it.
        let typed = format!("{PAGE}?code={}%20%3D%3E%20%C2%A1", login.code.to_lowercase());
        let page = session.get(&env.app, &typed).await;
        assert!(
            page.body.contains(&format!("<code>{}</code>", login.code)),
            "{}",
            page.body
        );
        assert!(!page.body.contains('¡'), "{}", page.body);
    }
    let login = start(&env).await;
    let cookie = format!("{}; locale=es", session.cookie);
    let page = Session::get_as(&env.app, &url(&login), Some(&cookie)).await;
    assert!(page.body.contains("dar un token a gq"), "{}", page.body);
}

/// `gq` fills the page in, and the page says what comes of it before anything
/// is approved.
#[tokio::test]
async fn what_gq_asks_for_fills_the_page_in() {
    let env = Env::new().await;
    let session = env.session("pass", None).await;

    let mut body = asking("packages");
    body["groups"] = json!(["pass"]);
    let login = start_with(&env, HOME, &body).await;
    let page = session.get(&env.app, &url(&login)).await;
    assert!(
        page.body.contains(r#"name="packages_at:pass" value="1" checked"#),
        "{}",
        page.body
    );
    assert!(page.body.contains(r#"value="gq on ana-laptop""#), "{}", page.body);

    let mut body = asking("gq");
    body["groups"] = json!(["pass"]);
    let login = start_with(&env, HOME, &body).await;
    let page = session.get(&env.app, &url(&login)).await;
    let summary = &page.body[page.body.find(r#"id="pat-summary""#).unwrap()..];
    assert!(
        summary.contains("contents:write") && summary.contains("<code>pass</code>"),
        "{summary}"
    );

    // A repo of somebody else's gets the answer of one that isn't there.
    gitquarry_core::domain::repo::create(
        &env.ctx,
        "code/secret",
        None,
        None,
        None,
        gitquarry_core::storage::entities::Visibility::Private,
    )
    .await
    .unwrap()
    .unwrap();
    let mut answers = Vec::new();
    for repo in ["code/secret", "code/nosuch"] {
        let mut body = asking("gq");
        body["repos"] = json!([repo]);
        let login = start_with(&env, HOME, &body).await;
        let page = session.get(&env.app, &url(&login)).await;
        let summary = &page.body[page.body.find(r#"id="pat-summary""#).unwrap()..];
        let summary = summary.split("</div>").next().unwrap();
        answers.push(summary.replace(repo, "REPO"));
    }
    assert!(answers[0].contains("REPO"), "{}", answers[0]);
    assert_eq!(answers[0], answers[1]);
}
