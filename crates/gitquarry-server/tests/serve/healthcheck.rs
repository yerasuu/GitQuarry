//! `gitquarry healthcheck` against the real binary: 0 on a ready server, 1
//! on a draining, dead or silent one and on bad arguments, one line on
//! stderr, and never the URL's credentials.

use gitquarry_core::app::AppContext;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_test_support::module_process::{free_port, listens};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The server derives its key before it serves or fails: seconds of CPU in a
/// debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

const PASSPHRASE: &str = "hunter2";

/// A bucket with one user, so the server starts instead of the wizard.
async fn seed(root: &Path) {
    let bucket = root.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config_path = root.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config_path,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    let config = Config::load_from(&config_path).unwrap();
    let backend = gitquarry_core::storage::build_backend(config.bucket("main").unwrap())
        .unwrap()
        .backend;
    let cipher = Arc::new(
        bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap(),
    );
    let ctx = AppContext {
        bucket: "main".to_string(),
        config_path,
        backend,
        cipher,
        ..gitquarry_test_support::ctx(root)
    };
    gitquarry_test_support::user(&ctx, "alice", false).await;
}

/// The binary, killed on drop if a failed assertion leaves it running.
struct Server {
    child: Child,
    web_port: u16,
    log: PathBuf,
}

impl Server {
    async fn start(root: &Path) -> Self {
        // A process that ignores free_port's claim can still take the
        // port before the child binds it; when the child dies at startup,
        // re-pick and relaunch instead of failing the test.
        let mut last = String::new();
        for attempt in 0..4 {
            match Self::start_once(root).await {
                Ok(server) => return server,
                Err(log) => {
                    last = log;
                    tokio::time::sleep(Duration::from_millis(100 * (attempt as u64 + 1))).await;
                }
            }
        }
        panic!("the server never came up on any port:\n{last}");
    }

    async fn start_once(root: &Path) -> Result<Self, String> {
        let (web_port, ssh_port) = (free_port(), free_port());
        let log = root.join("server.log");
        let child = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("--web-bind")
            .arg(format!("127.0.0.1:{web_port}"))
            .arg("--ssh-bind")
            .arg(format!("127.0.0.1:{ssh_port}"))
            .arg("--mirrors-dir")
            .arg(root.join("mirrors"))
            .args(["--shutdown-unready", "30"])
            .env("GITQUARRY_CONFIG", root.join("gitquarry.toml"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("NO_COLOR", "1")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut server = Server { child, web_port, log };
        let deadline = Instant::now() + STARTUP;
        let pid = server.child.id();
        while !(listens(pid, web_port)
            && listens(pid, ssh_port)
            && healthcheck(&["--url", &server.readyz()]).0 == Some(0))
        {
            if let Some(status) = server.child.try_wait().unwrap() {
                return Err(format!("the server exited ({status}) at startup:\n{}", server.log()));
            }
            assert!(Instant::now() < deadline, "never ready:\n{}", server.log());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(server)
    }

    fn readyz(&self) -> String {
        format!("http://127.0.0.1:{}/_readyz", self.web_port)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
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

/// Exit code and stderr of `gitquarry healthcheck ARGS`, with no config in
/// reach: it must not need one.
fn healthcheck(args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("healthcheck")
        .args(args)
        .env("GITQUARRY_CONFIG", "/nonexistent/gitquarry.toml")
        .env("RUST_LOG", "trace")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.stdout.is_empty(), "{:?}", String::from_utf8_lossy(&out.stdout));
    (out.status.code(), String::from_utf8(out.stderr).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn ready_then_draining_exits_zero_then_one() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;
    let server = Server::start(dir.path()).await;
    assert_eq!(
        healthcheck(&["--url", &server.readyz()]),
        (Some(0), "healthcheck: ready\n".to_string())
    );

    let status = Command::new("kill")
        .args(["-TERM", &server.child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (code, stderr) = healthcheck(&["--url", &server.readyz()]);
        if code == Some(1) {
            assert_eq!(stderr, "healthcheck: not ready (503: draining)\n");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "still ready after SIGTERM:\n{}",
            server.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[test]
fn a_dead_server_exits_one_without_echoing_the_url() {
    // Bound and never listening: connections are refused and no other process
    // can take the port meanwhile.
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = reserved.local_addr().unwrap().port();
    let url = format!("http://deploy:s3cr3t@127.0.0.1:{port}/_readyz?token=s3cr3t");
    let (code, stderr) = healthcheck(&["--url", &url]);
    assert_eq!(code, Some(1));
    assert_eq!(stderr, "healthcheck: connection failed\n");
}

#[test]
fn a_server_that_never_answers_exits_one_at_the_timeout() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/_readyz", listener.local_addr().unwrap().port());
    let started = Instant::now();
    let (code, stderr) = healthcheck(&["--url", &url, "--timeout", "1"]);
    assert_eq!(code, Some(1));
    assert_eq!(stderr, "healthcheck: no answer within 1 s\n");
    assert!(started.elapsed() >= Duration::from_secs(1));
    // The message already names the timeout it applied. This only bounds the
    // run, which includes starting a debug binary: seconds on a loaded host.
    assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());
}

#[test]
fn bad_arguments_exit_one_without_echoing_them() {
    for args in [
        &["--url", "not a url s3cr3t"][..],
        &["--url", "ftp://s3cr3t@127.0.0.1/"][..],
        &["--timeout", "0"][..],
        &["--timeout", "301"][..],
        &["--url"][..],
        &["http://deploy:s3cr3t@127.0.0.1/_readyz"][..],
    ] {
        let (code, stderr) = healthcheck(args);
        assert_eq!(code, Some(1), "{args:?}");
        assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
        assert!(!stderr.contains("s3cr3t"), "{args:?}: {stderr}");
    }
}

#[test]
fn something_else_on_the_port_is_not_ready_and_its_body_is_not_echoed() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        let body = "not ready: <script>s3cr3t</script>";
        let _ = write!(
            stream,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    let (code, stderr) = healthcheck(&["--url", &format!("http://127.0.0.1:{port}/_readyz")]);
    assert_eq!(code, Some(1));
    assert_eq!(stderr, "healthcheck: not ready (HTTP 503)\n");
}
