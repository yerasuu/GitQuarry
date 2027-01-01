//! `/_api/pulls*` through `web::router`, against a stand-in for core's
//! `/_internal/*` that knows two repos: `alice/demo` (alice is a reporter)
//! and `bob/secret` (private, alice has no access).

use axum::body::Body;
use axum::extract::Query;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use gitquarry_federation::domain;
use gitquarry_federation::entities::AccessToken;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use s3db::Entity;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

const DEMO_UID: &str = "uid-demo";
const SECRET_UID: &str = "uid-secret";

/// Counts every MR core is asked to create, so a test can assert a refused
/// request never got that far.
async fn fake_core(created: Arc<AtomicU32>) -> String {
    let app = axum::Router::new()
        .route(
            "/_internal/repos/uid-for-name",
            axum::routing::get(|q: Query<HashMap<String, String>>| async move {
                match q.get("name").map(String::as_str) {
                    Some("alice/demo") => axum::Json(serde_json::json!({ "uid": DEMO_UID })).into_response(),
                    Some("bob/secret") => axum::Json(serde_json::json!({ "uid": SECRET_UID })).into_response(),
                    _ => gitquarry_wire::ipc::json_error(StatusCode::NOT_FOUND, "no such repo"),
                }
            }),
        )
        .route(
            "/_internal/repos/public/{*name}",
            axum::routing::get(|| async { gitquarry_wire::ipc::json_error(StatusCode::NOT_FOUND, "no such repo") }),
        )
        .route(
            "/_internal/authorize",
            axum::routing::post(|axum::Json(req): axum::Json<serde_json::Value>| async move {
                let ok = req["username"] == "alice" && req["repo"] == "alice/demo" && req["require"] == "reporter";
                axum::Json(serde_json::json!({ "ok": ok }))
            }),
        )
        .route(
            "/_internal/merge-requests",
            axum::routing::post(move || {
                let created = Arc::clone(&created);
                async move {
                    created.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// A read+write token alice owns, scoped to both repos — so only core's own
/// permission decision stands between it and `bob/secret`.
async fn alice_token(state: &gitquarry_federation::state::FederationState) -> String {
    token_of_alice(state, true).await
}

async fn token_of_alice(
    state: &gitquarry_federation::state::FederationState,
    ceiling: impl Into<domain::token::Ceiling>,
) -> String {
    let repos = [DEMO_UID, SECRET_UID]
        .into_iter()
        .map(|uid| Uid::from(uid.to_string()))
        .collect();
    let (_, secret) = domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "pr api",
        repos,
        ceiling,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    secret
}

fn post_json(path: &str, secret: &str, body: serde_json::Value) -> Request<Body> {
    Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

#[tokio::test]
async fn an_unreachable_core_is_a_bad_gateway_not_an_access_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1/_internal");
    let secret = alice_token(&state).await;

    let comment = post_json(
        "/_api/pulls/comment",
        &secret,
        serde_json::json!({ "repo": "alice/demo", "number": 1, "body": "hi" }),
    );
    assert_eq!(
        send(&router(Arc::clone(&state)), comment).await.status,
        StatusCode::BAD_GATEWAY
    );

    let list = Request::get("/_api/pulls?repo=alice/demo")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&router(Arc::clone(&state)), list).await.status,
        StatusCode::BAD_GATEWAY
    );
}

#[tokio::test]
async fn an_unknown_token_is_still_unauthorized() {
    let dir = tempfile::tempdir().unwrap();
    let created = Arc::new(AtomicU32::new(0));
    let state = federation_state(dir.path(), &fake_core(Arc::clone(&created)).await);
    let comment = post_json(
        "/_api/pulls/comment",
        "token_nope",
        serde_json::json!({ "repo": "alice/demo", "number": 1, "body": "hi" }),
    );
    assert_eq!(
        send(&router(Arc::clone(&state)), comment).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_merge_request_from_a_private_fork_the_token_owner_cannot_read_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let created = Arc::new(AtomicU32::new(0));
    let state = federation_state(dir.path(), &fake_core(Arc::clone(&created)).await);
    let secret = alice_token(&state).await;
    let create = post_json(
        "/_api/pulls",
        &secret,
        serde_json::json!({
            "repo": "alice/demo", "source_repo": "bob/secret",
            "source_branch": "main", "target_branch": "main"
        }),
    );
    assert_eq!(
        send(&router(Arc::clone(&state)), create).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(created.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_reporter_opens_a_same_repo_merge_request() {
    let dir = tempfile::tempdir().unwrap();
    let created = Arc::new(AtomicU32::new(0));
    let state = federation_state(dir.path(), &fake_core(Arc::clone(&created)).await);
    let secret = alice_token(&state).await;
    let create = post_json(
        "/_api/pulls",
        &secret,
        serde_json::json!({ "repo": "alice/demo", "source_branch": "topic", "target_branch": "main" }),
    );
    assert_eq!(send(&router(Arc::clone(&state)), create).await.status, StatusCode::OK);
    assert_eq!(created.load(Ordering::SeqCst), 1);
}

fn get_with(path: &str, secret: &str) -> Request<Body> {
    Request::get(path)
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn a_missing_repo_and_a_forbidden_one_answer_alike() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core(Arc::new(AtomicU32::new(0))).await);
    let secret = alice_token(&state).await;
    let forbidden = send(
        &router(Arc::clone(&state)),
        get_with("/_api/pulls?repo=bob/secret", &secret),
    )
    .await;
    let missing = send(
        &router(Arc::clone(&state)),
        get_with("/_api/pulls?repo=nobody/none", &secret),
    )
    .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    assert_eq!(missing.status, forbidden.status);
    assert_eq!(missing.body, forbidden.body);
}

#[tokio::test]
async fn a_core_failure_does_not_reach_the_caller_as_core_text() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core(Arc::new(AtomicU32::new(0))).await);
    let secret = alice_token(&state).await;
    let comment = post_json(
        "/_api/pulls/comment",
        &secret,
        serde_json::json!({ "repo": "alice/demo", "number": 1, "body": "hi" }),
    );
    let resp = send(&router(Arc::clone(&state)), comment).await;
    assert_eq!(resp.status, StatusCode::BAD_GATEWAY);
    assert!(!resp.body.contains("127.0.0.1"), "{}", resp.body);
    assert!(!resp.body.contains("_internal"), "{}", resp.body);
}

/// A core that refuses what it is asked with `status` and a JSON error, the
/// way `internal_api` answers a merge request it rejects.
async fn refusing_core(status: StatusCode, message: &'static str) -> String {
    let refuse = move || async move { (status, axum::Json(serde_json::json!({ "error": message }))) };
    let app = axum::Router::new()
        .route(
            "/_internal/repos/uid-for-name",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "uid": DEMO_UID })) }),
        )
        .route(
            "/_internal/authorize",
            axum::routing::post(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
        )
        .route("/_internal/merge-requests", axum::routing::post(refuse))
        .route("/_internal/merge-requests/comment", axum::routing::post(refuse))
        .route("/_internal/merge-requests/merge", axum::routing::post(refuse));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

const WRITE_AND_MERGE: domain::token::Ceiling = domain::token::Ceiling {
    write: true,
    merge: true,
};

/// Every write of the API, as alice with a token that allows them all.
async fn every_write_against(core: &str) -> Vec<(StatusCode, String)> {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), core);
    let secret = token_of_alice(&state, WRITE_AND_MERGE).await;
    let mut answers = Vec::new();
    for (path, body) in [
        (
            "/_api/pulls",
            serde_json::json!({ "repo": "alice/demo", "source_branch": "nope", "target_branch": "main" }),
        ),
        (
            "/_api/pulls/comment",
            serde_json::json!({ "repo": "alice/demo", "number": 99, "body": "hi" }),
        ),
        (
            "/_api/pulls/merge",
            serde_json::json!({ "repo": "alice/demo", "number": 99 }),
        ),
    ] {
        let page = send(&router(Arc::clone(&state)), post_json(path, &secret, body)).await;
        answers.push((page.status, page.body));
    }
    answers
}

#[tokio::test]
async fn what_core_refuses_is_a_client_error_with_its_reason() {
    for status in [StatusCode::NOT_FOUND, StatusCode::UNPROCESSABLE_ENTITY] {
        let core = refusing_core(status, "no such thing").await;
        for (answered, body) in every_write_against(&core).await {
            assert_eq!(answered, status, "{body}");
            assert_eq!(body, r#"{"error":"no such thing"}"#);
        }
    }
}

#[tokio::test]
async fn a_core_error_is_never_a_success_nor_shown() {
    for status in [
        StatusCode::BAD_REQUEST,
        StatusCode::UNAUTHORIZED,
        StatusCode::CONFLICT,
        StatusCode::INTERNAL_SERVER_ERROR,
    ] {
        let core = refusing_core(status, "s3://bucket/key").await;
        for (answered, body) in every_write_against(&core).await {
            assert_eq!(answered, StatusCode::BAD_GATEWAY, "{body}");
            assert!(!body.contains("s3://"), "{body}");
        }
    }
}

/// Core sees a reporter either way, so only the token's own `write` keeps a
/// read-only one from opening merge requests and commenting as its owner.
#[tokio::test]
async fn a_read_only_token_neither_opens_a_merge_request_nor_comments() {
    let dir = tempfile::tempdir().unwrap();
    let created = Arc::new(AtomicU32::new(0));
    let state = federation_state(dir.path(), &fake_core(Arc::clone(&created)).await);
    let secret = token_of_alice(&state, false).await;
    for (path, body) in [
        (
            "/_api/pulls",
            serde_json::json!({ "repo": "alice/demo", "source_branch": "topic", "target_branch": "main" }),
        ),
        (
            "/_api/pulls/comment",
            serde_json::json!({ "repo": "alice/demo", "number": 1, "body": "hi" }),
        ),
    ] {
        let page = send(&router(Arc::clone(&state)), post_json(path, &secret, body)).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{path}: {}", page.body);
    }
    assert_eq!(created.load(Ordering::SeqCst), 0);

    // Reading a private repo is still what such a token is for: past the
    // ceiling, this core just has no listing to give.
    let list = send(
        &router(Arc::clone(&state)),
        get_with("/_api/pulls?repo=alice/demo", &secret),
    )
    .await;
    assert_ne!(list.status, StatusCode::FORBIDDEN, "{}", list.body);
}

/// A core without the routes at all, as behind a wrong `core_internal_url`.
#[tokio::test]
async fn a_404_that_is_not_core_s_own_is_a_bad_gateway() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let core = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await });
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &core);
    let secret = alice_token(&state).await;
    for path in [
        "/_api/pulls?repo=alice/demo",
        "/_api/pulls/detail?repo=alice/demo&number=1",
    ] {
        let page = send(&router(Arc::clone(&state)), get_with(path, &secret)).await;
        assert_eq!(page.status, StatusCode::BAD_GATEWAY, "{path}: {}", page.body);
    }
}

#[tokio::test]
async fn an_empty_repo_name_is_the_caller_s_mistake() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &fake_core(Arc::new(AtomicU32::new(0))).await);
    let secret = alice_token(&state).await;
    for path in ["/_api/pulls?repo=", "/_api/pulls/detail?repo=&number=1"] {
        let page = send(&router(Arc::clone(&state)), get_with(path, &secret)).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{path}: {}", page.body);
    }
}

/// A core that allows its caller everything and counts the merges it is asked.
async fn merging_core(merged: Arc<AtomicU32>) -> String {
    let app = axum::Router::new()
        .route(
            "/_internal/repos/uid-for-name",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "uid": DEMO_UID })) }),
        )
        .route(
            "/_internal/authorize",
            axum::routing::post(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
        )
        .route(
            "/_internal/merge-requests/comment",
            axum::routing::post(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
        )
        .route(
            "/_internal/merge-requests/merge",
            axum::routing::post(move || async move {
                merged.fetch_add(1, Ordering::SeqCst);
                axum::Json(serde_json::json!({ "merged": true, "sha": "abc" }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// The status of a comment and of a merge sent with `secret`.
async fn comment_and_merge(
    state: &Arc<gitquarry_federation::state::FederationState>,
    secret: &str,
) -> (StatusCode, StatusCode) {
    let comment = serde_json::json!({ "repo": "alice/demo", "number": 1, "body": "hi" });
    let merge = serde_json::json!({ "repo": "alice/demo", "number": 1 });
    let app = router(Arc::clone(state));
    (
        send(&app, post_json("/_api/pulls/comment", secret, comment))
            .await
            .status,
        send(&app, post_json("/_api/pulls/merge", secret, merge)).await.status,
    )
}

/// Core would let the owner merge, so only the token's own ceiling decides.
#[tokio::test]
async fn writing_and_merging_are_granted_apart() {
    let dir = tempfile::tempdir().unwrap();
    let merged = Arc::new(AtomicU32::new(0));
    let state = federation_state(dir.path(), &merging_core(Arc::clone(&merged)).await);

    let proposer = token_of_alice(&state, true).await;
    assert_eq!(
        comment_and_merge(&state, &proposer).await,
        (StatusCode::OK, StatusCode::FORBIDDEN)
    );
    assert_eq!(merged.load(Ordering::SeqCst), 0);

    let only_merge = domain::token::Ceiling {
        write: false,
        merge: true,
    };
    let merger = token_of_alice(&state, only_merge).await;
    assert_eq!(
        comment_and_merge(&state, &merger).await,
        (StatusCode::FORBIDDEN, StatusCode::OK)
    );
    assert_eq!(merged.load(Ordering::SeqCst), 1);

    // Core lets a git push through on `write` alone.
    let ask = serde_json::json!({ "secret": merger, "repo_uid": DEMO_UID });
    let ask = Request::post("/_internal-out/tokens/resolve")
        .body(Body::from(ask.to_string()))
        .unwrap();
    let resolved = send(&router(Arc::clone(&state)), ask).await;
    let resolved: serde_json::Value = serde_json::from_str(&resolved.body).unwrap();
    assert_eq!(resolved["ok"], true, "{resolved}");
    assert_eq!(resolved["write"], false, "{resolved}");
}

/// Such a token could merge when it was made; its record says nothing of it.
#[tokio::test]
async fn a_write_token_stored_before_the_merge_permission_only_writes() {
    let dir = tempfile::tempdir().unwrap();
    let merged = Arc::new(AtomicU32::new(0));
    let state = federation_state(dir.path(), &merging_core(Arc::clone(&merged)).await);
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let secret = token_of_alice(&state, WRITE_AND_MERGE).await;

    let token = domain::token::list_for_owner(backend, cipher, &gitquarry_test_support::token_owner("alice"))
        .await
        .unwrap()
        .remove(0);
    let records = AccessToken::COLLECTION;
    let (record, etag) = records
        .get::<serde_json::Value>(backend, cipher, token.uid.as_str())
        .await
        .unwrap();
    let mut record = record.expect("the token's record");
    let removed = record.as_object_mut().unwrap().remove("merge");
    assert_eq!(removed, Some(true.into()), "{record}");
    let stored = records.put(backend, cipher, token.uid.as_str(), &record, etag.as_deref());
    assert_eq!(stored.await.unwrap(), s3db::Cas::Ok);

    assert_eq!(
        comment_and_merge(&state, &secret).await,
        (StatusCode::OK, StatusCode::FORBIDDEN)
    );
    assert_eq!(merged.load(Ordering::SeqCst), 0);
}

/// The answer is a bare array, so the counts of merge requests core couldn't
/// read (#918) and had no room for reach the caller as core sent them.
#[tokio::test]
async fn the_list_passes_on_how_many_merge_requests_core_left_out() {
    let core = axum::Router::new()
        .route(
            "/_internal/repos/public/{*name}",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({ "name": "alice/demo", "description": null }))
            }),
        )
        .route(
            "/_internal/merge-requests/list",
            axum::routing::get(|| async {
                (
                    [("x-gitquarry-unreadable", "2"), ("x-gitquarry-omitted", "9")],
                    axum::Json(serde_json::json!([{ "number": 1 }])),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, core).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &base);

    let list = Request::get("/_api/pulls?repo=alice/demo").body(Body::empty()).unwrap();
    let page = send(&router(state), list).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(page.headers["x-gitquarry-unreadable"], "2");
    assert_eq!(page.headers["x-gitquarry-omitted"], "9");
}

/// `before` goes to core and the way to the next page comes back.
#[tokio::test]
async fn the_list_is_read_page_by_page() {
    let core = axum::Router::new()
        .route(
            "/_internal/repos/public/{*name}",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({ "name": "alice/demo", "description": null }))
            }),
        )
        .route(
            "/_internal/merge-requests/list",
            axum::routing::get(|uri: axum::http::Uri| async move {
                let query = uri.query().unwrap().to_string();
                (
                    [("x-gitquarry-omitted", "9"), ("x-gitquarry-next-before", "41")],
                    axum::Json(serde_json::json!([{ "number": 41, "title": query }])),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, core).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let app = router(federation_state(dir.path(), &base));
    let list = async |query: &str| {
        let req = Request::get(format!("/_api/pulls?repo=alice/demo{query}"));
        send(&app, req.body(Body::empty()).unwrap()).await
    };

    let page = list("&before=77").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("before=77"), "{}", page.body);
    assert_eq!(page.headers["x-gitquarry-next-before"], "41");

    let first = list("").await;
    assert!(!first.body.contains("before"), "{}", first.body);
    for bad in ["", "x", "-1"] {
        assert_eq!(list(&format!("&before={bad}")).await.status, StatusCode::BAD_REQUEST);
    }
}
