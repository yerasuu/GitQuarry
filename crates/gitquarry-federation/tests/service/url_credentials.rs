//! A peer linked before credentials in its URL were refused still has them
//! in the bucket, and a refused URL may carry them too: neither an error,
//! which ends up in the log, nor an answer repeats them (CWE-532), and such a
//! peer is refused until it is linked again without them (CWE-522).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::gossip::GossipTable;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::{self, AllowInsecure, SecureOnly};
use gitquarry_federation::validate::{require_secure_transport, validate_git_base_url, validate_web_base_url};
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain, instance_client};
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const PASSWORD: &str = "hunter2";

fn peer(url: &str) -> Peer {
    Peer {
        name: "acme".to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        access_level: PeerAccessLevel::Full,
        link_id: "link-1".to_string(),
        ..Default::default()
    }
}

async fn state_with(root: &std::path::Path, transport: PeerTransport, peer: &Peer) -> Arc<FederationState> {
    let state = Arc::new(FederationState {
        peer_transport: transport,
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    });
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, peer, None)
        .await
        .unwrap();
    state
}

async fn get(state: &Arc<FederationState>, path: &str) -> (StatusCode, String) {
    let req = Request::get(path)
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-user-uid", "alice-uid")
        .body(Body::empty())
        .unwrap();
    let page = send(&router(Arc::clone(state)), req).await;
    (page.status, page.body)
}

#[test]
fn a_refused_url_is_not_repeated_with_its_credentials() {
    for url in [
        "http://user:hunter2@peer.example",
        "ftp://user:hunter2@peer.example",
        "https://user:hunter2@peer.example:99999",
        "https://user:hunter2@peer.example/a b",
        "user:hunter2@peer.example",
        "https:// user:hunter2@peer.example",
    ] {
        for refused in [
            validate_web_base_url(url, SecureOnly),
            validate_git_base_url(url, SecureOnly),
        ] {
            let err = format!("{:#}", refused.unwrap_err());
            assert!(!err.contains(PASSWORD), "{url}: {err}");
        }
    }
    let err = require_secure_transport("http://user:hunter2@peer.example", SecureOnly).unwrap_err();
    assert!(!err.to_string().contains(PASSWORD), "{err}");
    assert!(err.to_string().contains("peer.example"), "{err}");
}

#[tokio::test]
async fn a_failed_call_to_a_peer_does_not_name_its_credentials() {
    let redirecting = axum::Router::new().fallback(|| async {
        (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "http://user:hunter2@elsewhere.example/")],
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirects = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, redirecting).await.unwrap() });

    for (url, transport) in [
        ("http://user:hunter2@127.0.0.1:1", AllowInsecure),
        ("http://user:hunter2@127.0.0.1:99999", AllowInsecure),
        ("https://user:hunter2@127.0.0.1:1", SecureOnly),
        ("https://user:hunter2@127.0.0.1:99999", SecureOnly),
        ("http://user:hunter2@127.0.0.1:1", SecureOnly),
        (redirects.as_str(), AllowInsecure),
    ] {
        let err = format!(
            "{:#}",
            instance_client::verify_instance(url, transport).await.unwrap_err()
        );
        assert!(!err.contains(PASSWORD), "{url}: {err}");
    }
    for url in [
        "https://user:hunter2@127.0.0.1:1",
        "https://user:hunter2@127.0.0.1:99999",
    ] {
        let err = instance_client::check_git_base_url(url, SecureOnly).await.unwrap_err();
        assert!(!format!("{err:#}").contains(PASSWORD), "{url}: {err:#}");
    }
}

#[tokio::test]
async fn a_refused_credential_lookup_does_not_name_the_peer_url() {
    let dir = tempfile::tempdir().unwrap();
    let peer = peer("http://user:hunter2@peer.example");
    let state = state_with(dir.path(), SecureOnly, &peer).await;
    let uid = Uid::from("alice-uid".to_string());
    access::set_peer_credential(state.backend.as_ref(), &state.cipher, &uid, &peer, "secret", "")
        .await
        .unwrap();

    let (status, body) = get(&state, "/_internal-out/credential/acme").await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, "the peer uses http:// and insecure peers are not allowed");
}

#[tokio::test]
async fn a_listing_of_peers_leaves_out_their_credentials() {
    for banned in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let peer = Peer {
            banned,
            ..peer("http://user:hunter2@peer.example")
        };
        let state = state_with(dir.path(), SecureOnly, &peer).await;
        let paths: &[&str] = if banned {
            &["/_api/banned-peers", "/_peers"]
        } else {
            &["/_internal-out/peers", "/_peers"]
        };
        for path in paths {
            let (status, body) = get(&state, path).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            assert!(body.contains("peer.example"), "{path}: {body}");
            assert!(!body.contains(PASSWORD), "{path}: {body}");
        }
    }
}

#[test]
fn gossip_never_relays_a_linked_peers_credentials() {
    let table = GossipTable::default();
    table.report("acme", "https://peer.example", "https://peer.example", None);
    table.align_with_peers(&[peer("https://user:hunter2@peer.example")]);
    assert!(table.relay().is_empty(), "{:?}", table.relay());
}

/// Nobody else refuses it in a lab, where any address and `http://` are fine.
#[tokio::test]
async fn a_peer_with_credentials_in_its_url_is_never_dialed() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let app = axum::Router::new().fallback(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        async {
            (
                [("content-type", "application/json")],
                r#"{"name":"x","version":"1","total_bans_issued":0}"#,
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    for userinfo in ["user:hunter2", "hunter2"] {
        let url = format!("http://{userinfo}@{addr}");
        let err = instance_client::verify_instance(&url, AllowInsecure).await.unwrap_err();
        assert!(err.to_string().contains("credentials"), "{err:#}");
        assert!(!format!("{err:#}").contains(PASSWORD), "{err:#}");
        assert!(instance_client::check_git_base_url(&url, AllowInsecure).await.is_err());
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    instance_client::verify_instance(&format!("http://{addr}"), AllowInsecure)
        .await
        .unwrap();
    instance_client::check_git_base_url("ssh://git@127.0.0.1:2222", AllowInsecure)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_viewers_credential_is_not_handed_out_for_a_peer_with_credentials_in_its_url() {
    let dir = tempfile::tempdir().unwrap();
    let peer = peer("https://user:hunter2@peer.example");
    let state = state_with(dir.path(), SecureOnly, &peer).await;
    let uid = Uid::from("alice-uid".to_string());
    access::set_peer_credential(state.backend.as_ref(), &state.cipher, &uid, &peer, "secret", "")
        .await
        .unwrap();

    let (status, body) = get(&state, "/_internal-out/credential/acme").await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, "the peer's URL has credentials in it, which is not allowed");
}

/// Core refuses the git URL alone, so credentials in either one count.
#[tokio::test]
async fn a_peer_with_credentials_in_a_url_is_marked_and_can_be_deleted() {
    let clean = "https://peer.example";
    let secret = "https://user:hunter2@peer.example";
    for (web, git) in [(secret, clean), (clean, secret)] {
        let dir = tempfile::tempdir().unwrap();
        let peer = Peer {
            git_base_url: git.to_string(),
            ..peer(web)
        };
        let state = state_with(dir.path(), SecureOnly, &peer).await;

        let (_, page) = get(&state, "/_peers").await;
        assert!(page.contains("link it again without them"), "{web} {git}: {page}");
        assert!(!page.contains(PASSWORD), "{page}");

        domain::peer::delete(state.backend.as_ref(), &state.cipher, "acme")
            .await
            .unwrap();
        assert!(
            access::get_peer(state.backend.as_ref(), &state.cipher, "acme")
                .await
                .unwrap()
                .is_none()
        );
    }
}
