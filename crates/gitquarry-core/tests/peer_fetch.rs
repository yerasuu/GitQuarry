//! What one `git fetch` against a peer may cost this server (FED-M-007,
//! FED-M-008): bounded in time and in the size of the pack it writes, and
//! leaving nothing half-written behind, against real sockets.

use gitquarry_core::git::{PeerFetchLimits, fetch_remote_url};
use gitquarry_core::peer_guard::{PeerTransport, check};
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_test_support::{Work, ctx, git};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Held by every test that keeps a peer hanging: the fetch slots are shared by
/// the whole process, so two of these at once would starve each other.
static HANGING_PEERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Another instance serving a public `acme/demo` whose one commit holds
/// `bytes` of data that doesn't compress, over git smart-HTTP.
async fn git_peer(root: &Path, bytes: usize) -> String {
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
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let noise: String = (0..bytes)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(b'!' + (state % 90) as u8)
        })
        .collect();
    let work = Work::new().await;
    work.commit(&[("noise.txt", noise.as_str())], "init").await;
    work.push(&resolved, "refs/heads/main").await;

    let app = axum::Router::new()
        .fallback(|| async { axum::http::StatusCode::NOT_FOUND })
        .layer(axum::middleware::from_fn_with_state(
            peer,
            gitquarry_core::git::http::middleware,
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap()
    });
    format!("http://{addr}/acme/demo")
}

async fn bare(root: &Path) -> std::path::PathBuf {
    let path = root.join("mirror.git");
    std::fs::create_dir_all(&path).unwrap();
    git(&path, &["init", "--bare", "-q"]).await;
    path
}

fn leftovers(bare: &Path) -> Vec<String> {
    std::fs::read_dir(bare.join("objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("tmp_"))
        .collect()
}

#[tokio::test]
async fn a_pack_over_the_cap_is_refused_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let url = git_peer(&dir.path().join("peer"), 400 * 1024).await;
    let mirror = bare(dir.path()).await;
    let peer = check(&url, PeerTransport::AllowInsecure).await.unwrap();

    let limits = PeerFetchLimits {
        max_pack_bytes: 64 * 1024,
        ..PeerFetchLimits::default()
    };
    let err = fetch_remote_url(&mirror, &peer, &limits).await.unwrap_err();

    assert!(format!("{err:#}").contains("65536"), "{err:#}");
    assert_eq!(git(&mirror, &["for-each-ref"]).await, "");
    assert_eq!(leftovers(&mirror), Vec::<String>::new());

    // The same fetch under the default cap goes through, so the refusal
    // above is the cap and not a peer that can't be fetched at all.
    fetch_remote_url(&mirror, &peer, &PeerFetchLimits::default())
        .await
        .unwrap();
    assert!(git(&mirror, &["for-each-ref"]).await.contains("refs/heads/main"));
}

/// A peer that accepts the connection and never answers.
async fn silent_peer() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    addr
}

/// Command lines, arguments joined by spaces, of every live process that
/// names `needle`. A zombie's is empty, so it doesn't count.
fn command_lines_with(needle: &str) -> Vec<String> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| std::fs::read(entry.ok()?.path().join("cmdline")).ok())
        .map(|raw| String::from_utf8_lossy(&raw).replace('\0', " "))
        .filter(|line| line.contains(needle))
        .collect()
}

/// Polls `command_lines_with(needle)` until `done` accepts it, for 10s.
async fn wait_for_processes(needle: &str, done: impl Fn(&[String]) -> bool) -> Vec<String> {
    let started = Instant::now();
    loop {
        let lines = command_lines_with(needle);
        if done(&lines) || started.elapsed() > Duration::from_secs(10) {
            return lines;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `git-remote-http` is a grandchild of this process, so killing git alone
/// leaves it connected to the peer.
#[tokio::test]
async fn an_abandoned_view_of_a_silent_peer_leaves_no_git_process_running() {
    let _turn = HANGING_PEERS.lock().await;
    let addr = silent_peer().await.to_string();
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let base = format!("http://{addr}");
    let view = tokio::spawn(async move { ctx.open_remote_mirror_at("silent", &base, "acme/demo").await.is_ok() });
    let helper = |lines: &[String]| lines.iter().any(|line| line.contains("remote-http"));
    let running = wait_for_processes(&addr, helper).await;
    assert!(helper(&running), "git never dialed the peer: {running:?}");

    view.abort();

    let left = wait_for_processes(&addr, |lines| lines.is_empty()).await;
    assert_eq!(left, Vec::<String>::new());
}

/// `git ls-remote` runs before the first fetch of a repo and had no bound
/// but the 600s timeout. Read off git's own command line, because waiting for
/// the bound itself takes a minute.
#[tokio::test]
async fn listing_a_peers_refs_gives_up_on_a_stalled_connection() {
    let addr = silent_peer().await.to_string();
    let url = format!("http://{addr}/acme/demo");
    let peer = check(&url, PeerTransport::AllowInsecure).await.unwrap();
    let listing = tokio::spawn(async move { gitquarry_core::git::remote_object_format(&peer).await.is_ok() });

    let listed = |lines: &[String]| lines.iter().any(|line| line.contains("ls-remote"));
    let lines = wait_for_processes(&addr, listed).await;
    listing.abort();

    let line = lines
        .iter()
        .find(|line| line.contains("ls-remote"))
        .expect("no ls-remote ran");
    assert!(line.contains("http.lowSpeedLimit=1000"), "{line}");
    assert!(line.contains("http.lowSpeedTime=60"), "{line}");
}

/// The same bound for an `ssh://` peer, which has no `lowSpeedLimit`.
#[tokio::test]
async fn an_ssh_peer_that_goes_quiet_is_given_up_on() {
    let addr = silent_peer().await;
    let url = format!("ssh://git@{addr}/acme/demo");
    let peer = check(&url, PeerTransport::AllowInsecure).await.unwrap();
    let listing = tokio::spawn(async move { gitquarry_core::git::remote_object_format(&peer).await.is_ok() });

    let port = format!("-p {}", addr.port());
    let dialed = |lines: &[String]| lines.iter().any(|line| line.starts_with("ssh "));
    let lines = wait_for_processes(&port, dialed).await;
    listing.abort();

    let line = lines.iter().find(|line| line.starts_with("ssh ")).expect("no ssh ran");
    assert!(line.contains("ConnectTimeout=60"), "{line}");
    assert!(line.contains("ServerAliveInterval=15"), "{line}");
    assert!(line.contains("ServerAliveCountMax=4"), "{line}");
}

/// More views of silent peers than there are fetch slots in the whole
/// process must still leave room for the other peers.
#[tokio::test]
async fn two_silent_peers_do_not_take_the_fetch_slots_of_the_others() {
    let _turn = HANGING_PEERS.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let good = git_peer(&dir.path().join("peer"), 1024).await;
    let good = good.strip_suffix("/acme/demo").unwrap();
    let addrs = [silent_peer().await.to_string(), silent_peer().await.to_string()];
    let ctx = Arc::new(gitquarry_test_support::lab_peers(&dir.path().join("here")));
    let views: Vec<_> = (0..12)
        .map(|n| {
            let (ctx, base) = (Arc::clone(&ctx), format!("http://{}", addrs[n % 2]));
            tokio::spawn(async move {
                let (peer, name) = (format!("silent-{}", n % 2), format!("acme/r{n}"));
                ctx.open_remote_mirror_at(&peer, &base, &name).await.is_ok()
            })
        })
        .collect();
    let dialing = |lines: &[String]| lines.iter().any(|line| line.contains("remote-http"));
    for addr in &addrs {
        assert!(dialing(&wait_for_processes(addr, dialing).await));
    }
    // Long enough for every view to have asked for its slot.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let fetched = tokio::time::timeout(
        Duration::from_secs(15),
        ctx.open_remote_mirror_at("good", good, "acme/demo"),
    )
    .await;
    for view in &views {
        view.abort();
    }

    assert!(fetched.expect("the fetch waited for the silent peers").is_ok());
}

#[tokio::test]
async fn a_peer_that_never_answers_is_given_up_on_at_the_timeout() {
    let addr = silent_peer().await;
    let dir = tempfile::tempdir().unwrap();
    let mirror = bare(dir.path()).await;
    let peer = check(&format!("http://{addr}/acme/demo"), PeerTransport::AllowInsecure)
        .await
        .unwrap();

    let limits = PeerFetchLimits {
        timeout: Duration::from_secs(2),
        ..PeerFetchLimits::default()
    };
    let started = Instant::now();
    let err = fetch_remote_url(&mirror, &peer, &limits).await.unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(format!("{err:#}").contains("2s"), "{err:#}");
    let left = wait_for_processes(&addr.to_string(), |lines| lines.is_empty()).await;
    assert_eq!(left, Vec::<String>::new());
}

/// A peer that answers every request with a 404, counting them.
async fn missing_peer() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = axum::Router::new().fallback(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { axum::http::StatusCode::NOT_FOUND }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), hits)
}

#[tokio::test]
async fn a_name_the_peer_does_not_have_leaves_no_mirror_behind() {
    let (peer, hits) = missing_peer().await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::lab_peers(dir.path());

    for name in ["acme/aaaa1", "acme/aaaa2", "aaaa3"] {
        assert!(ctx.open_remote_mirror_at("instance-b", &peer, name).await.is_err());
        assert!(
            !ctx.mirrors_root.join("_remote/instance-b").join(name).exists(),
            "{name}"
        );
    }
    assert!(hits.load(std::sync::atomic::Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn a_peer_with_as_many_mirrors_as_allowed_gets_no_new_one() {
    let (peer, hits) = missing_peer().await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::lab_peers(dir.path());
    let max = gitquarry_core::mirror::peer::MAX_MIRRORS_PER_PEER;
    for n in 0..max {
        let mirror = ctx.mirrors_root.join(format!("_remote/instance-b/acme/r{n}"));
        std::fs::create_dir_all(&mirror).unwrap();
        std::fs::write(mirror.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    let err = ctx
        .open_remote_mirror_at("instance-b", &peer, "acme/one-more")
        .await
        .unwrap_err();

    assert!(err.to_string().contains(&max.to_string()), "{err:#}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(!ctx.mirrors_root.join("_remote/instance-b/acme/one-more").exists());
}
