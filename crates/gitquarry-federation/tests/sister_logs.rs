//! What the log says about the ban sync: a ban sent, one the other side
//! refused, one it never got, and one refused or ignored here. Never the
//! secret that went with them.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::domain::peer;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use std::io;
use std::sync::{Arc, Mutex};
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Log {
    type Writer = Self;
    fn make_writer(&self) -> Self {
        self.clone()
    }
}

impl Log {
    /// Collects this thread's events, which on a current-thread runtime is
    /// everything the test does.
    fn capture() -> (Self, DefaultGuard) {
        let log = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(log.clone())
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    /// The line that contains all of `parts`.
    fn assert_line(&self, parts: &[&str]) {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        assert!(!text.contains("secret-"), "a secret was logged: {text}");
        assert!(
            text.lines().any(|line| parts.iter().all(|part| line.contains(part))),
            "no line with {parts:?} in: {text}"
        );
    }
}

async fn link(state: &FederationState, name: &str, url: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn make_sister(state: &FederationState, name: &str, url: &str) {
    link(state, name, url).await;
    sister::request(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap();
    sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, &format!("secret-{name}"))
        .await
        .unwrap();
}

/// A sister that answers every call with `status`.
async fn spawn_answering(status: StatusCode) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(move || async move { (status, "{}") });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn every_push_to_a_sister_is_logged_whatever_becomes_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "willing", &spawn_answering(StatusCode::OK).await).await;
    make_sister(&state, "refusing", &spawn_answering(StatusCode::BAD_REQUEST).await).await;
    make_sister(&state, "keyless", "http://127.0.0.1:1").await;
    access::purge_peer_credentials(state.backend.as_ref(), &state.cipher, "keyless", &mut 0)
        .await
        .unwrap();
    link(&state, "acme", "https://acme.example").await;

    let (log, _guard) = Log::capture();
    peer::ban(
        state.backend.as_ref(),
        &state.cipher,
        "acme",
        "spam",
        "admin",
        AllowInsecure,
    )
    .await
    .unwrap();

    log.assert_line(&["INFO", "sister=willing", "peer=acme", "action=Ban"]);
    log.assert_line(&["WARN", "sister=refusing", "peer=acme", "400"]);
    log.assert_line(&["WARN", "sister=keyless", "peer=acme"]);
}

async fn push(state: &Arc<FederationState>, secret: &str, peer_name: &str) -> StatusCode {
    let event = serde_json::json!({
        "peer_name": peer_name, "git_base_url": "https://acme.example",
        "action": "ban", "reason": "abuse", "banned_by": "bob", "banned_at": null
    });
    let req = Request::post("/_federation/sister/ban-event")
        .header("authorization", format!("Bearer {secret}"))
        .body(Body::from(serde_json::to_vec(&event).unwrap()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await.status
}

#[tokio::test]
async fn what_a_sister_sends_and_is_not_applied_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis", "http://127.0.0.1:1").await;
    make_sister(&state, "other-sis", "http://127.0.0.1:1").await;
    link(&state, "acme", "https://acme.example").await;
    assert_eq!(push(&state, "secret-sis", "acme").await, StatusCode::OK);
    peer::unban(state.backend.as_ref(), &state.cipher, "acme", AllowInsecure)
        .await
        .unwrap();

    let (log, _guard) = Log::capture();
    assert_eq!(push(&state, "secret-sis", "acme").await, StatusCode::OK);
    assert_eq!(push(&state, "secret-sis", "other-sis").await, StatusCode::BAD_REQUEST);
    assert_eq!(push(&state, "secret-wrong", "acme").await, StatusCode::UNAUTHORIZED);

    log.assert_line(&["INFO", "sister=sis", "peer=acme", "ignored"]);
    log.assert_line(&["WARN", "sister=sis", "peer=other-sis", "refused"]);
    log.assert_line(&["INFO", "unknown sister credential"]);
}
