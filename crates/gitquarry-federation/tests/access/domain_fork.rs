use gitquarry_federation::domain::fork::*;
use gitquarry_test_support::{backend, cipher};

use gitquarry_federation::access;
use gitquarry_federation::core_client::CoreClient;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::validate::PeerTransport;
use gitquarry_wire::Uid;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

#[tokio::test]
async fn request_fork_rejects_a_peer_that_isnt_linked() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let core = CoreClient::new("http://127.0.0.1:1/_internal".to_string(), "secret".to_string()).unwrap();
    let dest_uid = Uid::new();
    let err = request_fork(
        backend,
        &cipher,
        &core,
        PeerTransport::AllowInsecure,
        RequestFork {
            peer_name: "not-linked",
            source_repo_name: "acme/demo",
            dest_full_name: "alice/demo",
            dest_owner_kind: DestOwnerKind::User,
            dest_owner_uid: &dest_uid,
            description: None,
            acting_username: "alice",
            acting_uid: &dest_uid,
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no such linked peer"));
}

#[tokio::test]
async fn request_fork_rejects_a_browse_only_peer() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        linked_at: String::new(),
        access_level: PeerAccessLevel::BrowseOnly,
        banned: false,
        ban_reason: None,
        banned_at: None,
        banned_by: String::new(),
        ..Default::default()
    };
    let _ = access::put_peer(backend, &cipher, &peer, None).await.unwrap();

    let core = CoreClient::new("http://127.0.0.1:1/_internal".to_string(), "secret".to_string()).unwrap();
    let dest_uid = Uid::new();
    let err = request_fork(
        backend,
        &cipher,
        &core,
        PeerTransport::AllowInsecure,
        RequestFork {
            peer_name: "acme",
            source_repo_name: "acme/demo",
            dest_full_name: "alice/demo",
            dest_owner_kind: DestOwnerKind::User,
            dest_owner_uid: &dest_uid,
            description: None,
            acting_username: "alice",
            acting_uid: &dest_uid,
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("access level too low"));
}

#[tokio::test]
async fn request_fork_rejects_a_banned_peer_even_at_full_access_level() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        linked_at: String::new(),
        access_level: PeerAccessLevel::Full,
        banned: true,
        ban_reason: Some("spamming forks".to_string()),
        banned_at: None,
        banned_by: "alice".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(backend, &cipher, &peer, None).await.unwrap();

    let core = CoreClient::new("http://127.0.0.1:1/_internal".to_string(), "secret".to_string()).unwrap();
    let dest_uid = Uid::new();
    let err = request_fork(
        backend,
        &cipher,
        &core,
        PeerTransport::AllowInsecure,
        RequestFork {
            peer_name: "acme",
            source_repo_name: "acme/demo",
            dest_full_name: "alice/demo",
            dest_owner_kind: DestOwnerKind::User,
            dest_owner_uid: &dest_uid,
            description: None,
            acting_username: "alice",
            acting_uid: &dest_uid,
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("is banned"));
    assert!(err.to_string().contains("spamming forks"));
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// The fork of `source` from a peer that lists only `acme/demo`, and how
/// many forks core was asked for.
async fn fork_from_a_peer_listing_demo(source: &str) -> (anyhow::Result<bool>, u32) {
    let peer_url = serve(axum::Router::new().route(
        "/_api/repos",
        axum::routing::get(|| async { axum::Json(serde_json::json!([{ "name": "acme/demo", "description": null }])) }),
    ))
    .await;
    let asked = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&asked);
    let core_url = serve(axum::Router::new().route(
        "/_internal/repos/fork-from-remote",
        axum::routing::post(move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            axum::Json(serde_json::json!({ "ok": true, "repo_uid": "new-uid" }))
        }),
    ))
    .await;

    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: peer_url.clone(),
        git_base_url: peer_url,
        access_level: PeerAccessLevel::BrowseAndFork,
        ..Default::default()
    };
    let _ = access::put_peer(backend.as_ref(), &cipher, &peer, None).await.unwrap();
    let core = CoreClient::new(format!("{core_url}/_internal"), "secret".to_string()).unwrap();
    let dest_uid = Uid::new();
    let outcome = request_fork(
        backend.as_ref(),
        &cipher,
        &core,
        PeerTransport::AllowInsecure,
        RequestFork {
            peer_name: "acme",
            source_repo_name: source,
            dest_full_name: "alice/copy",
            dest_owner_kind: DestOwnerKind::User,
            dest_owner_uid: &dest_uid,
            description: None,
            acting_username: "alice",
            acting_uid: &dest_uid,
        },
    )
    .await;
    (outcome.map(|o| o.ok), asked.load(Ordering::SeqCst))
}

/// An unlisted repo answers a `git fetch` by name, so nothing past this
/// point would stop its content from becoming a public repo here.
#[tokio::test]
async fn a_repo_the_peer_does_not_list_is_never_forked() {
    let (outcome, asked) = fork_from_a_peer_listing_demo("acme/unlisted").await;
    assert!(outcome.unwrap_err().to_string().contains("lists no public repo"));
    assert_eq!(asked, 0, "core was asked to fork it");
}

#[tokio::test]
async fn a_repo_the_peer_lists_is_forked() {
    let (outcome, asked) = fork_from_a_peer_listing_demo("acme/demo").await;
    assert!(outcome.unwrap());
    assert_eq!(asked, 1);
}
