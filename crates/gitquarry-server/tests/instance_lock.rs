//! Two `gitquarry` servers on one host, the blue/green handover: one bucket,
//! one mirrors dir per instance. A second server on a mirrors dir another
//! one holds refuses to start until the holder exits, however it exits; one
//! on its own dir starts beside it; the pre-receive hook and the one-shot
//! commands never take the lock.

use gitquarry_core::app::AppContext;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{PASSWORD, Work, git};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/proj";
const HELD: &str = "another gitquarry instance is using the mirrors directory";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The `files` engine, not `redb`: both colours, the hook and the one-shot
/// commands open the bucket at once, and redb locks its file to one process.
async fn seed(root: &Path) -> PathBuf {
    let bucket = root.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config_path = root.join("gitquarry.toml");
    std::fs::write(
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
        config_path: config_path.clone(),
        mirrors_root: root.join("seed-mirrors"),
        backend,
        cipher,
        ..gitquarry_test_support::ctx(root)
    };
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&ctx, "alice")
        .await
        .unwrap();
    gitquarry_core::domain::repo::create(&ctx, REPO, None, owner, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    config_path
}

/// The binary, killed and reaped on drop so a failed assertion leaks no
/// process.
struct Server {
    child: Child,
    web_port: u16,
    log: PathBuf,
}

impl Server {
    fn spawn(root: &Path, colour: &str, mirrors: &Path) -> Self {
        let web_port = free_port();
        let log = root.join(format!("{colour}-{web_port}.log"));
        let child = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("--web-bind")
            .arg(format!("127.0.0.1:{web_port}"))
            .arg("--ssh-bind")
            .arg(format!("127.0.0.1:{}", free_port()))
            .arg("--mirrors-dir")
            .arg(mirrors)
            .args(["--shutdown-grace", "1", "--shutdown-unready", "0"])
            .env("GITQUARRY_CONFIG", root.join("gitquarry.toml"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join(format!("cache-{colour}")))
            .env("NO_COLOR", "1")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Server { child, web_port, log }
    }

    async fn start(root: &Path, colour: &str, mirrors: &Path) -> Self {
        let mut server = Self::spawn(root, colour, mirrors);
        let deadline = Instant::now() + Duration::from_secs(60);
        while tokio::net::TcpStream::connect(("127.0.0.1", server.web_port))
            .await
            .is_err()
        {
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "{colour} exited at startup:\n{}",
                server.log()
            );
            assert!(Instant::now() < deadline, "{colour} never listened:\n{}", server.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server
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

    fn signal(&self, signal: &str) {
        let status = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn assert_running(&mut self) {
        assert!(self.child.try_wait().unwrap().is_none(), "exited:\n{}", self.log());
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn assert_refused(root: &Path, colour: &str, mirrors: &Path) {
    let mut refused = Server::spawn(root, colour, mirrors);
    let status = refused.wait_exit(Duration::from_secs(60)).await;
    assert!(!status.success());
    let log = refused.log();
    assert!(log.contains(HELD), "no lock message in:\n{log}");
    assert!(log.contains("--mirrors-dir per instance"), "no advice in:\n{log}");
    assert!(log.contains(&mirrors.display().to_string()), "no path in:\n{log}");
}

fn run_command(root: &Path, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(args)
        .env("GITQUARRY_CONFIG", root.join("gitquarry.toml"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CACHE_HOME", root.join("cache-blue"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} failed beside a running server:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn a_second_server_on_one_mirrors_dir_refuses_until_the_holder_exits() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    seed(root).await;
    let blue_mirrors = root.join("mirrors-blue");
    let green_mirrors = root.join("mirrors-green");

    let mut blue = Server::start(root, "blue", &blue_mirrors).await;
    assert_refused(root, "green", &blue_mirrors).await;
    blue.assert_running();

    let mut green = Server::start(root, "green", &green_mirrors).await;
    blue.assert_running();

    // The hook is its own process inside blue's mirrors dir, spawned while
    // blue holds the lock on it; green's clone below shows it wrote the bucket.
    let work = Work::new().await;
    let pushed = work.commit(&[("a.txt", "one\n")], "first").await;
    let url = format!(
        "http://alice:{}@127.0.0.1:{}/{REPO}",
        PASSWORD.replace(' ', "%20"),
        blue.web_port
    );
    git(work.path(), &["push", &url, "main"]).await;
    run_command(root, &["migrate"]);
    run_command(root, &["fsck"]);

    blue.signal("-TERM");
    blue.wait_exit(Duration::from_secs(30)).await;
    let mut next = Server::start(root, "blue", &blue_mirrors).await;
    green.assert_running();

    let url = format!(
        "http://alice:{}@127.0.0.1:{}/{REPO}",
        PASSWORD.replace(' ', "%20"),
        green.web_port
    );
    let clone = tempfile::tempdir().unwrap();
    git(clone.path(), &["clone", "-q", &url, "proj"]).await;
    assert_eq!(git(&clone.path().join("proj"), &["rev-parse", "HEAD"]).await, pushed);

    // SIGKILL runs no exit path: the kernel still drops the lock with the
    // process's file descriptors.
    next.signal("-KILL");
    next.wait_exit(Duration::from_secs(10)).await;
    Server::start(root, "blue", &blue_mirrors).await;
}
