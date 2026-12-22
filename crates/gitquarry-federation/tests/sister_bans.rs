//! What a sister's ban list may do here: a ban lands by name even when the
//! URL it carries no longer passes today's rules.

use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister::{self, BanAction, BanEventWire, SisterBanEntry};
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_test_support::{backend, cipher};
use s3db::{Backend, Cipher};

async fn link(backend: &dyn Backend, cipher: &Cipher, name: &str, git_base_url: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: format!("https://{name}.example"),
        git_base_url: git_base_url.to_string(),
        ..Default::default()
    };
    access::put_peer(backend, cipher, &peer, None).await.unwrap();
}

fn ban(peer_name: &str, git_base_url: &str) -> BanEventWire {
    BanEventWire {
        peer_name: peer_name.to_string(),
        git_base_url: git_base_url.to_string(),
        action: BanAction::Ban,
        reason: Some("abuse".to_string()),
        banned_by: "bob".to_string(),
        banned_at: None,
    }
}

async fn is_banned(backend: &dyn Backend, cipher: &Cipher, name: &str) -> bool {
    access::get_peer(backend, cipher, name)
        .await
        .unwrap()
        .is_some_and(|p| p.banned)
}

/// A sister at `http://127.0.0.1:<port>` whose `/_federation/sister/bans`
/// always answers `bans`, stored here as a confirmed sister named `sis`.
async fn spawn_sister(backend: &dyn Backend, cipher: &Cipher, bans: Vec<SisterBanEntry>) -> Peer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let body = serde_json::to_vec(&bans).unwrap();
    let app = axum::Router::new().route(
        "/_federation/sister/bans",
        axum::routing::get(move || {
            let body = body.clone();
            async move { ([("content-type", "application/json")], body) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let peer = Peer {
        name: "sis".to_string(),
        web_base_url: url.clone(),
        git_base_url: url,
        ..Default::default()
    };
    access::put_peer(backend, cipher, &peer, None).await.unwrap();
    sister::request(backend, cipher, "sis").await.unwrap();
    sister::confirm_after_handshake(backend, cipher, "sis", "shared")
        .await
        .unwrap();
    access::get_peer(backend, cipher, "sis").await.unwrap().unwrap()
}

fn entry(peer_name: &str, git_base_url: &str) -> SisterBanEntry {
    SisterBanEntry {
        peer_name: peer_name.to_string(),
        git_base_url: git_base_url.to_string(),
        ban_reason: "abuse".to_string(),
        banned_by: "bob".to_string(),
        banned_at: None,
    }
}

#[tokio::test]
async fn a_sister_ban_lands_on_a_linked_peer_whose_stored_url_fails_todays_rules() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    // Linked before userinfo in a peer URL was refused.
    link(backend, &cipher, "legacy", "https://user@legacy.example").await;

    sister::apply_ban_event(backend, &cipher, "sis", &ban("legacy", "https://user@legacy.example"))
        .await
        .unwrap();

    assert!(is_banned(backend, &cipher, "legacy").await);
    let stored = access::get_peer(backend, &cipher, "legacy").await.unwrap().unwrap();
    assert_eq!(stored.git_base_url, "https://user@legacy.example");
}

#[tokio::test]
async fn a_sister_ban_for_an_unknown_name_with_a_bad_url_lands_as_a_stub_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();

    for (name, url) in [
        ("a", "https://user@a.example"),
        ("b", "--upload-pack=sh"),
        ("c", "file:///etc"),
    ] {
        sister::apply_ban_event(backend, &cipher, "sis", &ban(name, url))
            .await
            .unwrap();
        let stored = access::get_peer(backend, &cipher, name).await.unwrap().unwrap();
        assert!(stored.banned, "{name}");
        assert_eq!(stored.git_base_url, "", "{name}");
    }
}

#[tokio::test]
async fn reconcile_applies_a_ban_whose_url_fails_todays_rules() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    link(backend, &cipher, "legacy", "https://user@legacy.example").await;
    let sis = spawn_sister(backend, &cipher, vec![entry("legacy", "https://user@legacy.example")]).await;

    sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure)
        .await
        .unwrap();

    assert!(is_banned(backend, &cipher, "legacy").await);
}
