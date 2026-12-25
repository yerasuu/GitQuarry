//! The environment the real binary hands the git processes it starts, read
//! from a hook inside a mirror: a server whose bucket passphrase is an `env:`
//! source still takes pushes, and a secret in its environment that its config
//! doesn't name never reaches git or anything git runs.

use gitquarry_core::app::AppContext;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::module_process::{free_port, listens};
use gitquarry_test_support::{PASSWORD, Work, git};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The server derives its key before it serves or fails: seconds of CPU in a
/// debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

const PASSPHRASE: &str = "hunter2";
const PASSPHRASE_VAR: &str = "GITQUARRY_TEST_CHILD_ENV_PASSPHRASE";
const STRAY_VAR: &str = "GITQUARRY_TEST_CHILD_ENV_STRAY";
const STRAY: &str = "stray-secret-7f3a9c";

fn bucket_config(bucket: &Path, passphrase: &str) -> String {
    format!(
        "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {passphrase:?}\n",
        bucket.to_string_lossy()
    )
}

/// `alice/proj`, empty and owned by alice, in a `files` bucket under `root`.
/// Seeded with a literal passphrase, after which the config is rewritten to
/// read the same one from [`PASSPHRASE_VAR`]: this process never has it set.
async fn seed(root: &Path) {
    let bucket = root.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config_path = root.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(&config_path, bucket_config(&bucket, PASSPHRASE)).unwrap();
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
        exe_path: env!("CARGO_BIN_EXE_gitquarry").into(),
        backend,
        cipher,
        ..gitquarry_test_support::ctx(root)
    };
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&ctx, "alice")
        .await
        .unwrap();
    gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    gitquarry_test_support::private_file::write_private(
        &config_path,
        bucket_config(&bucket, &format!("env:{PASSPHRASE_VAR}")),
    )
    .unwrap();
}

/// The binary, with the passphrase and the stray secret in its environment,
/// killed on drop.
struct Server {
    child: Child,
    web_port: u16,
}

impl Server {
    fn start(root: &Path) -> Self {
        // A process that ignores free_port's claim can still take the
        // port before the child binds it; when the child dies at startup,
        // re-pick and relaunch instead of failing the test.
        let mut last = String::new();
        for attempt in 0..4 {
            match Self::start_once(root) {
                Ok(server) => return server,
                Err(log) => {
                    last = log;
                    std::thread::sleep(Duration::from_millis(100 * (attempt as u64 + 1)));
                }
            }
        }
        panic!("the server never came up on any port:\n{last}");
    }

    fn start_once(root: &Path) -> Result<Self, String> {
        let (web_port, ssh_port) = (free_port(), free_port());
        let child = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("--web-bind")
            .arg(format!("127.0.0.1:{web_port}"))
            .arg("--ssh-bind")
            .arg(format!("127.0.0.1:{ssh_port}"))
            .arg("--mirrors-dir")
            .arg(root.join("mirrors"))
            .args(["--shutdown-unready", "0"])
            .env("GITQUARRY_CONFIG", root.join("gitquarry.toml"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("NO_COLOR", "1")
            .env(PASSPHRASE_VAR, PASSPHRASE)
            .env(STRAY_VAR, STRAY)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(root.join("server.log")).unwrap())
            .spawn()
            .unwrap();
        let mut server = Server { child, web_port };
        let deadline = Instant::now() + STARTUP;
        let pid = server.child.id();
        while !(listens(pid, web_port) && listens(pid, ssh_port)) {
            if let Some(status) = server.child.try_wait().unwrap() {
                return Err(format!(
                    "the server exited ({status}) at startup: {}",
                    std::fs::read_to_string(root.join("server.log")).unwrap_or_default()
                ));
            }
            assert!(Instant::now() < deadline, "never listened");
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(server)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The one mirror the server created under `mirrors`, found by its hook.
fn mirror_dir(mirrors: &Path) -> PathBuf {
    let mut pending = vec![mirrors.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if dir.join("hooks").join("pre-receive").is_file() {
            return dir;
        }
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            }
        }
    }
    panic!("no mirror under {}", mirrors.display());
}

async fn push(root: &Path, work: &Work, url: &str) {
    let out = tokio::process::Command::new("git")
        .current_dir(work.path())
        .args(["push", "-q", url, "main"])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "push failed: {}\nserver log:\n{}",
        String::from_utf8_lossy(&out.stderr),
        std::fs::read_to_string(root.join("server.log")).unwrap_or_default()
    );
}

#[tokio::test]
async fn a_push_with_an_env_passphrase_works_and_git_never_sees_an_unnamed_secret() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root).await;
    let _server = Server::start(root);
    let url = format!(
        "http://alice:{}@127.0.0.1:{}/alice/proj",
        PASSWORD.replace(' ', "%20"),
        _server.web_port
    );
    let work = Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    push(root, &work, &url).await;

    let dump = root.join("hook-env");
    let hook = mirror_dir(&root.join("mirrors")).join("hooks").join("post-receive");
    std::fs::write(&hook, format!("#!/bin/sh\nenv > '{}'\n", dump.display())).unwrap();
    let mut perms = std::fs::metadata(&hook).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&hook, perms).unwrap();
    work.commit(&[("a.txt", "two\n")], "second").await;
    push(root, &work, &url).await;

    let head = git(work.path(), &["rev-parse", "main"]).await;
    let remote = git(work.path(), &["ls-remote", &url, "refs/heads/main"]).await;
    assert!(remote.starts_with(&head), "{remote}");
    let env = std::fs::read_to_string(&dump).unwrap();
    assert!(!env.contains(STRAY), "{env}");
    assert!(!env.contains(STRAY_VAR), "{env}");
    assert!(env.lines().any(|l| l.starts_with("GITQUARRY_REPO_UID=")), "{env}");
}
