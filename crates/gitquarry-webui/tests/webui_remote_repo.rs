//! `/_remote/{peer}/{repo}`, the browse view over a peer's repo: who can
//! make this server fetch from a peer, and what (FED-M-002, FED-M-003).
//! Every peer here counts the requests it receives, so "never fetched" is
//! checked on the wire.

use axum::http::StatusCode;
use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::peer_guard::PeerTransport;
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_test_support::{Session, Work, ctx, user};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap()
    });
    format!("http://{addr}")
}

/// Another instance serving a public `acme/demo` with one commit over git
/// smart-HTTP, counting every request that reaches it.
async fn git_peer(root: &Path) -> (String, Arc<AtomicUsize>) {
    let peer = Arc::new(ctx(root));
    let resolved = peer.create_repo("acme/demo").await.unwrap().unwrap();
    let config = RepoConfig {
        uid: resolved.uid.clone(),
        full_name: "acme/demo".to_string(),
        visibility: Visibility::Public,
        ..Default::default()
    };
    gitquarry_core::storage::settings::put_repo_config(
        peer.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        None,
        &peer.cipher,
    )
    .await
    .unwrap();
    gitquarry_core::storage::settings::set_visible_index(peer.backend().as_ref(), &peer.cipher, &resolved.uid, true)
        .await;
    let work = Work::new().await;
    work.commit(&[("README.md", "hello from b\n")], "init from b").await;
    work.push(&resolved, "refs/heads/main").await;

    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = gitquarry_webui::webui::router(peer).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            counter.fetch_add(1, Ordering::SeqCst);
            next.run(request)
        },
    ));
    (serve(app).await, hits)
}

/// A federation process that knows one peer, `instance-b`, at `git_base_url`,
/// listing `acme/demo` as its only public repo.
async fn federation_knowing(git_base_url: String) -> String {
    let peer = serde_json::json!({
        "web_base_url": git_base_url,
        "git_base_url": git_base_url,
        "banned": false,
    });
    let listing = serde_json::json!([{
        "peer_name": "instance-b",
        "repos": [{"name": "acme/demo", "description": null, "default_branch": "main"}],
    }]);
    serve(
        axum::Router::new()
            .route(
                "/_internal-out/peer/instance-b",
                axum::routing::get(move || async move { axum::Json(peer) }),
            )
            .route(
                "/_internal-out/peer-repos",
                axum::routing::get(move || async move { axum::Json(listing) }),
            ),
    )
    .await
}

async fn instance(root: &Path, federation: String) -> (Arc<AppContext>, axum::Router) {
    let ctx = Arc::new(AppContext {
        federation: Some(FederationLink {
            base_url: federation,
            internal_token: "unused".to_string(),
            http: gitquarry_wire::ipc::loopback_client().unwrap(),
            peer_transport: PeerTransport::AllowInsecure,
        }),
        ..ctx(root)
    });
    user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    (ctx, app)
}

#[tokio::test]
async fn an_anonymous_visit_never_makes_this_server_fetch() {
    let dir_b = tempfile::tempdir().unwrap();
    let (git_base_url, hits) = git_peer(dir_b.path()).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (ctx, app) = instance(dir_a.path(), federation_knowing(git_base_url).await).await;

    let page = Session::get_as(&app, "/_remote/instance-b/acme/demo", None).await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(page.location().starts_with("/_login?return_to="), "{}", page.location());
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the peer was fetched from");
    assert!(!ctx.mirrors_root.join("_remote/instance-b").exists());
}

#[tokio::test]
async fn a_repo_the_peer_does_not_list_is_never_fetched_even_logged_in() {
    let dir_b = tempfile::tempdir().unwrap();
    let (git_base_url, hits) = git_peer(dir_b.path()).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (ctx, app) = instance(dir_a.path(), federation_knowing(git_base_url).await).await;
    let alice = Session::login(&app, "alice").await;

    for name in ["acme/other", "aaaa1", "acme/demo/extra"] {
        let page = alice.get(&app, &format!("/_remote/instance-b/{name}")).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{name}: {}", page.body);
    }

    assert_eq!(hits.load(Ordering::SeqCst), 0, "the peer was fetched from");
    assert!(!ctx.mirrors_root.join("_remote/instance-b").exists());
}

#[tokio::test]
async fn a_logged_in_visit_mirrors_a_listed_repo_that_anonymous_visits_then_read_as_is() {
    let dir_b = tempfile::tempdir().unwrap();
    let (git_base_url, hits) = git_peer(dir_b.path()).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (_ctx, app) = instance(dir_a.path(), federation_knowing(git_base_url).await).await;
    let alice = Session::login(&app, "alice").await;

    let page = alice.get(&app, "/_remote/instance-b/acme/demo").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("init from b"), "{}", page.body);
    let after_first = hits.load(Ordering::SeqCst);
    assert!(after_first > 0);

    // A second visit right after doesn't fetch again, logged in or not.
    let again = alice.get(&app, "/_remote/instance-b/acme/demo").await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let anonymous = Session::get_as(&app, "/_remote/instance-b/acme/demo?view=log", None).await;
    assert_eq!(anonymous.status, StatusCode::OK, "{}", anonymous.body);
    assert!(anonymous.body.contains("init from b"), "{}", anonymous.body);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        after_first,
        "the peer was fetched from again"
    );
}
