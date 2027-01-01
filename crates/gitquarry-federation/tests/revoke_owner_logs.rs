//! Core audits the tokens it asked to revoke from the answer to its request. When
//! it stops waiting for that answer, the log is all that names them (#1232).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain};
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::subscriber::DefaultGuard;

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

impl Log {
    /// Collects this thread's events, which on a current-thread runtime is
    /// everything the test does.
    fn capture() -> (Self, DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    fn names(&self, uid: &Uid) -> bool {
        let is_revocation = |line: &str| line.contains(uid.as_str()) && line.contains("token revoked");
        self.text().lines().any(is_revocation)
    }
}

async fn tokens_of_alice(state: &FederationState) -> Vec<Uid> {
    let mut made = Vec::new();
    for _ in 0..3 {
        let repos = BTreeSet::from([Uid::new()]);
        let created = domain::token::create(
            state.backend.as_ref(),
            &state.cipher,
            &gitquarry_test_support::token_owner("alice"),
            "ci",
            repos,
            false,
            None,
        )
        .await;
        made.push(created.unwrap().unwrap().0.uid);
    }
    made
}

fn revoke_alice() -> Request<Body> {
    Request::post("/_internal-out/tokens/revoke-owner")
        .body(Body::from(r#"{"owner":"alice"}"#))
        .unwrap()
}

#[tokio::test]
async fn every_token_revoked_for_core_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let made = tokens_of_alice(&state).await;
    let (log, _guard) = Log::capture();

    let page = send(&router(state), revoke_alice()).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for uid in &made {
        assert!(log.names(uid), "{uid}: {}", log.text());
    }
    assert!(log.text().contains("alice"), "{}", log.text());
}

#[tokio::test]
async fn a_revocation_core_stopped_waiting_for_is_finished_and_logged() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let made = tokens_of_alice(&state).await;
    let (log, _guard) = Log::capture();
    let app = router(Arc::clone(&state));

    // What hyper does when the client hangs up: the handler is dropped where it waits.
    tokio::select! {
        biased;
        page = send(&app, revoke_alice()) => panic!("answered at once: {}", page.status),
        () = std::future::ready(()) => {}
    }

    let all_logged = async {
        while !made.iter().all(|uid| log.names(uid)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(20), all_logged).await;
    assert!(waited.is_ok(), "{}", log.text());
    for uid in &made {
        let left = access::get_token(state.backend.as_ref(), &state.cipher, uid.as_str()).await;
        assert!(left.unwrap().is_none(), "{uid}");
    }
}
