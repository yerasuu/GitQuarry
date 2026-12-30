//! What one `git fetch` against a peer may cost this server (FED-M-007,
//! FED-M-008): bounded in time and in the size of the pack it writes, and
//! leaving nothing half-written behind, against real sockets.

use gitquarry_core::app::AppContext;
use gitquarry_core::git::remote_output::RemoteFlood;
use gitquarry_core::git::{PeerFetchLimits, fetch_remote_url};
use gitquarry_core::peer_guard::{CheckedPeerUrl, PeerTransport, check};
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_test_support::{FLOOD_ERROR, Flood, ManyRefs, Work, ctx, flooding_remote, git, many_refs_remote};
use rustix::process::{Pid, Signal, kill_process};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Held by every test that keeps a peer hanging, or that opens a mirror for
/// long: the fetch slots are shared by the whole process, so two of these at
/// once would starve each other.
static HANGING_PEERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Another instance serving a public `acme/demo` whose one commit holds
/// `bytes` of data that doesn't compress, over git smart-HTTP.
async fn git_peer(root: &Path, bytes: usize) -> String {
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
    serve(root, &work).await
}

/// Another instance serving `work` as a public `acme/demo`.
async fn serve(root: &Path, work: &Work) -> String {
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

/// Waits until no task of `ctx` is running, a fetch without its visitor
/// included.
async fn wait_for_tasks(ctx: &AppContext) {
    let started = Instant::now();
    while ctx.shutdown.in_flight().tasks > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "still running: {}",
            ctx.shutdown.running_tasks()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `git-remote-http` is a grandchild of this process, so killing git alone
/// leaves it connected to the peer.
#[tokio::test]
async fn an_abandoned_view_of_a_silent_peer_holds_up_no_drain_and_leaves_no_git() {
    let _turn = HANGING_PEERS.lock().await;
    let addr = silent_peer().await.to_string();
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let base = format!("http://{addr}");
    let view = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { ctx.open_remote_mirror_at("silent", &base, "acme/demo").await.is_ok() }
    });
    let helper = |lines: &[String]| lines.iter().any(|line| line.contains("remote-http"));
    let running = wait_for_processes(&addr, helper).await;
    assert!(helper(&running), "git never dialed the peer: {running:?}");

    ctx.shutdown.begin_drain();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        helper(&command_lines_with(&addr)),
        "the drain cut a fetch somebody waits for"
    );
    view.abort();

    wait_for_tasks(&ctx).await;
    let left = wait_for_processes(&addr, |lines| lines.is_empty()).await;
    assert_eq!(left, Vec::<String>::new());
}

/// Each thread that indexes a pack may hold 96 MiB, and git starts more of them
/// the more processors there are, up to past the memory a fetch may use.
#[tokio::test]
async fn a_fetch_indexes_with_the_same_few_threads_on_every_machine() {
    let addr = silent_peer().await.to_string();
    let dir = tempfile::tempdir().unwrap();
    let mirror = bare(dir.path()).await;
    let peer = check(&format!("http://{addr}/acme/demo"), PeerTransport::AllowInsecure)
        .await
        .unwrap();
    let limits = PeerFetchLimits::default();
    let fetch = tokio::spawn(async move { fetch_remote_url(&mirror, &peer, &limits).await.is_ok() });

    let fetching = |lines: &[String]| lines.iter().any(|line| line.contains(" fetch "));
    let lines = wait_for_processes(&addr, fetching).await;
    fetch.abort();

    let line = lines
        .iter()
        .find(|line| line.contains(" fetch "))
        .expect("no fetch ran");
    assert!(line.contains("-c pack.threads=4 "), "{line}");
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
        counter.fetch_add(1, Ordering::SeqCst);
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
    assert!(hits.load(Ordering::SeqCst) > 0);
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
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(!ctx.mirrors_root.join("_remote/instance-b/acme/one-more").exists());
}

/// What [`link_to`] does to the peer's answer to the request for the pack.
#[derive(Clone)]
enum Link {
    /// Nothing comes for this long, then everything does.
    Prepares(Duration),
    /// The first 200 KiB come at once, the rest at this many bytes a second.
    Trickles(usize),
    /// As `Trickles` for 70 seconds, with each second's bytes on disk in this
    /// mirror before the next starts; then everything comes.
    Steady(usize, PathBuf),
}

/// A proxy in front of the peer at `url`. The slow part of the link runs on
/// tokio's paused clock, which jumps to the next timer whenever the runtime
/// is idle: minutes for the fetch under test, milliseconds for the suite.
async fn link_to(url: &str, link: Link) -> String {
    let upstream = url
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix("/acme/demo"))
        .unwrap()
        .to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let peer = tokio::net::TcpStream::connect(&upstream).await.unwrap();
            tokio::spawn(relay(client, peer, link.clone()));
        }
    });
    format!("http://{addr}/acme/demo")
}

async fn relay(client: tokio::net::TcpStream, peer: tokio::net::TcpStream, link: Link) {
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_peer, mut to_peer) = peer.into_split();
    let (asked, mut pack_asked) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let mut buf = vec![0; 64 * 1024];
        while let Ok(n @ 1..) = from_client.read(&mut buf).await {
            if buf[..n].windows(5).any(|window| window == b"want ") {
                asked.send_replace(true);
            }
            if to_peer.write_all(&buf[..n]).await.is_err() {
                return;
            }
        }
    });

    let mut buf = vec![0; 16 * 1024];
    while !*pack_asked.borrow_and_update() {
        let Ok(n @ 1..) = from_peer.read(&mut buf).await else {
            return;
        };
        if *pack_asked.borrow_and_update() {
            slow_part(&link, &buf[..n], &mut from_peer, &mut to_client).await;
        } else if to_client.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
    let _ = tokio::io::copy(&mut from_peer, &mut to_client).await;
}

/// Sends `first` and what follows it on `from` as `link` says, and returns
/// once the rest is to be passed on as it comes.
async fn slow_part(
    link: &Link,
    first: &[u8],
    from: &mut tokio::net::tcp::OwnedReadHalf,
    to: &mut tokio::net::tcp::OwnedWriteHalf,
) {
    let (rate, seconds, mirror) = match link {
        Link::Prepares(time) => {
            tokio::time::pause();
            tokio::time::sleep(*time).await;
            tokio::time::resume();
            let _ = to.write_all(first).await;
            return;
        }
        Link::Trickles(rate) => (*rate, usize::MAX, None),
        Link::Steady(rate, mirror) => (*rate, 70, Some(mirror.clone())),
    };
    let mut buf = vec![0; 200 * 1024 - first.len()];
    from.read_exact(&mut buf).await.unwrap();
    to.write_all(first).await.unwrap();
    to.write_all(&buf).await.unwrap();
    // The pack has to be on its way before the clock starts jumping.
    let mut sent = 200 * 1024;
    if let Some(mirror) = &mirror {
        wait_for_pack(mirror, sent).await;
    } else {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    tokio::time::pause();
    let mut buf = vec![0; rate];
    for _ in 0..seconds {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if from.read_exact(&mut buf).await.is_err() || to.write_all(&buf).await.is_err() {
            return;
        }
        sent += rate;
        if let Some(mirror) = &mirror {
            wait_for_pack(mirror, sent).await;
        }
    }
    tokio::time::resume();
}

fn partial_pack(bare: &Path) -> Option<u64> {
    std::fs::read_dir(bare.join("objects/pack"))
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("tmp_pack_"))
        .find_map(|entry| Some(entry.metadata().ok()?.len()))
}

/// Until all of `sent` but the last packet, which git only stores once it is
/// whole, is in `mirror`. Blocking, because the paused clock stands still
/// while a blocking task runs.
async fn wait_for_pack(mirror: &Path, sent: usize) {
    let mirror = mirror.to_path_buf();
    let wanted = sent.saturating_sub(100 * 1024) as u64;
    tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        while partial_pack(&mirror).is_none_or(|size| size < wanted) {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the pack never got to {wanted}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    })
    .await
    .unwrap();
}

/// Fetches from `url` into `mirror`, with the time it took on tokio's clock.
async fn timed_fetch(mirror: &Path, url: &str) -> (anyhow::Result<()>, Duration) {
    let peer = check(url, PeerTransport::AllowInsecure).await.unwrap();
    let started = tokio::time::Instant::now();
    let fetched = fetch_remote_url(mirror, &peer, &PeerFetchLimits::default()).await;
    (fetched, started.elapsed())
}

/// Above git's own `http.lowSpeedLimit`, so only the server can end it.
#[tokio::test]
async fn a_peer_that_trickles_its_pack_is_given_up_on_within_two_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let url = git_peer(&dir.path().join("peer"), 2 * 1024 * 1024).await;
    let url = link_to(&url, Link::Trickles(1100)).await;
    let mirror = bare(dir.path()).await;

    let (fetched, took) = timed_fetch(&mirror, &url).await;

    fetched.unwrap_err();
    assert!(took < Duration::from_secs(120), "{took:?}");
    assert_eq!(leftovers(&mirror), Vec::<String>::new());
    let addr = url.strip_prefix("http://").unwrap().split('/').next().unwrap();
    let left = wait_for_processes(addr, |lines| lines.is_empty()).await;
    assert_eq!(left, Vec::<String>::new());
}

#[tokio::test]
async fn a_peer_that_never_starts_its_pack_is_given_up_on_after_three_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let url = git_peer(&dir.path().join("peer"), 1024).await;
    let url = link_to(&url, Link::Prepares(Duration::from_secs(3600))).await;
    let mirror = bare(dir.path()).await;

    let (fetched, took) = timed_fetch(&mirror, &url).await;

    fetched.unwrap_err();
    assert!(took >= Duration::from_secs(180), "{took:?}");
    assert!(took < Duration::from_secs(200), "{took:?}");
}

#[tokio::test]
async fn a_peer_that_prepares_its_pack_for_a_while_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let url = git_peer(&dir.path().join("peer"), 1024).await;
    let url = link_to(&url, Link::Prepares(Duration::from_secs(150))).await;
    let mirror = bare(dir.path()).await;

    let (fetched, took) = timed_fetch(&mirror, &url).await;

    fetched.unwrap();
    assert!(took >= Duration::from_secs(150), "{took:?}");
}

#[tokio::test]
async fn a_slow_but_steady_peer_is_fetched_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let url = git_peer(&dir.path().join("peer"), 2 * 1024 * 1024).await;
    let mirror = bare(dir.path()).await;
    let url = link_to(&url, Link::Steady(20 * 1024, mirror.clone())).await;

    let (fetched, took) = timed_fetch(&mirror, &url).await;

    fetched.unwrap();
    assert!(took >= Duration::from_secs(70), "{took:?}");
}

/// Real time, during which the paused clock stands still.
async fn blocking_sleep(time: Duration) {
    tokio::task::spawn_blocking(move || std::thread::sleep(time))
        .await
        .unwrap();
}

/// How large the pack of `peer`'s repo gets while git still works on it: all
/// but the checksum at its end, which git writes last. Learned from a fetch of
/// its own into `scratch`.
async fn unfinished_pack_size(scratch: &Path, peer: &CheckedPeerUrl) -> u64 {
    let mirror = bare(scratch).await;
    fetch_remote_url(&mirror, peer, &PeerFetchLimits::default())
        .await
        .unwrap();
    let pack = std::fs::read_dir(mirror.join("objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "pack"))
        .unwrap();
    pack.metadata().unwrap().len() - 20
}

/// A git process stopped where it was, until dropped.
struct Frozen(Pid);

impl Drop for Frozen {
    fn drop(&mut self) {
        // It is gone if the fetch was killed meanwhile.
        kill_process(self.0, Signal::CONT).ok();
    }
}

/// The process that writes the pack in `mirror`.
fn pack_writer(mirror: &Path) -> Option<Pid> {
    let packs = mirror.join("objects/pack");
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let mut files = std::fs::read_dir(entry.path().join("fd")).ok()?;
            files
                .any(|file| {
                    file.and_then(|file| std::fs::read_link(file.path()))
                        .is_ok_and(|to| to.starts_with(&packs))
                })
                .then_some(pid)
        })
        .find_map(Pid::from_raw)
}

/// Clock ticks of processor time `pid` has used.
fn processor_time(pid: Pid) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero())).unwrap();
    // The name before the last `)` may hold spaces; user and system time are
    // the 12th and 13th fields after it.
    let (_, fields) = stat.rsplit_once(')').unwrap();
    fields
        .split_whitespace()
        .skip(11)
        .take(2)
        .map(|ticks| ticks.parse::<u64>().unwrap())
        .sum()
}

/// Stops git once all `size` bytes of the pack are in `mirror` and it has
/// started to index them. A pack that merely stops growing for a moment may be
/// one the network, or a busy machine, holds up. Blocking, so that the paused
/// clock can start from here.
async fn freeze_while_indexing(mirror: &Path, size: u64) -> Frozen {
    let mirror = mirror.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        while partial_pack(&mirror) != Some(size) {
            assert!(started.elapsed() < Duration::from_secs(60), "the pack never came whole");
            std::thread::sleep(Duration::from_millis(1));
        }
        let git = pack_writer(&mirror).expect("the pack was indexed too fast to tell");
        // git says that it resolves deltas before it works on the first one.
        // Counted in its own time, because a busy machine may not run it.
        let received = processor_time(git);
        while processor_time(git) < received + 3 {
            std::thread::sleep(Duration::from_millis(1));
        }
        kill_process(git, Signal::STOP).unwrap();
        Frozen(git)
    })
    .await
    .unwrap()
}

/// The pack stops growing once it is all here, and a large one then takes
/// this server minutes to index: that time is not the peer's.
#[tokio::test]
async fn indexing_a_received_pack_is_not_taken_for_a_stalled_peer() {
    let dir = tempfile::tempdir().unwrap();
    let work = Work::new().await;
    let mut text = "a line that compresses to nothing\n".repeat(512 * 1024);
    for n in 0..24 {
        text.push_str(&format!("revision {n}\n"));
        work.commit(&[("big.txt", text.as_str())], "grow").await;
    }
    let url = serve(&dir.path().join("peer"), &work).await;
    let mirror = bare(dir.path()).await;
    let peer = check(&url, PeerTransport::AllowInsecure).await.unwrap();
    let size = unfinished_pack_size(&dir.path().join("before"), &peer).await;
    let fetch = tokio::spawn({
        let mirror = mirror.clone();
        async move { fetch_remote_url(&mirror, &peer, &PeerFetchLimits::default()).await }
    });
    let git = freeze_while_indexing(&mirror, size).await;
    tokio::time::pause();
    // One look at the pack as it is now, then one after it hasn't grown for
    // longer than a peer may take.
    for wait in [2, 90] {
        tokio::time::advance(Duration::from_secs(wait)).await;
        blocking_sleep(Duration::from_millis(50)).await;
    }
    let still_indexing = partial_pack(&mirror);
    tokio::time::resume();
    drop(git);

    fetch.await.unwrap().unwrap();
    assert_eq!(still_indexing, Some(size), "the pack was indexed too fast to tell");
}

/// Otherwise a stalling peer takes its slot back as soon as it loses it, one
/// repo after another.
#[tokio::test]
async fn a_peer_that_stalled_is_left_alone_for_as_long_as_it_held_its_slot() {
    use gitquarry_core::mirror::peer::PeerFetchBusy;

    let _turn = HANGING_PEERS.lock().await;
    let addr = silent_peer().await.to_string();
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let base = format!("http://{addr}");
    let open = |name: &'static str| {
        let (ctx, base) = (Arc::clone(&ctx), base.clone());
        tokio::spawn(async move { ctx.open_remote_mirror_at("staller", &base, name).await.map(drop) })
    };
    let dialing = |lines: &[String]| lines.iter().any(|line| line.contains("remote-http"));
    let first = open("acme/one");
    assert!(dialing(&wait_for_processes(&addr, dialing).await));
    tokio::time::pause();
    let err = first.await.unwrap().unwrap_err();
    assert!(!err.is::<PeerFetchBusy>(), "{err:#}");

    let asked = tokio::time::Instant::now();
    let err = open("acme/two").await.unwrap().unwrap_err();
    assert!(err.chain().any(|cause| cause.is::<PeerFetchBusy>()), "{err:#}");
    assert!(asked.elapsed() < Duration::from_secs(5), "{:?}", asked.elapsed());

    tokio::time::advance(Duration::from_secs(200)).await;
    tokio::time::resume();
    let third = open("acme/two");
    let lines = wait_for_processes(&addr, dialing).await;
    third.abort();
    assert!(dialing(&lines), "the peer was never dialed again");
}

/// Its visitors don't have to wait for the failure: the fetch goes on to its
/// own deadline without them, and only then says something about the peer.
#[tokio::test]
async fn a_stalled_peer_is_left_alone_also_when_its_visitor_goes_away() {
    use gitquarry_core::mirror::peer::PeerFetchBusy;

    let _turn = HANGING_PEERS.lock().await;
    let addr = silent_peer().await.to_string();
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let base = format!("http://{addr}");
    let open = |name: &'static str| {
        let (ctx, base) = (Arc::clone(&ctx), base.clone());
        tokio::spawn(async move { ctx.open_remote_mirror_at("left-alone", &base, name).await.map(drop) })
    };
    let dialing = |lines: &[String]| lines.iter().any(|line| line.contains("remote-http"));

    let view = open("acme/one");
    assert!(dialing(&wait_for_processes(&addr, dialing).await));
    view.abort();
    assert!(view.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(dialing(&command_lines_with(&addr)), "the fetch ended with its visitor");

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(200)).await;
    tokio::time::resume();
    wait_for_tasks(&ctx).await;
    let left = wait_for_processes(&addr, |lines| lines.is_empty()).await;
    assert_eq!(left, Vec::<String>::new());
    assert!(!ctx.mirrors_root.join("_remote/left-alone/acme/one").exists());

    let next = tokio::time::timeout(Duration::from_secs(10), open("acme/two")).await;
    let err = next.expect("the peer was dialed again").unwrap().unwrap_err();
    assert!(err.chain().any(|cause| cause.is::<PeerFetchBusy>()), "{err:#}");
}

/// A large repo that takes longer than its visitors wait would never arrive
/// if each of them took the fetch along, and its peer did nothing wrong.
#[tokio::test]
async fn a_fetch_goes_on_without_its_visitor_and_its_peer_is_not_left_alone() {
    let _turn = HANGING_PEERS.lock().await;
    // Enough to overflow the pipe to `git update-ref`, so it is still there to
    // be frozen, and no more: every ref is a file written and then packed, and
    // tens of thousands take longer than `wait_for_tasks` allows on a busy disk.
    let count = 4_000;
    let base = many_refs_remote(ManyRefs::new(count, "refs/heads/b")).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let path = ctx.mirrors_root.join("_remote/large/acme/demo");
    let open = |name: &'static str| {
        let (ctx, base) = (Arc::clone(&ctx), base.clone());
        tokio::spawn(async move { ctx.open_remote_mirror_at("large", &base, name).await })
    };
    let view = open("acme/demo");
    let writer = freeze_ref_writer(&path).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(40)).await;
    view.abort();
    assert!(view.await.unwrap_err().is_cancelled());
    tokio::time::resume();
    drop(writer);

    wait_for_tasks(&ctx).await;
    let mirror = ctx.open_existing_remote_mirror("large", "acme/demo").await.unwrap();
    let mirror = mirror.expect("the fetch ended with its visitor");
    assert_eq!(git(&mirror.path, &["for-each-ref"]).await.lines().count(), count);

    open("acme/two").await.unwrap().expect("the peer was left alone");
}

/// Only what already runs goes on, so visitors who come and go can't pile up
/// fetches past the slots.
#[tokio::test]
async fn a_visitor_who_leaves_while_waiting_a_turn_starts_no_fetch() {
    let _turn = HANGING_PEERS.lock().await;
    let addr = silent_peer().await.to_string();
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let views: Vec<_> = (0..6)
        .map(|n| {
            let (ctx, base) = (Arc::clone(&ctx), format!("http://{addr}"));
            tokio::spawn(async move {
                let name = format!("acme/r{n}");
                ctx.open_remote_mirror_at("queued", &base, &name).await.is_ok()
            })
        })
        .collect();
    let dialing = |lines: &[String]| lines.iter().any(|line| line.contains("remote-http"));
    assert!(dialing(&wait_for_processes(&addr, dialing).await));
    // Long enough for every view to have asked for its slot.
    tokio::time::sleep(Duration::from_millis(500)).await;
    for view in &views {
        view.abort();
    }
    for view in views {
        assert!(view.await.unwrap_err().is_cancelled());
    }

    // The peer's own slot and the spare one.
    assert_eq!(ctx.shutdown.in_flight().tasks, 2, "{}", ctx.shutdown.running_tasks());
}

/// Fetches from a peer that sends `flood`, with too little time for a flood
/// that nothing else stops.
async fn fetch_flood(flood: Flood, max_memory_bytes: u64) -> anyhow::Error {
    let url = format!("{}/acme/demo", flooding_remote(flood).await);
    let dir = tempfile::tempdir().unwrap();
    let mirror = bare(dir.path()).await;
    let peer = check(&url, PeerTransport::AllowInsecure).await.unwrap();
    let limits = PeerFetchLimits {
        timeout: Duration::from_secs(60),
        max_memory_bytes,
        ..PeerFetchLimits::default()
    };
    let err = fetch_remote_url(&mirror, &peer, &limits).await.unwrap_err();
    assert_eq!(git(&mirror, &["for-each-ref"]).await, "");
    assert_eq!(leftovers(&mirror), Vec::<String>::new());
    err
}

fn is_flood(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<RemoteFlood>())
}

/// git itself holds both of these in memory, where no limit on what it
/// prints would see them.
#[tokio::test]
async fn a_peer_that_never_ends_its_refs_or_a_message_is_stopped_by_the_memory_limit() {
    for flood in [Flood::EndlessRefs, Flood::EndlessLine] {
        let err = fetch_flood(flood, 256 * 1024 * 1024).await;
        assert!(is_flood(&err), "{flood:?}: {err:#}");
        assert!(format!("{err:#}").contains("268435456"), "{flood:?}: {err:#}");
    }
}

#[tokio::test]
async fn a_peer_that_never_ends_its_messages_is_stopped() {
    let err = fetch_flood(Flood::EndlessMessages, PeerFetchLimits::default().max_memory_bytes).await;
    assert!(is_flood(&err), "{err:#}");
}

#[tokio::test]
async fn the_error_after_many_messages_is_kept_and_most_messages_are_not() {
    let err = fetch_flood(
        Flood::MessagesThenError(20_000),
        PeerFetchLimits::default().max_memory_bytes,
    )
    .await;
    let text = format!("{err:#}");
    assert!(text.contains(FLOOD_ERROR), "{text}");
    assert!(text.len() < 70 * 1024, "{}", text.len());
    assert!(!is_flood(&err));
}

/// A flood ends too soon to count as a slow failure, and could otherwise be
/// started again at once through another repo.
#[tokio::test]
async fn a_peer_that_floods_its_refs_is_left_alone_for_a_while() {
    use gitquarry_core::mirror::peer::PeerFetchBusy;

    let _turn = HANGING_PEERS.lock().await;
    let base = flooding_remote(Flood::Refs(1_200_000)).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::lab_peers(dir.path());

    let err = ctx.open_remote_mirror_at("flooder", &base, "acme/one").await.map(drop);
    let err = err.unwrap_err();
    assert!(is_flood(&err), "{err:#}");

    let err = ctx.open_remote_mirror_at("flooder", &base, "acme/two").await.map(drop);
    let err = err.unwrap_err();
    assert!(err.chain().any(|cause| cause.is::<PeerFetchBusy>()), "{err:#}");
}

/// `flooding_remote` adds one ref to those asked for.
#[tokio::test]
async fn a_peer_with_as_many_refs_as_a_mirror_may_hold_is_still_read() {
    let url = format!("{}/acme/demo", flooding_remote(Flood::Refs(99_999)).await);
    let peer = check(&url, PeerTransport::AllowInsecure).await.unwrap();

    let format = gitquarry_core::git::remote_object_format(&peer).await.unwrap();

    assert_eq!(format, gitquarry_core::git::ObjectFormat::Sha1);
}

/// A mirror of a peer whose refs are `prefix` and a number, and may be at most
/// 1000.
struct CappedMirror {
    refs: Arc<ManyRefs>,
    url: String,
    path: PathBuf,
    _dir: tempfile::TempDir,
}

impl CappedMirror {
    async fn new(prefix: &str) -> Self {
        let refs = ManyRefs::new(0, prefix);
        let dir = tempfile::tempdir().unwrap();
        CappedMirror {
            url: format!("{}/acme/demo", many_refs_remote(Arc::clone(&refs)).await),
            refs,
            path: bare(dir.path()).await,
            _dir: dir,
        }
    }

    /// Fetches once the peer has `count` refs.
    async fn fetch(&self, count: usize) -> anyhow::Result<()> {
        self.refs.count.store(count, Ordering::SeqCst);
        let peer = check(&self.url, PeerTransport::AllowInsecure).await.unwrap();
        let limits = PeerFetchLimits {
            max_refs: 1000,
            ..PeerFetchLimits::default()
        };
        fetch_remote_url(&self.path, &peer, &limits).await
    }

    async fn held(&self) -> usize {
        git(&self.path, &["for-each-ref"]).await.lines().count()
    }
}

/// Files and directories in `refs/heads`, where git keeps refs it hasn't packed.
fn unpacked(mirror: &Path) -> usize {
    std::fs::read_dir(mirror.join("refs/heads")).map_or(0, Iterator::count)
}

#[tokio::test]
async fn a_peer_with_more_refs_than_a_mirror_may_hold_is_refused() {
    let mirror = CappedMirror::new("refs/heads/b").await;

    let err = mirror.fetch(1001).await.unwrap_err();
    assert!(is_flood(&err), "{err:#}");
    assert!(format!("{err:#}").contains("1000 refs"), "{err:#}");
    assert_eq!(mirror.held().await, 0);

    mirror.fetch(1000).await.unwrap();
    assert_eq!(mirror.held().await, 1000);
    assert_eq!(unpacked(&mirror.path), 0, "a file for each ref was left");
}

/// Each of these fetches brings fewer new refs than the limit.
#[tokio::test]
async fn refs_added_one_fetch_after_another_count_together() {
    let mirror = CappedMirror::new("refs/heads/b").await;
    mirror.fetch(700).await.unwrap();

    let err = mirror.fetch(1400).await.unwrap_err();
    assert!(is_flood(&err), "{err:#}");
    assert_eq!(mirror.held().await, 700);

    mirror.fetch(10).await.unwrap();
    assert_eq!(mirror.held().await, 10);
}

/// Every part of a ref's name is a directory on disk until refs are packed.
#[tokio::test]
async fn a_ref_with_a_very_deep_name_counts_as_several() {
    let mirror = CappedMirror::new(&format!("refs/heads/{}", "d/".repeat(98))).await;

    let err = mirror.fetch(50).await.unwrap_err();
    assert!(is_flood(&err), "{err:#}");

    mirror.fetch(30).await.unwrap();
    assert_eq!(mirror.held().await, 30);
    assert_eq!(unpacked(&mirror.path), 0, "the directories were left");
}

/// `a` can't be a file and a directory at once, so the order counts.
#[tokio::test]
async fn a_branch_that_became_a_folder_of_branches_is_followed() {
    let work = Work::new().await;
    work.commit(&[("a.txt", "a")], "init").await;
    git(work.path(), &["branch", "a"]).await;
    git(work.path(), &["tag", "-a", "-m", "one", "v1"]).await;
    let dir = tempfile::tempdir().unwrap();
    let mirror = bare(dir.path()).await;
    for step in ["before", "after"] {
        if step == "after" {
            git(work.path(), &["branch", "-D", "a"]).await;
            git(work.path(), &["branch", "a/b"]).await;
            work.commit(&[("a.txt", "b")], "more").await;
        }
        let url = serve(&dir.path().join(step), &work).await;
        let peer = check(&url, PeerTransport::AllowInsecure).await.unwrap();

        fetch_remote_url(&mirror, &peer, &PeerFetchLimits::default())
            .await
            .unwrap();

        let refs = ["for-each-ref", "--format=%(refname) %(objectname)"];
        assert_eq!(git(&mirror, &refs).await, git(work.path(), &refs).await, "{step}");
    }
}

/// Kept, the mirror would be served as if it still followed the peer. The
/// limit is spelled out, as it decides for how long a peer can hold its slot.
#[tokio::test]
async fn a_mirror_whose_peer_goes_over_the_ref_limit_is_removed() {
    let _turn = HANGING_PEERS.lock().await;
    let max = 100_000;
    let refs = ManyRefs::new(2, "refs/heads/b");
    let base = many_refs_remote(Arc::clone(&refs)).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::lab_peers(dir.path());
    let mirror = ctx.open_remote_mirror_at("grower", &base, "acme/demo").await.unwrap();
    let path = mirror.path.clone();
    drop(mirror);
    // As if the last fetch were long ago.
    std::fs::File::open(path.join("gitquarry-peer-fetched"))
        .and_then(|marker| marker.set_modified(std::time::UNIX_EPOCH))
        .unwrap();
    refs.count.store(max + 1, Ordering::SeqCst);

    let err = ctx.open_remote_mirror_at("grower", &base, "acme/demo").await.map(drop);
    let err = err.unwrap_err();

    assert!(is_flood(&err), "{err:#}");
    assert!(!path.exists());
    let kept = ctx.open_existing_remote_mirror("grower", "acme/demo").await.unwrap();
    assert!(kept.is_none());

    // Before the first fetch of another repo, from the list alone.
    let err = ctx.open_remote_mirror_at("other", &base, "acme/demo").await.map(drop);
    let err = err.unwrap_err();
    assert!(format!("{err:#}").contains(&format!("{max} refs")), "{err:#}");
    assert!(!ctx.mirrors_root.join("_remote/other/acme/demo").exists());
}

/// The refs that can be written are, and the mirror follows the peer in the
/// next fetches too.
#[tokio::test]
async fn refs_git_refuses_do_not_keep_the_others_from_being_written() {
    let mirror = CappedMirror::new("refs/heads/b").await;
    mirror.refs.refused.store(true, Ordering::SeqCst);
    for count in [3, 6, 2] {
        mirror.fetch(count).await.unwrap();

        let expected: Vec<_> = (0..count).map(|n| format!("refs/heads/b{n:07}")).collect();
        let held = git(&mirror.path, &["for-each-ref", "--format=%(refname)"]).await;
        assert_eq!(held.lines().collect::<Vec<_>>(), expected);
    }
}

/// The branches that can be read are followed in the next fetches too, which
/// used to delete and create a made-up name in one go.
#[tokio::test]
async fn branches_whose_names_are_not_utf8_do_not_keep_the_others_from_being_written() {
    let mirror = CappedMirror::new("refs/heads/b").await;
    mirror.refs.not_utf8.store(true, Ordering::SeqCst);
    for count in [3, 6, 2] {
        mirror.fetch(count).await.unwrap();

        let expected: Vec<_> = (0..count).map(|n| format!("refs/heads/b{n:07}")).collect();
        let held = git(&mirror.path, &["for-each-ref", "--format=%(refname)"]).await;
        assert_eq!(held.lines().collect::<Vec<_>>(), expected);
    }
}

/// An earlier version wrote such a branch under a name the peer never had.
#[tokio::test]
async fn a_made_up_branch_name_in_a_mirror_goes_with_the_next_fetch() {
    let mirror = CappedMirror::new("refs/heads/b").await;
    mirror.fetch(1).await.unwrap();
    let made_up = "refs/heads/caf\u{fffd}";
    git(&mirror.path, &["update-ref", made_up, "refs/heads/b0000000"]).await;
    mirror.refs.not_utf8.store(true, Ordering::SeqCst);

    mirror.fetch(1).await.unwrap();

    let held = git(&mirror.path, &["for-each-ref", "--format=%(refname)"]).await;
    assert_eq!(held.trim(), "refs/heads/b0000000");
}

/// `git update-ref` run by this process on `mirror`, stopped before it has read
/// all of its input.
async fn freeze_ref_writer(mirror: &Path) -> Frozen {
    freeze_ref_writer_when(mirror, |_| true).await
}

/// The same git, stopped as soon as `ready` accepts `mirror`.
async fn freeze_ref_writer_when(mirror: &Path, ready: fn(&Path) -> bool) -> Frozen {
    let mirror = mirror.to_path_buf();
    let git_dir = format!("GIT_DIR={}", mirror.display());
    tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let writes_refs = |pid: &str| {
            let read = |file: &str| std::fs::read_to_string(format!("/proc/{pid}/{file}")).unwrap_or_default();
            read("cmdline").contains("update-ref") && read("environ").split('\0').any(|var| var == git_dir)
        };
        loop {
            let children: String = std::fs::read_dir("/proc/self/task")
                .unwrap()
                .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("children")).ok())
                .collect();
            if ready(&mirror)
                && let Some(pid) = children.split_whitespace().find(|pid| writes_refs(pid))
            {
                let pid = Pid::from_raw(pid.parse().unwrap()).unwrap();
                kill_process(pid, Signal::STOP).unwrap();
                return Frozen(pid);
            }
            assert!(started.elapsed() < Duration::from_secs(60), "no ref was ever written");
        }
    })
    .await
    .unwrap()
}

/// Lets the drain of `ctx` cut the fetch whose visitor `view` is, which a git
/// writing refs outlives.
async fn cut<T: std::fmt::Debug>(ctx: &AppContext, view: tokio::task::JoinHandle<T>) {
    view.abort();
    assert!(view.await.unwrap_err().is_cancelled());
    ctx.shutdown.begin_drain();
    wait_for_tasks(ctx).await;
}

/// The fetch was cut while git was being told what to write.
/// Every line it is told is 128 bytes long, so that what fits in the pipe ends
/// with a whole one, and git can't tell that more was to come.
#[tokio::test]
async fn a_fetch_that_was_cut_leaves_no_mirror_with_part_of_the_refs() {
    let _turn = HANGING_PEERS.lock().await;
    let count = 40_000;
    let refs = ManyRefs::new(count, &format!("refs/heads/{}", "b".repeat(61)));
    let base = many_refs_remote(refs).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let path = ctx.mirrors_root.join("_remote/peer/acme/demo");
    let view = tokio::spawn({
        let (ctx, base) = (Arc::clone(&ctx), base.clone());
        async move { ctx.open_remote_mirror_at("peer", &base, "acme/demo").await.is_ok() }
    });
    let writer = freeze_ref_writer(&path).await;
    cut(&ctx, view).await;
    let git_dir = PathBuf::from(format!("/proc/{}", writer.0.as_raw_nonzero()));
    drop(writer);
    let started = Instant::now();
    while std::fs::read(git_dir.join("cmdline")).is_ok_and(|line| !line.is_empty()) {
        assert!(started.elapsed() < Duration::from_secs(60), "git never ended");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(git(&path, &["for-each-ref"]).await, "", "part of the refs was written");
    let kept = ctx.open_existing_remote_mirror("peer", "acme/demo").await.unwrap();
    assert!(kept.is_none(), "an unfinished mirror was served");

    let mirror = ctx.open_remote_mirror_at("peer", &base, "acme/demo").await.unwrap();
    assert_eq!(git(&mirror.path, &["for-each-ref"]).await.lines().count(), count);
}

/// Lock files of the branches in `mirror`.
fn branch_locks(mirror: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(mirror.join("refs/heads"))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "lock"))
        .collect()
}

/// The fetch was cut while git was writing its refs, which for many of them takes longer than a lock file needs to look abandoned.
#[tokio::test]
async fn the_locks_of_a_git_that_outlived_its_fetch_are_not_removed() {
    let _turn = HANGING_PEERS.lock().await;
    let count = 40_000;
    let base = many_refs_remote(ManyRefs::new(count, "refs/heads/b")).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let path = ctx.mirrors_root.join("_remote/outlived/acme/demo");
    let open = || {
        let (ctx, base) = (Arc::clone(&ctx), base.clone());
        tokio::spawn(async move { ctx.open_remote_mirror_at("outlived", &base, "acme/demo").await })
    };
    let view = open();
    let writer = freeze_ref_writer_when(&path, |mirror| !branch_locks(mirror).is_empty()).await;
    let locks = branch_locks(&path);
    assert!(!locks.is_empty(), "the refs were written too fast to tell");
    cut(&ctx, view).await;
    for lock in &locks {
        std::fs::File::open(lock)
            .and_then(|lock| lock.set_modified(std::time::SystemTime::now() - Duration::from_secs(60)))
            .unwrap();
    }

    let next = open();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let kept = locks.iter().filter(|lock| lock.exists()).count();
    let waited = !next.is_finished();
    drop(writer);

    assert_eq!(kept, locks.len(), "locks were taken from a git still at work");
    assert!(waited, "the mirror was opened while a git was writing in it");
    let mirror = next.await.unwrap().unwrap();
    assert_eq!(git(&mirror.path, &["for-each-ref"]).await.lines().count(), count);
}

/// The fetch was cut while git was writing its refs, and the next one is refused
/// at once because the peer has to wait its turn.
#[tokio::test]
async fn a_refused_fetch_does_not_remove_a_mirror_a_git_is_still_writing() {
    use gitquarry_core::mirror::peer::PeerFetchBusy;

    let _turn = HANGING_PEERS.lock().await;
    let count = 40_000;
    let base = many_refs_remote(ManyRefs::new(count, "refs/heads/b")).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let path = ctx.mirrors_root.join("_remote/unhurried/acme/demo");
    let open = || {
        let (ctx, base) = (Arc::clone(&ctx), base.clone());
        tokio::spawn(async move { ctx.open_remote_mirror_at("unhurried", &base, "acme/demo").await })
    };
    let view = open();
    let writer = freeze_ref_writer_when(&path, |mirror| !branch_locks(mirror).is_empty()).await;
    let locks = branch_locks(&path);
    cut(&ctx, view).await;
    let flood = flooding_remote(Flood::Refs(1_200_000)).await;
    let err = ctx.open_remote_mirror_at("unhurried", &flood, "acme/other").await;
    let err = err.map(drop).unwrap_err();
    assert!(is_flood(&err), "{err:#}");

    let err = open().await.unwrap().map(drop).unwrap_err();
    assert!(err.chain().any(|cause| cause.is::<PeerFetchBusy>()), "{err:#}");
    let kept = locks.iter().filter(|lock| lock.exists()).count();
    drop(writer);
    assert_eq!(kept, locks.len(), "the mirror was removed from under a git at work");

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    let mirror = open().await.unwrap().unwrap();
    assert_eq!(git(&mirror.path, &["for-each-ref"]).await.lines().count(), count);
}
