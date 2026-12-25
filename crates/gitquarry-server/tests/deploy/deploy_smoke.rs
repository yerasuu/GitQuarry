//! `scripts/deploy/smoke.sh` against the real binary serving a canary repo
//! over ssh and HTTP: green, pinned and wrong host key, a dead server, the
//! canary branch gone afterwards, no secret in the output, and an instance
//! with its web UI off.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::module_process::{free_port, listens};
use gitquarry_test_support::{PASSWORD, Work};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/canary";
/// Each step's limit, the script's `--timeout`. A step costs the server up to
/// several Argon2id hashes and `git` processes, which on a loaded machine
/// take many times what they do alone.
const STEP_TIMEOUT_SECS: &str = "300";
const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/deploy/smoke.sh");

fn tools_available() -> bool {
    [
        ("ssh", "-V"),
        ("ssh-keygen", "-V"),
        ("ssh-keyscan", "-V"),
        ("git", "--version"),
        ("curl", "--version"),
        ("sh", "-c"),
    ]
    .iter()
    .all(|(tool, arg)| Command::new(tool).arg(arg).output().is_ok())
}

/// A passphrase-less ed25519 key at `path`; returns its public half.
fn keygen(path: &Path) -> String {
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "smoke", "-f"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read_to_string(path.with_extension("pub")).unwrap()
}

/// A `files` bucket holding `alice/canary` with a `main` branch (the
/// canary repo must already have a head: deleting the head branch is
/// refused) and `canary`, a Developer on it with `key_pub` as login key.
async fn seed(root: &Path, key_pub: &str) {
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
        exe_path: env!("CARGO_BIN_EXE_gitquarry").into(),
        backend,
        cipher,
        ..gitquarry_test_support::ctx(root)
    };
    gitquarry_test_support::user(&ctx, "alice", true).await;
    gitquarry_test_support::user(&ctx, "canary", false).await;
    let locale = gitquarry_i18n::Locale::En;
    let _ = gitquarry_core::auth::domain::user::add_pubkey(&ctx, "canary", key_pub.trim(), locale)
        .await
        .unwrap();
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&ctx, "alice")
        .await
        .unwrap();
    let repo = gitquarry_core::domain::repo::create(&ctx, REPO, None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("README", "canary\n")], "seed").await;
    work.push(&repo, "refs/heads/main").await;
    let _ =
        gitquarry_core::auth::domain::user::set_repo_perm(&ctx, "canary", REPO, Some(Permission::Developer), locale)
            .await
            .unwrap();
}

/// The binary, killed on drop if a failed assertion leaves it running.
struct Server {
    child: Child,
    web_port: u16,
    ssh_port: u16,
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
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(root.join("server.log")).unwrap())
            .spawn()
            .unwrap();
        let mut server = Server {
            child,
            web_port,
            ssh_port,
        };
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let pid = server.child.id();
            let ready = listens(pid, web_port)
                && listens(pid, ssh_port)
                && Command::new("curl")
                    .args(["-sf", "--max-time", "10", "-o", "/dev/null"])
                    .arg(format!("{}/_readyz", server.web()))
                    .status()
                    .is_ok_and(|s| s.success());
            if ready {
                return Ok(server);
            }
            if let Some(status) = server.child.try_wait().unwrap() {
                return Err(format!("the server exited ({status}) at startup"));
            }
            assert!(Instant::now() < deadline, "never ready");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn web(&self) -> String {
        format!("http://127.0.0.1:{}", self.web_port)
    }

    fn ssh(&self) -> String {
        format!("127.0.0.1:{}", self.ssh_port)
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Run {
    code: Option<i32>,
    text: String,
}

fn smoke(server: &Server, key: &Path, extra: &[&str]) -> (Run, Duration) {
    let started = Instant::now();
    let out: Output = Command::new("sh")
        .arg(SCRIPT)
        .args(["--web", &server.web(), "--ssh", &server.ssh(), "--repo", REPO])
        .args(["--timeout", STEP_TIMEOUT_SECS])
        .args(extra)
        .env("SMOKE_SSH_KEY", key)
        .env("SMOKE_HTTP_USER", "canary")
        .env("SMOKE_HTTP_PASSWORD", PASSWORD)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (
        Run {
            code: out.status.code(),
            text,
        },
        started.elapsed(),
    )
}

/// Secrets: the HTTP password and the private key's body must never appear.
fn assert_no_secret(run: &Run, key: &Path) {
    assert!(!run.text.contains(PASSWORD), "password leaked:\n{}", run.text);
    for line in std::fs::read_to_string(key).unwrap().lines() {
        if !line.starts_with("-----") {
            assert!(!run.text.contains(line), "private key leaked:\n{}", run.text);
        }
    }
}

/// The branches `canary` can list over ssh, read with a plain git client.
fn remote_branches(server: &Server, key: &Path, dir: &Path) -> String {
    let url = format!("ssh://git@127.0.0.1:{}/{REPO}", server.ssh_port);
    let out = Command::new("git")
        .current_dir(dir)
        .args(["ls-remote", "--heads", &url])
        .env(
            "GIT_SSH_COMMAND",
            format!(
                "ssh -F /dev/null -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
                key.display()
            ),
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_smoke_script_passes_a_good_server_and_fails_a_bad_one() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let key: PathBuf = dir.path().join("canary_key");
    let key_pub = keygen(&key);
    seed(dir.path(), &key_pub).await;
    let mut server = Server::start(dir.path());

    // Green, host key not pinned: warns with the fingerprint.
    let (run, _) = smoke(&server, &key, &[]);
    assert_eq!(run.code, Some(0), "{}", run.text);
    for check in [
        "readyz",
        "ssh-hostkey",
        "ls-remote-ssh",
        "ls-remote-http",
        "push-canary",
        "clone-back",
        "delete-canary",
        "web-login",
        "home-page",
        "repo-page",
    ] {
        assert!(run.text.contains(&format!("PASS {check}\n")), "{check}:\n{}", run.text);
    }
    assert!(run.text.contains("WARN host key not pinned"), "{}", run.text);
    assert_no_secret(&run, &key);
    let branches = remote_branches(&server, &key, dir.path());
    assert!(!branches.contains("deploy-canary"), "left behind:\n{branches}");
    assert!(branches.contains("refs/heads/main"), "{branches}");

    // Pinned to the server's own key: no warning.
    let scanned = Command::new("ssh-keyscan")
        .args(["-p", &server.ssh_port.to_string(), "127.0.0.1"])
        .output()
        .unwrap()
        .stdout;
    let pinned = dir.path().join("pinned");
    std::fs::write(&pinned, scanned).unwrap();
    let (run, _) = smoke(&server, &key, &["--expect-host-key-file", pinned.to_str().unwrap()]);
    assert_eq!(run.code, Some(0), "{}", run.text);
    assert!(!run.text.contains("WARN"), "{}", run.text);

    // Another key than the server's: fails at the host key, before any
    // git call, and the output carries no secret.
    let other = dir.path().join("other");
    keygen(&other);
    let (run, _) = smoke(
        &server,
        &key,
        &["--expect-host-key-file", other.with_extension("pub").to_str().unwrap()],
    );
    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(run.text.contains("FAIL ssh-hostkey"), "{}", run.text);
    assert!(!run.text.contains("PASS ls-remote-ssh"), "{}", run.text);
    assert_no_secret(&run, &key);
    assert!(!remote_branches(&server, &key, dir.path()).contains("deploy-canary"));

    // A server that is gone fails at the first check, without waiting out
    // the step's limit.
    server.stop();
    let (run, took) = smoke(&server, &key, &[]);
    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(run.text.contains("FAIL readyz"), "{}", run.text);
    assert!(!run.text.contains("PASS ssh-hostkey"), "{}", run.text);
    assert!(took < Duration::from_secs(60), "took {took:?}");
    assert_no_secret(&run, &key);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_the_web_ui_passes_only_when_that_is_expected() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let key: PathBuf = dir.path().join("canary_key");
    let key_pub = keygen(&key);
    seed(dir.path(), &key_pub).await;

    let mut server = Server::start(dir.path());
    let (run, _) = smoke(&server, &key, &["--no-web-ui"]);
    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(run.text.contains("FAIL no-web-ui"), "{}", run.text);
    server.stop();

    let config = dir.path().join("gitquarry.toml");
    let with_ui = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{with_ui}\n[web]\nenabled = false\n")).unwrap();
    let server = Server::start(dir.path());
    let (run, _) = smoke(&server, &key, &["--no-web-ui"]);
    assert_eq!(run.code, Some(0), "{}", run.text);
    for check in ["readyz", "ls-remote-ssh", "ls-remote-http", "clone-back", "no-web-ui"] {
        assert!(run.text.contains(&format!("PASS {check}\n")), "{check}:\n{}", run.text);
    }
    assert!(!run.text.contains("home-page"), "{}", run.text);
    assert_no_secret(&run, &key);

    let (run, _) = smoke(&server, &key, &[]);
    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(run.text.contains("FAIL web-login"), "{}", run.text);
}

#[test]
fn bad_usage_exits_two_without_echoing_the_argument() {
    if !tools_available() {
        return;
    }
    let out = Command::new("sh")
        .arg(SCRIPT)
        .args([
            "--web",
            "http://deploy:s3cr3t@127.0.0.1:1",
            "--ssh",
            "127.0.0.1:1",
            "--repo",
            "a/b",
        ])
        .env("SMOKE_SSH_KEY", "/nonexistent")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!text.contains("s3cr3t"), "{text}");
}
