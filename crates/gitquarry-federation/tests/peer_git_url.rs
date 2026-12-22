//! A peer's `git_base_url` is what core runs `git fetch` against, so it is
//! held to the rules its web URL is (FED-C-015, FED-G-009): no internal
//! address unless insecure peers are allowed, and, for a peer only gossip
//! vouches for, the host its web URL is on.

use axum::http::header;
use axum::routing::get;
use gitquarry_federation::domain;
use gitquarry_federation::entities::PeerAccessLevel;
use gitquarry_federation::validate::PeerTransport::{self, AllowInsecure, SecureOnly};
use gitquarry_test_support::federation_state;

/// Answers `/_api/instance` like any gitquarry would.
async fn spawn_instance() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/_api/instance",
        get(|| async {
            (
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"name":"acme","version":"1"}"#,
            )
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn add(web: &str, git: &str, auto_linked: bool, transport: PeerTransport) -> anyhow::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let level = if auto_linked {
        PeerAccessLevel::BrowseOnly
    } else {
        PeerAccessLevel::Full
    };
    domain::peer::add(
        state.backend.as_ref(),
        &state.cipher,
        "acme",
        web,
        git,
        level,
        auto_linked,
        transport,
    )
    .await
    .map(|_| ())
}

#[tokio::test]
async fn an_internal_git_url_is_refused_before_the_peer_is_dialed() {
    for (git, address) in [
        ("https://10.1.2.3", "10.1.2.3"),
        ("ssh://git@10.1.2.3:2222", "10.1.2.3"),
        ("https://[::1]:8443", "::1"),
        ("ssh://169.254.169.254", "169.254.169.254"),
    ] {
        let err = add("https://127.0.0.1:1", git, false, SecureOnly).await.unwrap_err();
        assert!(err.to_string().contains(address), "{git}: {err:#}");
    }
}

#[tokio::test]
async fn a_gossiped_peer_keeps_its_git_url_on_its_own_host() {
    let web = spawn_instance().await;
    let err = add(&web, "https://elsewhere.example", true, AllowInsecure)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("elsewhere.example"), "{err:#}");
    add(&web, "ssh://git@127.0.0.1:2222", true, AllowInsecure)
        .await
        .unwrap();
    // An admin may link a peer whose git service lives on another host.
    add(&web, "https://elsewhere.example", false, AllowInsecure)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_dash_leading_ssh_host_is_never_stored() {
    let web = spawn_instance().await;
    assert!(
        add(&web, "ssh://-oProxyCommand=touch$IFS/tmp/pwn/x", false, AllowInsecure)
            .await
            .is_err()
    );
}
