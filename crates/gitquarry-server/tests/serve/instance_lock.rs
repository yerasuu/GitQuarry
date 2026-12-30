//! Two `gitquarry` servers on one host, the blue/green handover: one bucket,
//! one mirrors dir per instance. A second server on a mirrors dir another
//! one holds refuses to start until the holder exits, however it exits; one
//! on its own dir starts beside it; the pre-receive hook and the one-shot
//! commands never take the lock, and those commands lose nothing of what the
//! server writes meanwhile, also on a `redb` bucket, one file for them all.

use gitquarry_core::app::AppContext;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::module_process::{free_port, listens};
use gitquarry_test_support::{PASSWORD, Work, git};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The server derives its key before it serves or fails: seconds of CPU in a
/// debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/proj";
const HELD: &str = "another gitquarry instance is using the mirrors directory";

/// `extra` is appended to the bucket's section.
async fn seed(root: &Path, extra: &str) -> PathBuf {
    seed_on(root, "files", extra).await
}

async fn seed_on(root: &Path, engine: &str, extra: &str) -> PathBuf {
    let bucket = root.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config_path = root.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config_path,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = {engine:?}\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n{extra}",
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
/// process, and its log is printed then.
struct Server {
    child: Child,
    web_port: u16,
    ssh_port: u16,
    log: PathBuf,
}

impl Server {
    fn spawn(root: &Path, colour: &str, mirrors: &Path) -> Self {
        let (web_port, ssh_port) = (free_port(), free_port());
        let log = root.join(format!("{colour}-{web_port}.log"));
        let child = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("--web-bind")
            .arg(format!("127.0.0.1:{web_port}"))
            .arg("--ssh-bind")
            .arg(format!("127.0.0.1:{ssh_port}"))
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
        Server {
            child,
            web_port,
            ssh_port,
            log,
        }
    }

    async fn start(root: &Path, colour: &str, mirrors: &Path) -> Self {
        // A process that ignores free_port's claim can still take the
        // port before the child binds it; when the child dies at startup,
        // re-pick and relaunch instead of failing the test.
        let mut last = String::new();
        for attempt in 0..4 {
            let mut server = Self::spawn(root, colour, mirrors);
            let deadline = Instant::now() + STARTUP;
            let mut came_up = true;
            let pid = server.child.id();
            while !(listens(pid, server.web_port) && listens(pid, server.ssh_port)) {
                if let Some(status) = server.child.try_wait().unwrap() {
                    came_up = false;
                    last = format!("{colour} exited ({status}) at startup:\n{}", server.log());
                    break;
                }
                assert!(Instant::now() < deadline, "{colour} never listened:\n{}", server.log());
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if came_up {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(100 * (attempt as u64 + 1))).await;
        }
        panic!("{colour} never came up on any port:\n{last}");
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
        // A client that got a 500 can't say why; only the server's log can.
        if std::thread::panicking() {
            eprintln!("the server's log:\n{}", self.log());
        }
    }
}

async fn assert_refused(root: &Path, colour: &str, mirrors: &Path) {
    let mut refused = Server::spawn(root, colour, mirrors);
    let status = refused.wait_exit(STARTUP).await;
    assert!(!status.success());
    let log = refused.log();
    assert!(log.contains(HELD), "no lock message in:\n{log}");
    assert!(log.contains("--mirrors-dir per instance"), "no advice in:\n{log}");
    assert!(log.contains(&mirrors.display().to_string()), "no path in:\n{log}");
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gitquarry"));
    command
        .args(args)
        .env("GITQUARRY_CONFIG", root.join("gitquarry.toml"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CACHE_HOME", root.join("cache-blue"))
        .env("NO_COLOR", "1");
    command
}

fn run_command(root: &Path, args: &[&str]) {
    let out = command(root, args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?} failed beside a running server:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The inodes of the directories s3db made under `cache`, one per running
/// server. By inode, since one that was emptied and made again is another.
fn caches_in(cache: &Path) -> Vec<u64> {
    std::fs::read_dir(cache)
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap())
        .filter(std::fs::Metadata::is_dir)
        .map(|dir| dir.ino())
        .collect()
}

const DISK_CACHE: &str = "[buckets.main.resilience.cache.backing]\nkind = \"disk\"\n";

/// A relative cache dir lands under each instance's own `$XDG_CACHE_HOME`:
/// green starting next to blue, or a one-shot command run beside it, never
/// empties blue's cache.
#[tokio::test]
async fn each_instance_keeps_its_own_disk_cache() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    seed(root, &format!("{DISK_CACHE}dir = \"s3db\"\n")).await;
    let cache_of = |colour: &str| root.join(format!("cache-{colour}/gitquarry/s3db-cache/main/s3db"));

    let mut blue = Server::start(root, "blue", &root.join("mirrors-blue")).await;
    let blue_cache = caches_in(&cache_of("blue"));
    assert_eq!(blue_cache.len(), 1, "{}", blue.log());

    let green = Server::start(root, "green", &root.join("mirrors-green")).await;
    assert_eq!(caches_in(&cache_of("green")).len(), 1, "{}", green.log());
    run_command(root, &["migrate"]);
    blue.assert_running();
    assert_eq!(caches_in(&cache_of("blue")), blue_cache, "blue's cache was emptied");
}

/// A cache of its own per start, of up to `max_bytes`: one left behind by each
/// stop would stay for good, unless the next server uses the same directory.
#[tokio::test]
async fn a_clean_stop_deletes_the_disk_cache() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let cache = root.join("s3db");
    seed(root, &format!("{DISK_CACHE}dir = {:?}\n", cache.to_string_lossy())).await;

    let mut server = Server::start(root, "blue", &root.join("mirrors")).await;
    assert_eq!(caches_in(&cache).len(), 1, "{}", server.log());
    server.signal("-TERM");
    let status = server.wait_exit(Duration::from_secs(30)).await;
    assert!(status.success(), "{status}:\n{}", server.log());
    assert_eq!(caches_in(&cache), Vec::<u64>::new(), "{}", server.log());
}

/// Two instances pointed at one absolute cache dir: the second one refuses
/// instead of emptying the first one's cache.
#[tokio::test]
async fn a_second_server_on_one_cache_dir_refuses() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let shared = root.join("shared-cache");
    seed(root, &format!("{DISK_CACHE}dir = {:?}\n", shared.to_string_lossy())).await;

    let mut blue = Server::start(root, "blue", &root.join("mirrors-blue")).await;
    let blue_cache = caches_in(&shared);
    assert_eq!(blue_cache.len(), 1, "{}", blue.log());
    let mut green = Server::spawn(root, "green", &root.join("mirrors-green"));
    assert!(!green.wait_exit(STARTUP).await.success());
    let log = green.log();
    assert!(
        log.contains("another gitquarry instance is using the s3db cache directory"),
        "no lock message in:\n{log}"
    );
    assert!(log.contains(&shared.display().to_string()), "no path in:\n{log}");
    blue.assert_running();
    assert_eq!(caches_in(&shared), blue_cache, "blue's cache was emptied");
}

#[tokio::test]
async fn a_second_server_on_one_mirrors_dir_refuses_until_the_holder_exits() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    seed(root, "").await;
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

/// Every command that writes, run over and over beside a server that takes
/// pushes, one of them killed each time wherever it was.
#[tokio::test(flavor = "multi_thread")]
async fn no_push_is_lost_to_the_commands_run_beside_the_server() {
    const PUSHES: usize = 12;
    for engine in ["redb", "files"] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        seed_on(root, engine, "").await;
        let mut server = Server::start(root, "blue", &root.join("mirrors")).await;
        let url = format!(
            "http://alice:{}@127.0.0.1:{}/{REPO}",
            PASSWORD.replace(' ', "%20"),
            server.web_port
        );
        let work = Work::new().await;
        work.commit(&[("a.txt", "0\n")], "first").await;
        git(work.path(), &["push", "-q", &url, "main"]).await;

        let stop = Arc::new(AtomicBool::new(false));
        let commands = tokio::task::spawn_blocking({
            let (root, stop) = (root.to_path_buf(), Arc::clone(&stop));
            move || {
                let mut rounds: u64 = 0;
                while !stop.load(Ordering::SeqCst) || rounds == 0 {
                    for args in [
                        &["migrate", "--apply"][..],
                        &["fsck", "--apply"],
                        &["fsck", "--git"],
                        &["fsck", "--archived-credentials", "--apply"],
                        &["fsck", "--revoked-token-copies", "--apply"],
                        &["fsck", "--unfinished-repos", "--apply"],
                        &["repack", REPO, "--apply"],
                        &["migrate", "--contract", "--apply", "--previous-release-retired"],
                    ] {
                        run_command(&root, args);
                    }
                    let token = root.join(format!("token-{rounds}"));
                    run_command(&root, &["rotate", "internal-token", "--out", token.to_str().unwrap()]);
                    let mut killed = command(&root, &["repack", REPO, "--apply"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap();
                    std::thread::sleep(Duration::from_millis(100 * (rounds % 10 + 1)));
                    let _ = killed.kill();
                    killed.wait().unwrap();
                    rounds += 1;
                }
            }
        });
        let mut pushed = Vec::new();
        for n in 0..PUSHES {
            let branch = format!("beside-{n}");
            git(work.path(), &["checkout", "-q", "-b", &branch]).await;
            pushed.push(work.commit(&[("a.txt", &format!("{n}\n"))], &branch).await);
            git(work.path(), &["push", "-q", &url, &branch]).await;
        }
        stop.store(true, Ordering::SeqCst);
        commands.await.unwrap();
        server.assert_running();

        run_command(root, &["fsck", "--git"]);
        server.signal("-TERM");
        server.wait_exit(Duration::from_secs(30)).await;
        let next = Server::start(root, "blue", &root.join("mirrors-next")).await;
        let url = format!(
            "http://alice:{}@127.0.0.1:{}/{REPO}",
            PASSWORD.replace(' ', "%20"),
            next.web_port
        );
        let clone = tempfile::tempdir().unwrap();
        git(clone.path(), &["clone", "-q", "--mirror", &url, "proj"]).await;
        for (n, sha) in pushed.iter().enumerate() {
            let branch = format!("refs/heads/beside-{n}");
            let stored = git(&clone.path().join("proj"), &["rev-parse", &branch]).await;
            assert_eq!(stored, *sha, "{engine}: {branch}");
        }
    }
}
