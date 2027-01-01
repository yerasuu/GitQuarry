use gitquarry_federation::core_client::{CoreClient, ForkFromRemote};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Answers one request with `404` and returns its request line.
async fn request_line_of(call: impl AsyncFnOnce(CoreClient)) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = socket.read(&mut buf).await.unwrap();
        socket
            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        String::from_utf8_lossy(&buf[..n]).lines().next().unwrap().to_string()
    });
    call(CoreClient::new(base, "secret".to_string()).unwrap()).await;
    server.await.unwrap()
}

#[tokio::test]
async fn query_values_cannot_add_a_second_parameter() {
    let line = request_line_of(async |core| {
        let _ = core.uid_for_name("a&uid=evil#x y").await;
    })
    .await;
    assert_eq!(
        line,
        "GET /_internal/repos/uid-for-name?name=a%26uid%3Devil%23x+y HTTP/1.1"
    );
}

#[tokio::test]
async fn repo_name_in_a_path_is_percent_encoded() {
    let line = request_line_of(async |core| {
        let _ = core.public_repo("alice/pro j?x").await;
    })
    .await;
    assert_eq!(line, "GET /_internal/repos/public/alice/pro%20j%3Fx HTTP/1.1");
}

#[tokio::test]
async fn merge_request_lookup_encodes_the_repo_and_keeps_the_number() {
    let line = request_line_of(async |core| {
        let _ = core.merge_request_detail("alice/proj&number=9", 3).await;
    })
    .await;
    assert_eq!(
        line,
        "GET /_internal/merge-requests?repo=alice%2Fproj%26number%3D9&number=3 HTTP/1.1"
    );
}

#[tokio::test]
async fn repo_name_with_a_dot_segment_is_refused_before_any_request() {
    let core = CoreClient::new("http://127.0.0.1:1/_internal".to_string(), "secret".to_string()).unwrap();
    assert!(core.public_repo("../../authorize").await.is_err());
}

#[tokio::test]
async fn a_core_that_never_answers_fails_within_the_request_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    // Accepts and holds the socket open without ever replying.
    let _hung = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
        drop(socket);
    });
    let core = CoreClient::new(base, "secret".to_string()).unwrap();
    let started = std::time::Instant::now();
    let result = core.uid_for_name("alice").await;
    assert!(result.is_err());
    let limit = gitquarry_wire::ipc::LOOPBACK_REQUEST_TIMEOUT + std::time::Duration::from_secs(5);
    assert!(started.elapsed() < limit, "took {:?}", started.elapsed());
}

/// Core fetches the whole repo and uploads it before it answers a fork.
#[tokio::test]
async fn a_fork_may_take_longer_than_any_other_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    let core = axum::Router::new().route(
        "/_internal/repos/fork-from-remote",
        axum::routing::post(|| async {
            tokio::time::sleep(gitquarry_wire::ipc::LOOPBACK_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
            axum::Json(serde_json::json!({ "ok": true, "repo_uid": "new-uid" }))
        }),
    );
    tokio::spawn(async move { axum::serve(listener, core).await.unwrap() });

    let outcome = CoreClient::new(base, "secret".to_string())
        .unwrap()
        .fork_from_remote(&ForkFromRemote {
            source_git_base_url: "https://peer.example",
            source_repo_name: "acme/demo",
            dest_full_name: "alice/demo",
            dest_owner_kind: "user",
            dest_owner_uid: &"alice-uid".to_string().into(),
            description: None,
            peer_label: "acme",
            acting_username: "alice",
            acting_uid: &"alice-uid".to_string().into(),
        })
        .await;
    assert!(outcome.unwrap().ok);
}

/// A core whose every route answers 404, with core's JSON error or bare.
async fn not_found_core(json: bool) -> CoreClient {
    let app = axum::Router::new().fallback(move || async move {
        if json {
            gitquarry_wire::ipc::json_error(axum::http::StatusCode::NOT_FOUND, "no such thing")
        } else {
            axum::response::IntoResponse::into_response(axum::http::StatusCode::NOT_FOUND)
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    CoreClient::new(base, "secret".to_string()).unwrap()
}

/// Whatever answered isn't core's internal API: a wrong `core_internal_url`,
/// or a core too old to have the route.
#[tokio::test]
async fn a_404_that_is_not_core_s_own_is_a_failure() {
    let core = not_found_core(false).await;
    assert!(core.public_repo("alice/demo").await.is_err());
    assert!(core.uid_for_name("alice/demo").await.is_err());
    assert!(core.merge_request_detail("alice/demo", 1).await.is_err());
    assert!(core.list_merge_requests("alice/demo", None).await.is_err());
}

#[tokio::test]
async fn core_s_own_404_means_there_is_no_such_thing() {
    let core = not_found_core(true).await;
    assert!(core.public_repo("alice/demo").await.unwrap().is_none());
    assert!(core.uid_for_name("alice/demo").await.unwrap().is_none());
    assert!(core.merge_request_detail("alice/demo", 1).await.unwrap().is_none());
    // A repo that is gone has no list, not an empty one.
    let gone = core.list_merge_requests("alice/demo", None).await.unwrap_err();
    let refusal = gone
        .downcast_ref::<gitquarry_federation::core_client::CoreRefusal>()
        .unwrap();
    assert_eq!(refusal.status, axum::http::StatusCode::NOT_FOUND);
}
