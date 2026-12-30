//! The SIGTERM drain of the real `gitquarry` binary: both ports keep serving
//! through the unready phase, what is in flight when the drain starts
//! finishes within the grace, new connections are refused from then on (at
//! once with no unready phase), what outlives the grace is cut with a
//! message, and a second signal doesn't wait. Clients are real sockets, `git` and OpenSSH.
//! Skipped (not failed) without `ssh`/`ssh-keygen` on `PATH`.

use gitquarry_core::app::AppContext;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::module_process::{free_port, listens};
use gitquarry_test_support::{PASSWORD, Work, git};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, watch};

/// The server derives its key before it serves or fails: seconds of CPU in a
/// debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/proj";
const LOG: &str = "server.log";

fn tools_available() -> bool {
    ["ssh", "ssh-keygen"]
        .iter()
        .all(|tool| Command::new(tool).arg("-V").output().is_ok())
}

async fn open_ctx(root: &Path) -> AppContext {
    let config_path = root.join("gitquarry.toml");
    let config = Config::load_from(&config_path).unwrap();
    let backend = gitquarry_core::storage::build_backend(config.bucket("main").unwrap())
        .unwrap()
        .backend;
    let cipher = Arc::new(
        bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap(),
    );
    AppContext {
        bucket: "main".to_string(),
        config_path,
        mirrors_root: root.join("test-mirrors"),
        backend,
        cipher,
        ..gitquarry_test_support::ctx(root)
    }
}

/// A bucket with alice (password and ssh key) owning the public, empty
/// [`REPO`]. Returns alice's private key.
async fn seed(root: &Path) -> PathBuf {
    let bucket = root.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    gitquarry_test_support::private_file::write_private(
        root.join("gitquarry.toml"),
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    let key = root.join("alice_key");
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "alice", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(status.success());
    let pubkey = std::fs::read_to_string(key.with_extension("pub")).unwrap();

    let ctx = open_ctx(root).await;
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let _ = gitquarry_core::auth::domain::user::add_pubkey(&ctx, "alice", pubkey.trim(), Locale::En)
        .await
        .unwrap();
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&ctx, "alice")
        .await
        .unwrap();
    gitquarry_core::domain::repo::create(&ctx, REPO, None, owner, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    key
}

/// The binary, killed on drop if a failed assertion leaves it running.
struct Server {
    child: Child,
    web_port: u16,
    ssh_port: u16,
    log: PathBuf,
}

impl Server {
    async fn start(root: &Path, grace_secs: u64, unready_secs: u64) -> Self {
        // A process that ignores free_port's claim can still take the
        // port before the child binds it; when the child dies at startup,
        // re-pick and relaunch instead of failing the test.
        let mut last = String::new();
        for attempt in 0..4 {
            let log = std::fs::File::create(root.join(LOG)).unwrap();
            match Self::start_once(root, grace_secs, unready_secs, log.into()).await {
                Ok(server) => return server,
                Err(log) => {
                    last = log;
                    tokio::time::sleep(Duration::from_millis(100 * (attempt as u64 + 1))).await;
                }
            }
        }
        panic!("the server never came up on any port:\n{last}");
    }

    /// A server that loses whatever read its stderr once it is up, as when the
    /// log collector it was piped to dies.
    async fn start_then_lose_the_log_reader(root: &Path) -> Self {
        let mut server = Self::start_once(root, 30, 0, Stdio::piped()).await.unwrap();
        drop(server.child.stderr.take());
        server
    }

    async fn start_once(root: &Path, grace_secs: u64, unready_secs: u64, stderr: Stdio) -> Result<Self, String> {
        let web_port = free_port();
        let ssh_port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("--web-bind")
            .arg(format!("127.0.0.1:{web_port}"))
            .arg("--ssh-bind")
            .arg(format!("127.0.0.1:{ssh_port}"))
            .arg("--mirrors-dir")
            .arg(root.join("mirrors"))
            .arg("--shutdown-grace")
            .arg(grace_secs.to_string())
            .arg("--shutdown-unready")
            .arg(unready_secs.to_string())
            .env("GITQUARRY_CONFIG", root.join("gitquarry.toml"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap();
        let mut server = Server {
            child,
            web_port,
            ssh_port,
            log: root.join(LOG),
        };
        let deadline = Instant::now() + STARTUP;
        while !(server.listens(web_port) && server.listens(ssh_port)) {
            if let Some(status) = server.child.try_wait().unwrap() {
                return Err(format!("the server exited ({status}) at startup:\n{}", server.log()));
            }
            assert!(
                Instant::now() < deadline,
                "the server never listened:\n{}",
                server.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(server)
    }

    fn listens(&self, port: u16) -> bool {
        listens(self.child.id(), port)
    }

    fn signal(&self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Waits until both ports refuse connections, the first visible effect
    /// of the drain.
    async fn wait_refusing(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.listens(self.web_port) || self.listens(self.ssh_port) {
            assert!(
                Instant::now() < deadline,
                "still accepting after SIGTERM:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "the server exited instead of draining:\n{}",
            self.log()
        );
    }

    async fn wait_exit(&mut self, within: Duration) -> ExitStatus {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "still running after {within:?}:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn ssh(&self, key: &Path, exec: &str) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.arg("-F")
            .arg("/dev/null")
            .arg("-i")
            .arg(key)
            .arg("-p")
            .arg(self.ssh_port.to_string())
            .args([
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "BatchMode=yes",
                "-o",
                "LogLevel=INFO",
                "git@127.0.0.1",
                exec,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Status and body of a `GET path` on a new connection.
async fn http_get(port: u16, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    let status = response[9..12].parse().unwrap();
    let body = response.split_once("\r\n\r\n").unwrap().1.to_string();
    (status, body)
}

/// A `git upload-pack` request on [`REPO`] with its headers sent and its
/// 4-byte body held back: git waits on its stdin, so the response stream
/// stays open until [`release_upload_pack`].
async fn hold_upload_pack(port: u16) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream
        .write_all(
            format!(
                "POST /{REPO}/git-upload-pack HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/x-git-upload-pack-request\r\nContent-Length: 4\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    // The status line goes out as soon as git is running.
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200");
    stream
}

/// Sends the held flush-pkt ("want nothing") and reads the response to the
/// end, which the server marks by closing the connection.
async fn release_upload_pack(mut stream: TcpStream) -> Vec<u8> {
    stream.write_all(b"0000").await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut rest))
        .await
        .unwrap()
        .unwrap();
    rest
}

/// An ssh `git-upload-pack` on [`REPO`] that has read the whole ref
/// advertisement and now waits for the client's wants.
async fn hold_ssh_upload_pack(server: &Server, key: &Path) -> tokio::process::Child {
    let mut child = server.ssh(key, &format!("git-upload-pack '{REPO}'")).spawn().unwrap();
    let stdout = child.stdout.as_mut().unwrap();
    let mut advertised = Vec::new();
    let mut buf = [0u8; 4096];
    while !advertised.ends_with(b"0000") {
        let n = tokio::time::timeout(Duration::from_secs(20), stdout.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "ssh ended before the advertisement:\n{}", server.log());
        advertised.extend_from_slice(&buf[..n]);
    }
    child
}

/// Waits until the server is spooling a push body: the spool is an unlinked
/// temp file in the mirrors dir that the handler holds open from the moment
/// it has the request until the body is in, so it is the one server-side
/// proof that the held push is being served and not still unread.
async fn wait_spooling(server: &Server, mirrors: &Path) {
    let fds = PathBuf::from(format!("/proc/{}/fd", server.child.id()));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let spooling = std::fs::read_dir(&fds).unwrap().flatten().any(|fd| {
            std::fs::read_link(fd.path())
                .is_ok_and(|target| target.starts_with(mirrors) && target.to_string_lossy().ends_with(" (deleted)"))
        });
        if spooling {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the push never reached the server:\n{}",
            server.log()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until `/_readyz` reports the drain, which the server only does once
/// it has handled the SIGTERM.
async fn wait_unready(server: &Server) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while http_get(server.web_port, "/_readyz").await.0 != 503 {
        assert!(Instant::now() < deadline, "never went unready:\n{}", server.log());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// No git, hook or ssh process the server started is left behind: each one
/// has `root` (a mirror path or the hook's script) on its command line.
fn assert_no_process_left(root: &Path) {
    if !Path::new("/proc").is_dir() {
        return;
    }
    let needle = root.to_string_lossy().into_owned();
    let deadline = Instant::now() + Duration::from_secs(5);
    'retry: loop {
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
            if cmdline.contains(&needle) {
                // SIGKILL is asynchronous: give the kernel a moment to reap.
                assert!(Instant::now() < deadline, "left running: {cmdline}");
                std::thread::sleep(Duration::from_millis(50));
                continue 'retry;
            }
        }
        break;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_in_flight_finishes_after_sigterm_and_the_server_exits_cleanly() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    let mut server = Server::start(dir.path(), 30, 0).await;
    let held = hold_upload_pack(server.web_port).await;

    server.signal();
    server.wait_refusing().await;
    let rest = release_upload_pack(held).await;

    assert!(rest.ends_with(b"0\r\n\r\n"), "the response was cut: {rest:?}");
    let status = server.wait_exit(Duration::from_secs(15)).await;
    assert!(status.success(), "{status:?}:\n{}", server.log());
    let log = server.log();
    assert!(log.contains("draining"), "{log}");
    assert!(log.contains("drain finished, nothing was cut"), "{log}");
    assert_no_process_left(dir.path());
}

/// A TCP relay to `upstream` that forwards the first authenticated `git-receive-pack`
/// POST's headers, reports it on `held`, and holds the body back until
/// `release` turns true: a push the server has started serving but can't
/// finish yet.
async fn hold_push_body(upstream: u16, held: oneshot::Sender<()>, release: watch::Receiver<bool>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let held = Arc::new(std::sync::Mutex::new(Some(held)));
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let server = TcpStream::connect(("127.0.0.1", upstream)).await.unwrap();
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = server.into_split();
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
            });
            let held = Arc::clone(&held);
            let mut release = release.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = match client_read.read(&mut buf).await {
                        // EOF or a reset: the client is gone either way.
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let chunk = &buf[..n];
                    // git's first POST goes out without credentials and is answered 401 at once; only the
                    // retry with them is a push the server serves (and spools) until the body arrives.
                    let is_push = chunk.starts_with(b"POST ")
                        && chunk.windows(16).any(|w| w == b"git-receive-pack")
                        && chunk.windows(15).any(|w| w == b"Authorization: ");
                    let first_push = if is_push { held.lock().unwrap().take() } else { None };
                    if let Some(tx) = first_push {
                        let end = chunk.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                        server_write.write_all(&chunk[..end]).await.unwrap();
                        let _ = tx.send(());
                        release.wait_for(|go| *go).await.unwrap();
                        server_write.write_all(&chunk[end..]).await.unwrap();
                        continue;
                    }
                    if server_write.write_all(chunk).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_in_flight_lands_with_its_audit_entry_while_new_connections_are_refused() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    let mut server = Server::start(dir.path(), 30, 0).await;
    let (held_tx, held_rx) = oneshot::channel();
    let (release_tx, release_rx) = watch::channel(false);
    let relay = hold_push_body(server.web_port, held_tx, release_rx).await;
    let work = Work::new().await;
    let pushed = work.commit(&[("a.txt", "one\n")], "first").await;
    let url = format!("http://alice:{}@127.0.0.1:{relay}/{REPO}", PASSWORD.replace(' ', "%20"));
    let push = tokio::process::Command::new("git")
        .current_dir(work.path())
        .args(["push", &url, "main"])
        .kill_on_drop(true)
        .output();
    let push = tokio::spawn(push);
    tokio::time::timeout(Duration::from_secs(30), held_rx)
        .await
        .unwrap()
        .unwrap();
    wait_spooling(&server, &dir.path().join("mirrors")).await;

    server.signal();
    server.wait_refusing().await;
    release_tx.send(true).unwrap();

    let out = tokio::time::timeout(Duration::from_secs(30), push)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let status = server.wait_exit(Duration::from_secs(30)).await;
    assert!(status.success(), "{status:?}:\n{}", server.log());
    assert_no_process_left(dir.path());

    let ctx = open_ctx(dir.path()).await;
    let resolved = ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let mirror = ctx.open_mirror_read(&resolved).await.unwrap();
    assert_eq!(git(&mirror.path, &["rev-parse", "refs/heads/main"]).await, pushed);
    let audit = gitquarry_core::storage::audit::list_recent_for(&ctx.backend, &ctx.cipher, REPO)
        .await
        .unwrap();
    assert!(
        audit.iter().any(|e| e.action == "repo.push" && e.actor == "alice"),
        "no push entry in {audit:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ssh_session_in_flight_finishes_within_the_grace() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let key = seed(dir.path()).await;
    let mut server = Server::start(dir.path(), 30, 0).await;
    let mut ssh = hold_ssh_upload_pack(&server, &key).await;

    server.signal();
    server.wait_refusing().await;
    let mut stdin = ssh.stdin.take().unwrap();
    stdin.write_all(b"0000").await.unwrap();
    drop(stdin);

    let out = tokio::time::timeout(Duration::from_secs(20), ssh.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let status = server.wait_exit(Duration::from_secs(15)).await;
    assert!(status.success(), "{status:?}:\n{}", server.log());
    assert_no_process_left(dir.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn transfers_past_the_grace_are_cut_with_a_message_and_the_server_exits_promptly() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let key = seed(dir.path()).await;
    let mut server = Server::start(dir.path(), 1, 0).await;
    let ssh = hold_ssh_upload_pack(&server, &key).await;
    let mut held = hold_upload_pack(server.web_port).await;

    // Read before `kill` runs, or the grace looks shorter than it was by however
    // long the wait for `kill` took.
    let signalled = Instant::now();
    server.signal();
    let status = server.wait_exit(Duration::from_secs(10)).await;

    assert!(status.success(), "{status:?}:\n{}", server.log());
    assert!(signalled.elapsed() >= Duration::from_secs(1));
    let out = tokio::time::timeout(Duration::from_secs(10), ssh.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("server restarting, retry the operation"), "{stderr}");
    let mut rest = Vec::new();
    let _ = held.read_to_end(&mut rest).await;
    assert!(!rest.ends_with(b"0\r\n\r\n"), "the held response completed: {rest:?}");
    let log = server.log();
    assert!(log.contains("drain grace expired"), "{log}");
    assert!(log.contains("ssh_sessions_cut=1"), "{log}");
    assert!(log.contains("http_connections_cut=1"), "{log}");
    assert_no_process_left(dir.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_signal_exits_without_waiting() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    let mut server = Server::start(dir.path(), 60, 0).await;
    let _held = hold_upload_pack(server.web_port).await;

    server.signal();
    server.wait_refusing().await;
    server.signal();

    let status = server.wait_exit(Duration::from_secs(5)).await;
    assert!(!status.success());
    assert!(server.log().contains("second shutdown signal"), "{}", server.log());
    assert_no_process_left(dir.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn readyz_fails_while_both_ports_keep_serving_new_connections_through_the_unready_phase() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    // The probes below have to fit inside the unready phase, and each is a
    // connection to a server competing for the processor: 3 s has not been
    // enough on a loaded host.
    let unready = Duration::from_secs(20);
    let mut server = Server::start(dir.path(), 30, unready.as_secs()).await;
    // Listening comes a moment before the ssh side reports itself ready.
    let deadline = Instant::now() + Duration::from_secs(10);
    while http_get(server.web_port, "/_readyz").await.0 != 200 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(http_get(server.web_port, "/_readyz").await, (200, "ok".to_string()));

    // Read before `kill` runs: the server's phase starts when the signal lands,
    // which may be well before the wait for `kill` returns.
    let signalled = Instant::now();
    server.signal();
    wait_unready(&server).await;
    assert_eq!(
        http_get(server.web_port, "/_readyz").await,
        (503, "not ready: draining".to_string())
    );
    assert_eq!(http_get(server.web_port, "/_healthz").await, (200, "ok".to_string()));
    assert!(server.listens(server.ssh_port), "{}", server.log());
    assert!(signalled.elapsed() < unready, "the check itself took too long");

    // Nothing is in flight, so the drain is instant: the process may already
    // be gone by the time the port is seen refusing.
    while server.listens(server.web_port) {
        assert!(
            signalled.elapsed() < unready + Duration::from_secs(10),
            "{}",
            server.log()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(signalled.elapsed() >= unready, "{}", server.log());
    let status = server.wait_exit(Duration::from_secs(15)).await;
    assert!(status.success(), "{status:?}:\n{}", server.log());
    assert!(server.log().contains("readiness withdrawn"), "{}", server.log());
    assert_no_process_left(dir.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn without_an_unready_phase_the_ports_close_at_the_signal() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    let mut server = Server::start(dir.path(), 30, 0).await;

    server.signal();
    let signalled = Instant::now();
    while server.listens(server.web_port) {
        assert!(signalled.elapsed() < Duration::from_secs(2), "{}", server.log());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let status = server.wait_exit(Duration::from_secs(15)).await;
    assert!(status.success(), "{status:?}:\n{}", server.log());
    assert!(!server.log().contains("readiness withdrawn"), "{}", server.log());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_signal_during_the_unready_phase_exits_without_waiting() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    let mut server = Server::start(dir.path(), 60, 60).await;

    server.signal();
    wait_unready(&server).await;
    assert!(server.listens(server.web_port), "{}", server.log());
    server.signal();

    let status = server.wait_exit(Duration::from_secs(5)).await;
    assert!(!status.success());
    assert!(server.log().contains("second shutdown signal"), "{}", server.log());
    assert_no_process_left(dir.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_nobody_reads_the_log_of_still_drains() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    let mut server = Server::start_then_lose_the_log_reader(dir.path()).await;
    let held = hold_upload_pack(server.web_port).await;

    server.signal();
    server.wait_refusing().await;

    assert!(release_upload_pack(held).await.ends_with(b"0\r\n\r\n"));
    let status = server.wait_exit(Duration::from_secs(10)).await;
    assert!(status.success(), "{status}");
}
