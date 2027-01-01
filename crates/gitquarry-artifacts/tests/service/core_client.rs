use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use gitquarry_artifacts::core_client::CoreClient;
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::{NamespaceOwner, NamespacePermissionRequest, PermissionLevel};
use gitquarry_wire::ipc::{INTERNAL_TOKEN_HEADER, LOOPBACK_REQUEST_TIMEOUT};
use std::time::{Duration, Instant};

const TOKEN: &str = "secret";

fn request() -> NamespacePermissionRequest {
    NamespacePermissionRequest {
        username: "alice".to_string(),
        user_uid: Uid::from("alice-uid".to_string()),
        token: Some(Uid::from("token-uid".to_string())),
        owner: NamespaceOwner::Group(Uid::from("acme-uid".to_string())),
        require: PermissionLevel::Developer,
    }
}

/// Serves `app` under `/_internal`, the prefix `core_internal_url` carries.
async fn serve(app: Router) -> CoreClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, Router::new().nest("/_internal", app))
            .await
            .unwrap();
    });
    CoreClient::new(format!("http://{addr}/_internal"), TOKEN.to_string()).unwrap()
}

/// Answers like core's handler, after checking the request carries the
/// token and the shape core deserializes.
async fn handler_namespace_permission(headers: HeaderMap, body: axum::Json<serde_json::Value>) -> impl IntoResponse {
    if headers.get(INTERNAL_TOKEN_HEADER).and_then(|v| v.to_str().ok()) != Some(TOKEN) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let expected = serde_json::json!({
        "username": "alice",
        "user_uid": "alice-uid",
        "token": "token-uid",
        "owner": {"kind": "group", "uid": "acme-uid"},
        "require": "developer",
    });
    axum::Json(serde_json::json!({ "ok": body.0 == expected })).into_response()
}

#[tokio::test]
async fn namespace_permission_returns_cores_decision() {
    let core = serve(Router::new().route("/artifacts/namespace-permission", post(handler_namespace_permission))).await;
    assert!(core.namespace_permission(&request()).await.unwrap());
}

#[tokio::test]
async fn a_401_from_core_is_an_error_not_a_decision() {
    let core = serve(Router::new().route(
        "/artifacts/namespace-permission",
        post(|| async {
            gitquarry_wire::ipc::json_error(StatusCode::UNAUTHORIZED, "missing or invalid internal token")
        }),
    ))
    .await;
    let error = core.namespace_permission(&request()).await.unwrap_err();
    assert!(format!("{error:#}").contains("401"), "{error:#}");
}

#[tokio::test]
async fn invalid_json_from_core_is_an_error() {
    let core = serve(Router::new().route("/artifacts/namespace-permission", post(|| async { "ok: true" }))).await;
    let error = core.namespace_permission(&request()).await.unwrap_err();
    assert!(format!("{error:#}").contains("wasn't valid JSON"), "{error:#}");
}

/// A body that parses as JSON but lacks `ok` must not read as permission.
#[tokio::test]
async fn a_response_without_ok_is_an_error() {
    let core = serve(Router::new().route(
        "/artifacts/namespace-permission",
        post(|| async { axum::Json(serde_json::json!({ "error": "boom" })) }),
    ))
    .await;
    assert!(core.namespace_permission(&request()).await.is_err());
}

/// A core that accepts the connection and never answers must fail the call
/// once the loopback timeout passes, instead of holding the request forever.
#[tokio::test]
async fn a_core_that_never_answers_times_out() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let core = CoreClient::new(format!("http://{addr}/_internal"), TOKEN.to_string()).unwrap();

    let started = Instant::now();
    let result = tokio::time::timeout(
        LOOPBACK_REQUEST_TIMEOUT + Duration::from_secs(10),
        core.namespace_permission(&request()),
    )
    .await;
    let error = result.expect("the client's own timeout fires first").unwrap_err();
    assert!(started.elapsed() >= LOOPBACK_REQUEST_TIMEOUT);
    let reqwest_error = error
        .chain()
        .find_map(|e| e.downcast_ref::<reqwest::Error>())
        .expect("a reqwest error in the chain");
    assert!(reqwest_error.is_timeout(), "{error:#}");
}

#[test]
fn a_core_url_that_is_not_a_base_is_rejected_at_construction() {
    assert!(CoreClient::new("mailto:core@example.com".to_string(), TOKEN.to_string()).is_err());
}
