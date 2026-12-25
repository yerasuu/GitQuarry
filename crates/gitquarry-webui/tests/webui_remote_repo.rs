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
use std::time::{Duration, SystemTime};
use tokio::sync::watch;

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
    let (url, hits, _) = stallable_peer(root).await;
    (url, hits)
}

/// [`git_peer`], plus the part of a path whose requests it leaves unanswered
/// for as long as the sender holds one.
async fn stallable_peer(root: &Path) -> (String, Arc<AtomicUsize>, watch::Sender<Option<&'static str>>) {
    let peer = Arc::new(ctx(root));
    let resolved = peer.create_repo("acme/demo").await.unwrap().unwrap();
    let config = RepoConfig {
        uid: resolved.uid.clone(),
        full_name: "acme/demo".to_string(),
        visibility: Visibility::Public,
        ..Default::default()
    };
    let _ = gitquarry_core::storage::settings::put_repo_config(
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
    let (stall, stalled) = watch::channel(None);
    let app = gitquarry_webui::webui::router(peer).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut stalled = stalled.clone();
            async move {
                let path = request.uri().path().to_string();
                let _ = stalled
                    .wait_for(|part| part.is_none_or(|part| !path.contains(part)))
                    .await;
                next.run(request).await
            }
        },
    ));
    (serve(app).await, hits, stall)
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

const DEMO: &str = "/_remote/instance-b/acme/demo";
const DEMO_MIRROR: &str = "_remote/instance-b/acme/demo";

/// Far over what a page takes, under every timeout of a request to a peer.
const NOT_BLOCKED: Duration = Duration::from_secs(8);

/// Makes the next logged-in visit refresh the mirror.
fn age_last_fetch(ctx: &AppContext) {
    std::fs::File::options()
        .write(true)
        .open(ctx.mirrors_root.join(DEMO_MIRROR).join("gitquarry-peer-fetched"))
        .unwrap()
        .set_modified(SystemTime::now() - 2 * gitquarry_core::mirror::peer::PEER_REFETCH_INTERVAL)
        .unwrap();
}

async fn wait_for_a_request_after(hits: &AtomicUsize, seen: usize) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while hits.load(Ordering::SeqCst) == seen {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the peer got no request");
}

#[tokio::test]
async fn reads_of_a_mirror_do_not_wait_for_one_another_but_a_refresh_waits_for_them() {
    let dir_b = tempfile::tempdir().unwrap();
    let (git_base_url, hits) = git_peer(dir_b.path()).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (ctx, app) = instance(dir_a.path(), federation_knowing(git_base_url).await).await;
    let alice = Session::login(&app, "alice").await;
    assert_eq!(alice.get(&app, DEMO).await.status, StatusCode::OK);

    let slow_read = ctx
        .open_existing_remote_mirror("instance-b", "acme/demo")
        .await
        .unwrap();
    assert!(slow_read.is_some());
    let log = format!("{DEMO}?view=log");
    let (anonymous, logged_in, search) = tokio::time::timeout(NOT_BLOCKED, async {
        tokio::join!(
            Session::get_as(&app, &log, None),
            alice.get(&app, DEMO),
            Session::get_as(&app, "/_search?q=README", None),
        )
    })
    .await
    .expect("a read waited for another one");
    for page in [&anonymous, &logged_in] {
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(page.body.contains("init from b"), "{}", page.body);
    }
    assert!(search.body.contains("README.md"), "{}", search.body);

    age_last_fetch(&ctx);
    let before = hits.load(Ordering::SeqCst);
    let refresh = alice.get(&app, DEMO);
    tokio::pin!(refresh);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut refresh)
            .await
            .is_err(),
        "a refresh ran under a read"
    );
    assert_eq!(hits.load(Ordering::SeqCst), before, "a refresh ran under a read");
    drop(slow_read);
    assert_eq!(refresh.await.status, StatusCode::OK);
    assert!(hits.load(Ordering::SeqCst) > before);
}

#[tokio::test]
async fn a_read_waits_for_the_refresh_under_way() {
    let dir_b = tempfile::tempdir().unwrap();
    let (git_base_url, hits, stall) = stallable_peer(dir_b.path()).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (ctx, app) = instance(dir_a.path(), federation_knowing(git_base_url).await).await;
    let alice = Session::login(&app, "alice").await;
    assert_eq!(alice.get(&app, DEMO).await.status, StatusCode::OK);

    age_last_fetch(&ctx);
    stall.send_replace(Some("/info/refs"));
    let before = hits.load(Ordering::SeqCst);
    let visits = async {
        tokio::join!(alice.get(&app, DEMO), async {
            wait_for_a_request_after(&hits, before).await;
            let read = Session::get_as(&app, DEMO, None);
            tokio::pin!(read);
            let early = tokio::time::timeout(Duration::from_millis(500), &mut read).await;
            assert!(early.is_err(), "a mirror was read during its refresh");
            stall.send_replace(None);
            read.await
        })
    };
    let (refresh, read) = tokio::time::timeout(Duration::from_secs(60), visits).await.unwrap();

    assert_eq!(refresh.status, StatusCode::OK, "{}", refresh.body);
    assert_eq!(read.status, StatusCode::OK, "{}", read.body);
    assert!(read.body.contains("init from b"), "{}", read.body);
}

#[tokio::test]
async fn a_peer_slow_to_list_its_merge_requests_does_not_hold_up_a_refresh_or_a_read() {
    let dir_b = tempfile::tempdir().unwrap();
    let (git_base_url, hits, stall) = stallable_peer(dir_b.path()).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (ctx, app) = instance(dir_a.path(), federation_knowing(git_base_url).await).await;
    let alice = Session::login(&app, "alice").await;
    assert_eq!(alice.get(&app, DEMO).await.status, StatusCode::OK);

    stall.send_replace(Some("/_api/pulls"));
    let before = hits.load(Ordering::SeqCst);
    let merges = format!("{DEMO}?view=merges");
    let others = async {
        wait_for_a_request_after(&hits, before).await;
        age_last_fetch(&ctx);
        tokio::join!(alice.get(&app, DEMO), Session::get_as(&app, DEMO, None))
    };
    let (refresh, read) = tokio::select! {
        biased;
        pages = others => pages,
        _ = alice.get(&app, &merges) => panic!("the pages waited for the merge requests"),
    };

    assert_eq!(refresh.status, StatusCode::OK, "{}", refresh.body);
    assert_eq!(read.status, StatusCode::OK, "{}", read.body);
}
