//! `/_account/tokens` through `web::router`, with a stand-in for the core
//! endpoints token creation needs.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use std::sync::Arc;

const REPO_UID: &str = "repo-uid-1";

/// Knows `alice/demo` (alice may use it) and `bob/secret` (exists, alice may not).
async fn fake_core() -> String {
    fake_core_allowing(365).await
}

/// [`fake_core`] whose operator lets a token live `max_days` at most.
async fn fake_core_allowing(max_days: u32) -> String {
    let app = axum::Router::new()
        .route(
            "/_internal/token-lifetime",
            axum::routing::get(move || async move { axum::Json(serde_json::json!({ "max_days": max_days })) }),
        )
        .route(
            "/_internal/repos/uid-for-name",
            axum::routing::get(
                |q: axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                    match q.get("name").map(String::as_str) {
                        Some("alice/demo") => axum::Json(serde_json::json!({"uid": REPO_UID})).into_response(),
                        Some("bob/secret") => axum::Json(serde_json::json!({"uid": "secret-uid"})).into_response(),
                        _ => gitquarry_wire::ipc::json_error(StatusCode::NOT_FOUND, "no such repo"),
                    }
                },
            ),
        )
        .route(
            "/_internal/authorize",
            axum::routing::post(|axum::Json(req): axum::Json<serde_json::Value>| async move {
                axum::Json(serde_json::json!({ "ok": req["repo"] == "alice/demo" }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn as_alice(req: axum::http::request::Builder) -> axum::http::request::Builder {
    req.header("x-gitquarry-user", "alice")
        .header("x-gitquarry-user-uid", "alice-uid")
        .header("x-gitquarry-csrf", "tok")
}

async fn page(state: &Arc<FederationState>) -> String {
    let req = as_alice(Request::get("/_account/tokens")).body(Body::empty()).unwrap();
    send(&router(Arc::clone(state)), req).await.body
}

async fn post(state: &Arc<FederationState>, form: &str) -> String {
    let req = as_alice(Request::post("/_account/tokens"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await.body
}

async fn seed_token(state: &FederationState, write: bool) {
    domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "peer A",
        [Uid::from(REPO_UID.to_string())].into_iter().collect(),
        write,
        None,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn revoking_reports_whether_a_token_was_actually_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let (token, secret) = domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "peer A",
        [Uid::from(REPO_UID.to_string())].into_iter().collect(),
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();

    assert!(
        post(&state, "action=revoke&uid=no-such-uid")
            .await
            .contains("no such token.")
    );
    assert!(
        post(&state, &format!("action=revoke&uid={}", token.uid))
            .await
            .contains("revoked.")
    );
    assert!(
        access::resolve_by_token(state.backend.as_ref(), &state.cipher, &secret)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn an_empty_forwarded_uid_is_refused_so_it_never_reaches_the_instance_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let req = Request::post("/_account/tokens")
        .header("x-gitquarry-user", "legacy")
        .header("x-gitquarry-user-uid", "")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("action=unlink_peer&peer=acme"))
        .unwrap();
    assert_eq!(
        send(&router(Arc::clone(&state)), req).await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// Core puts there its control to confirm who is creating the token.
#[tokio::test]
async fn only_the_create_form_has_a_place_to_confirm_who_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let slot = gitquarry_wire::IDENTITY_SLOT;
    let label = format!("action=create&label={}&repos=alice%2Fdemo", slot.replace('!', "%21"));
    let html = post(&state, &label).await;
    assert!(html.contains("your new token"), "{html}");

    let html = page(&state).await;
    assert_eq!(html.matches(slot).count(), 1, "{html}");
    let (before, _) = html.split_once(slot).unwrap();
    let form = &before[before.rfind("<form").unwrap()..];
    assert!(form.contains(r#"value="create""#), "{html}");
}

#[tokio::test]
async fn is_refused_without_the_user_and_uid_core_forwards() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let req = Request::get("/_account/tokens")
        .header("x-gitquarry-user", "alice")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&router(Arc::clone(&state)), req).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn empty_state_shows_hints() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let html = page(&state).await;
    assert!(html.contains("no tokens yet"));
    assert!(html.contains("no peers linked"));
}

#[tokio::test]
async fn read_only_and_read_write_tokens_render_distinct_scope_labels() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    seed_token(&state, false).await;
    seed_token(&state, true).await;
    let html = page(&state).await;
    assert!(html.contains("read-only"));
    assert!(html.contains("read+write"));
}

#[tokio::test]
async fn merging_has_a_box_of_its_own_that_read_write_does_not_tick() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    assert!(page(&state).await.contains(r#"name="merge""#));
    for (boxes, scope, granted) in [
        ("&write=on", "read+write", (true, false)),
        ("&merge=on", "read+merge", (false, true)),
        ("&write=on&merge=on", "read+write+merge", (true, true)),
    ] {
        let html = post(&state, &format!("action=create&label=peer+A&repos=alice%2Fdemo{boxes}")).await;
        assert!(html.contains(&format!("<td>{scope}</td>")), "{boxes}: {html}");
        let made = tokens_of_alice(&state).await.remove(0);
        assert_eq!((made.write, made.merge), granted, "{boxes}");
        domain::token::revoke(
            state.backend.as_ref(),
            &state.cipher,
            &gitquarry_test_support::token_owner("alice"),
            made.uid.as_str(),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_created_token_is_shown_once_and_resolves_to_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);

    let html = post(&state, "action=create&label=peer+A&repos=alice%2Fdemo").await;
    assert!(html.contains("your new token"), "{html}");
    let secret = html
        .split("<pre>")
        .nth(1)
        .and_then(|rest| rest.split("</pre>").next())
        .unwrap()
        .to_string();
    assert!(secret.starts_with("token_"));
    assert!(html.contains(&format!("<pre>{secret}</pre></details>")), "{html}");
    assert!(!html.contains("<details open"), "{html}");
    assert_eq!(html.matches(&secret).count(), 1, "{html}");
    assert!(html.contains("data-secret-copy"), "{html}");

    let (owner, token) = access::resolve_by_token(state.backend.as_ref(), &state.cipher, &secret)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner, gitquarry_test_support::token_owner("alice"));
    assert!(token.repos.contains(&Uid::from(REPO_UID.to_string())));
    assert!(
        !page(&state).await.contains(&secret),
        "the secret is only ever shown on creation"
    );
}

#[tokio::test]
async fn creating_a_token_for_an_unknown_repo_or_with_a_bad_label_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);

    let html = post(&state, "action=create&label=peer+A&repos=mallory%2Fsecret").await;
    assert!(
        html.contains("repo doesn&#39;t exist") || html.contains("repo doesn't exist"),
        "{html}"
    );
    let html = post(&state, "action=create&label=&repos=alice%2Fdemo").await;
    assert!(!html.contains("your new token"));
    assert!(
        domain::token::list_for_owner(
            state.backend.as_ref(),
            &state.cipher,
            &gitquarry_test_support::token_owner("alice")
        )
        .await
        .unwrap()
        .is_empty()
    );
}

#[tokio::test]
async fn a_linked_peer_offers_the_link_form() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let html = page(&state).await;
    assert!(html.contains(r#"value="link_peer""#));
    assert!(html.contains(r#"<option value="acme">acme</option>"#));
}

async fn tokens_of_alice(state: &FederationState) -> Vec<gitquarry_federation::entities::AccessToken> {
    domain::token::list_for_owner(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_bad_lifetime_creates_no_token_instead_of_one_that_never_expires() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    for days in ["abc", "0", "-5", "1.5", "366", "99999999999", "4294967296"] {
        let html = post(
            &state,
            &format!("action=create&label=peer+A&repos=alice%2Fdemo&expires_days={days}"),
        )
        .await;
        assert!(!html.contains("your new token"), "{days}: {html}");
    }
    assert!(tokens_of_alice(&state).await.is_empty());
}

#[tokio::test]
async fn a_token_without_a_lifetime_gets_the_default_and_never_lasts_forever() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let html = post(&state, "action=create&label=peer+A&repos=alice%2Fdemo").await;
    assert!(html.contains("your new token"), "{html}");
    let html = post(&state, "action=create&label=peer+B&repos=alice%2Fdemo&expires_days=365").await;
    assert!(html.contains("your new token"), "{html}");
    let tokens = tokens_of_alice(&state).await;
    assert_eq!(tokens.len(), 2);
    assert!(tokens.iter().all(|t| t.expires_at.is_some()));
}

#[tokio::test]
async fn a_repo_the_user_cannot_use_reads_like_one_that_does_not_exist() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let missing = post(&state, "action=create&label=peer+A&repos=nobody%2Fnone").await;
    let private = post(&state, "action=create&label=peer+A&repos=bob%2Fsecret").await;
    let strip = |html: &str, name: &str| html.split("<section").next().unwrap().replace(name, "X");
    assert_eq!(
        strip(&missing, "nobody/none"),
        strip(&private, "bob/secret"),
        "{private}"
    );
    assert!(tokens_of_alice(&state).await.is_empty());
}

#[tokio::test]
async fn token_pages_and_the_secret_they_show_are_never_cached() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let router = router(Arc::clone(&state));
    let get = as_alice(Request::get("/_account/tokens")).body(Body::empty()).unwrap();
    let created = as_alice(Request::post("/_account/tokens"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("action=create&label=peer+A&repos=alice%2Fdemo"))
        .unwrap();
    for req in [get, created] {
        let page = send(&router, req).await;
        assert_eq!(page.headers.get("cache-control").unwrap(), "no-store", "{}", page.body);
    }
}

#[tokio::test]
async fn the_page_hides_the_secret_typed_and_needs_no_inline_style() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    seed_token(&state, true).await;
    let peer = gitquarry_federation::entities::Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        linked_at: "2026-08-05T00:00:00Z".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let html = page(&state).await;
    let secret = html
        .split("<input ")
        .find(|input| input.contains("name=\"secret\""))
        .unwrap();
    assert!(secret.contains("type=\"password\""), "{secret}");
    assert!(!html.contains("style="), "{html}");
}

/// Makes every listing of peers fail.
async fn break_the_peer_list(state: &FederationState) {
    let _ = state
        .backend
        .put_cas(".conf/peers/broken.json", b"not a sealed record".to_vec(), None)
        .await
        .unwrap();
}

async fn submit(state: &Arc<FederationState>, form: &str) -> gitquarry_test_support::Page {
    let req = as_alice(Request::post("/_account/tokens"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await
}

#[tokio::test]
async fn a_page_that_cannot_be_read_never_says_there_is_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    seed_token(&state, false).await;
    break_the_peer_list(&state).await;
    let req = as_alice(Request::get("/_account/tokens")).body(Body::empty()).unwrap();
    let page = send(&router(Arc::clone(&state)), req).await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
    assert!(!page.body.contains("no peers linked"), "{}", page.body);
    assert!(!page.body.contains("sealed"), "{}", page.body);
}

/// The secret exists nowhere else: losing it to a failed listing would leave
/// a live token nobody can use.
#[tokio::test]
async fn an_action_that_worked_says_so_and_shows_the_secret_when_the_page_fails() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    break_the_peer_list(&state).await;

    let page = submit(&state, "action=create&label=peer+A&repos=alice%2Fdemo").await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
    assert_eq!(page.headers["cache-control"], "no-store");
    assert!(page.body.contains("token created."), "{}", page.body);
    let secret = page.body.split("<pre>").nth(1).unwrap().split("</pre>").next().unwrap();
    assert!(
        access::resolve_by_token(state.backend.as_ref(), &state.cipher, secret)
            .await
            .unwrap()
            .is_some()
    );

    let uid = &tokens_of_alice(&state).await[0].uid;
    let page = submit(&state, &format!("action=revoke&uid={uid}")).await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(page.body.contains("revoked."), "{}", page.body);
}

/// Alice's only token expires `days` from now, give or take an hour.
async fn assert_the_only_token_lives(state: &FederationState, days: u64) {
    let tokens = tokens_of_alice(state).await;
    assert_eq!(tokens.len(), 1);
    let expires = tokens[0].expires_at.as_deref().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let at = |secs| gitquarry_wire::time::format_unix_secs(now + days * 86_400 + secs - 3_600);
    assert!(expires > at(0).as_str() && expires < at(7_200).as_str(), "{expires}");
}

#[tokio::test]
async fn a_token_never_outlives_the_operator_s_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core_allowing(30).await);
    let html = page(&state).await;
    assert!(html.contains("1-30, default 30"), "{html}");
    assert!(html.contains("max=\"30\""), "{html}");

    let html = post(&state, "action=create&label=peer+A&repos=alice%2Fdemo&expires_days=31").await;
    assert!(html.contains("from 1 to 30"), "{html}");
    assert!(tokens_of_alice(&state).await.is_empty());

    let html = post(&state, "action=create&label=peer+A&repos=alice%2Fdemo").await;
    assert!(html.contains("your new token"), "{html}");
    assert_the_only_token_lives(&state, 30).await;
}

#[tokio::test]
async fn an_operator_who_allows_more_than_a_year_gets_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core_allowing(3650).await);
    let html = post(
        &state,
        "action=create&label=peer+A&repos=alice%2Fdemo&expires_days=1000",
    )
    .await;
    assert!(html.contains("your new token"), "{html}");
    assert_the_only_token_lives(&state, 1000).await;
}

/// Revoking needs nothing from core, so the page must not either.
#[tokio::test]
async fn without_core_the_page_still_lists_tokens_but_creates_none() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1/_internal");
    seed_token(&state, false).await;
    assert!(page(&state).await.contains("value=\"revoke\""));
    let html = post(&state, "action=create&label=peer+B&repos=alice%2Fdemo").await;
    assert!(html.contains("try again later"), "{html}");
    assert_eq!(tokens_of_alice(&state).await.len(), 1);
}

/// Each repo named costs core two calls, and nothing else limits this form.
#[tokio::test]
async fn creating_tokens_is_limited_by_the_core_calls_it_costs() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        rate_limit_token_max: 8,
        ..Arc::unwrap_or_clone(federation_state(dir.path(), &fake_core().await))
    });
    let form = "action=create&label=peer+A&repos=alice%2Fdemo,alice%2Fdemo";
    assert!(post(&state, form).await.contains("your new token"));
    assert!(post(&state, form).await.contains("your new token"));
    let html = post(&state, form).await;
    assert!(html.contains("too many tokens created"), "{html}");
    assert_eq!(tokens_of_alice(&state).await.len(), 2);
}

#[tokio::test]
async fn a_token_naming_too_many_repos_is_refused_before_asking_core() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1/_internal");
    let names: Vec<String> = (0..257).map(|n| format!("alice/r{n}")).collect();
    let html = post(&state, &format!("action=create&label=peer+A&repos={}", names.join(","))).await;
    assert!(html.contains("at most 256 repos"), "{html}");
}

#[tokio::test]
async fn the_page_and_its_answers_follow_the_language_core_names() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let spanish = |req: axum::http::request::Builder| as_alice(req).header("x-gitquarry-locale", "es");

    let req = spanish(Request::get("/_account/tokens")).body(Body::empty()).unwrap();
    let html = send(&router(Arc::clone(&state)), req).await.body;
    for text in [
        "crear un token",
        "aún no hay tokens.",
        "credenciales de pares enlazadas",
        "esta instancia aún no tiene pares enlazados.",
    ] {
        assert!(html.contains(text), "{text}: {html}");
    }
    assert!(!html.contains("create a token"), "{html}");

    for (form, answer) in [
        ("action=create&label=ci&repos=alice%2Fdemo", "token creado."),
        (
            "action=create&label=ci&repos=bob%2Fsecret",
            "el repositorio no existe: bob/secret",
        ),
        (
            "action=create&label=&repos=alice%2Fdemo",
            "la etiqueta del token no puede",
        ),
        (
            "action=link_peer&peer=nobody&secret=s",
            "no hay ningún par enlazado con ese nombre: nobody",
        ),
        ("action=revoke&uid=nothing", "ese token no existe."),
    ] {
        let req = spanish(Request::post("/_account/tokens"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap();
        let html = send(&router(Arc::clone(&state)), req).await.body;
        assert!(html.contains(answer), "{form}: {html}");
    }
}

#[tokio::test]
async fn a_credential_that_keeps_losing_its_write_says_so_in_the_viewers_language() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let state = Arc::new(FederationState {
        backend: Undeletable::contested(Arc::clone(&state.backend), ".conf/peer-tokens/"),
        ..Arc::unwrap_or_clone(state)
    });

    let req = as_alice(Request::post("/_account/tokens"))
        .header("x-gitquarry-locale", "es")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("action=link_peer&peer=acme&secret=s"))
        .unwrap();
    let html = send(&router(state), req).await.body;
    assert!(html.contains("no dejaba de cambiar al mismo tiempo"), "{html}");
}

/// The page alice gets for `form`, and what core is told to write in its audit
/// trail for it, as `action target detail`.
async fn reported(state: &Arc<FederationState>, form: &str) -> (String, Option<String>) {
    let req = as_alice(Request::post("/_account/tokens"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    let mut page = send(&router(Arc::clone(state)), req).await;
    let note = gitquarry_wire::take_audit(&mut page.headers);
    let note = note.map(|n| format!("{} {} {}", n.action, n.target, n.detail.unwrap_or_default()));
    (page.body, note)
}

/// The page answers 200 either way, so this is all core has to go by.
#[tokio::test]
async fn only_an_action_that_changed_something_is_reported_for_the_audit_trail() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();

    let refused = reported(&state, "action=create&label=ci&repos=bob/secret").await;
    assert_eq!(refused.1, None);
    let created = reported(&state, "action=create&label=ci&repos=alice/demo").await;
    let token = domain::token::list_for_owner(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
    )
    .await
    .unwrap()
    .remove(0);
    let uid = token.uid.as_str();
    assert_eq!(created.1, Some(format!("federation_token.create {uid} owner=alice")));

    for (form, expected) in [
        ("action=revoke&uid=no-such-uid".to_string(), None),
        (
            format!("action=revoke&uid={uid}"),
            Some(format!("federation_token.revoke {uid} owner=alice")),
        ),
        (format!("action=revoke&uid={uid}"), None),
        ("action=unlink_peer&peer=acme".to_string(), None),
        ("action=link_peer&peer=nobody&secret=s3cr3t".to_string(), None),
        (
            "action=link_peer&peer=acme&secret=s3cr3t".to_string(),
            Some("peer_credential.link acme ".to_string()),
        ),
        (
            "action=unlink_peer&peer=acme".to_string(),
            Some("peer_credential.unlink acme ".to_string()),
        ),
        ("action=make_coffee".to_string(), None),
    ] {
        assert_eq!(reported(&state, &form).await.1, expected, "{form}");
    }
}

/// A revocation that fails after its delete leaves a dead token that no retry
/// finds, so this is the only chance to report it; one that fails before
/// leaves the token live.
#[tokio::test]
async fn a_failed_revocation_is_reported_only_if_the_token_is_gone() {
    for (kept, is_reported) in [(".conf/tokens/.history/", true), (".conf/tokens/", false)] {
        let dir = tempfile::tempdir().unwrap();
        let state = federation_state(dir.path(), &fake_core().await);
        seed_token(&state, false).await;
        let token = domain::token::list_for_owner(
            state.backend.as_ref(),
            &state.cipher,
            &gitquarry_test_support::token_owner("alice"),
        )
        .await
        .unwrap()
        .remove(0);
        let state = Arc::new(FederationState {
            backend: Undeletable::over(Arc::clone(&state.backend), kept),
            ..Arc::unwrap_or_clone(state)
        });
        let (html, note) = reported(&state, &format!("action=revoke&uid={}", token.uid)).await;
        let left = domain::token::list_for_owner(
            state.backend.as_ref(),
            &state.cipher,
            &gitquarry_test_support::token_owner("alice"),
        )
        .await
        .unwrap();
        assert_eq!(left.is_empty(), is_reported, "{kept}: {html}");
        assert_eq!(note.is_some(), is_reported, "{kept}: {html}");
        // The purge is of every revoked token's copies.
        let says_whose = html.contains("or of another revoked token");
        assert_eq!(says_whose, is_reported, "{kept}: {html}");
    }
}

/// Whether the page holds each field as `filled` typed it.
fn assert_filled(html: &str, filled: bool) {
    for field in [
        r#"value="ci &quot;2&quot;""#,
        r#"value="bob/secret""#,
        r#"name="write" checked"#,
        r#"value="12""#,
    ] {
        assert_eq!(html.contains(field), filled, "{field}: {html}");
    }
    assert!(!html.contains(r#"name="merge" checked"#), "{html}");
}

#[tokio::test]
async fn a_refused_token_form_keeps_what_was_typed() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let typed = "label=ci+%222%22&repos=bob%2Fsecret&write=on&expires_days=12";
    assert_filled(&post(&state, &format!("action=create&{typed}")).await, true);
    // Core's own refusal: it words it, so the page says nothing.
    let shown = post(&state, &format!("action=redisplay&{typed}")).await;
    assert_filled(&shown, true);
    assert!(!shown.contains("class=\"flash\""), "{shown}");
    assert!(tokens_of_alice(&state).await.is_empty());
    assert_filled(&page(&state).await, false);
}

#[tokio::test]
async fn a_refused_peer_link_keeps_its_peer_and_label_but_not_the_secret() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core().await);
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let html = post(&state, "action=link_peer&peer=acme&label=mine&secret=").await;
    assert!(html.contains(r#"<option value="acme" selected>"#), "{html}");
    assert!(html.contains(r#"value="mine""#), "{html}");
    let html = post(&state, "action=link_peer&peer=nobody&label=mine&secret=s3cr3t").await;
    assert!(!html.contains("s3cr3t"), "{html}");
}
