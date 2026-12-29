//! The binary over a bucket that takes no writes: a server that ignores conditional
//! writes, which would lose updates, or credentials that may only read.

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::module_process::{free_port, listens};
use gitquarry_test_support::private_file;
use s3db::BackendConfig;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

const PASSPHRASE: &str = "hunter2";
const WARNING: &str = "a test write to the bucket failed";
/// How long the log has to stay silent for the warning not to be coming.
const WARNING_WAIT: Duration = Duration::from_secs(5);

/// The server derives its key before it serves or fails: seconds of CPU in a
/// debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

fn config(dir: &Path, endpoint: &FakeS3) -> PathBuf {
    let path = dir.join("gitquarry.toml");
    let url = endpoint.params().endpoint_url.unwrap();
    let text = format!(
        "[buckets.main]\ndriver = \"s3\"\nbucket = \"bucket\"\nregion = \"us-east-1\"\nendpoint_url = \"{url}\"\n\
         access_key_id = \"id\"\nsecret_access_key = \"secret\"\npath_style = true\nallow_insecure_http = true\n\
         passphrase = \"{PASSPHRASE}\"\n"
    );
    private_file::write_private(&path, text).unwrap();
    path
}

fn gitquarry(dir: &Path, config: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gitquarry"));
    command
        .env("GITQUARRY_CONFIG", config)
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("NO_COLOR", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_bucket_that_ignores_conditional_writes_is_refused_saying_so() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    endpoint.ignore_put_conditions();
    let config = config(dir.path(), &endpoint);

    let binds = ["--web-bind", "127.0.0.1:0", "--ssh-bind", "127.0.0.1:0"];
    for args in [&["init"][..], &binds] {
        let ended = gitquarry(dir.path(), &config).args(args).output();
        let output = tokio::time::timeout(STARTUP, ended).await.unwrap().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {stderr}");
        assert!(
            stderr.contains("doesn't honour conditional writes"),
            "{args:?}: {stderr}"
        );
        assert!(!stderr.contains("couldn't reach"), "{args:?}: {stderr}");
        assert!(endpoint.stored(bootstrap::ENCRYPTION_META_KEY).is_none(), "{args:?}");
    }
}

struct Server {
    process: Child,
    web: u16,
    ssh: u16,
}

impl Server {
    fn start(dir: &Path, config: &Path) -> Self {
        let (web, ssh) = (free_port(), free_port());
        let process = gitquarry(dir, config)
            .args(["--web-bind", &format!("127.0.0.1:{web}")])
            .args(["--ssh-bind", &format!("127.0.0.1:{ssh}")])
            .arg("--mirrors-dir")
            .arg(dir.join("mirrors"))
            .spawn()
            .unwrap();
        Server { process, web, ssh }
    }

    /// Everything logged until both listeners are up.
    async fn serving(&mut self) -> String {
        let (pid, web, ssh) = (self.process.id().unwrap(), self.web, self.ssh);
        let mut log = BufReader::new(self.process.stderr.as_mut().unwrap()).lines();
        let mut seen = String::new();
        let up = async {
            while !(listens(pid, web) && listens(pid, ssh)) {
                // Silence is no failure: the listeners may be up without a word.
                if let Ok(next) = tokio::time::timeout(Duration::from_millis(50), log.next_line()).await {
                    match next {
                        Ok(Some(line)) => seen += &format!("{line}\n"),
                        Ok(None) => panic!("the server stopped: {seen}"),
                        Err(error) => panic!("couldn't read the server's log: {error}; {seen}"),
                    }
                }
            }
            // Written from a task of its own, before or after.
            while !seen.contains(WARNING) {
                match tokio::time::timeout(WARNING_WAIT, log.next_line()).await {
                    Ok(Ok(Some(line))) => seen += &format!("{line}\n"),
                    _ => break,
                }
            }
        };
        tokio::time::timeout(STARTUP, up).await.unwrap();
        seen
    }
}

/// Serves a bucket with an admin, and again once `break_writes` is done with it,
/// expecting a warning that says `cause` from that one only.
async fn serves_and_warns(break_writes: fn(&FakeS3), cause: &str) {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let config = config(dir.path(), &endpoint);
    {
        let backend = gitquarry_config::open_bucket(&BackendConfig::S3(endpoint.params())).unwrap();
        let cipher = bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap();
        let root = User {
            uid: Uid::new(),
            username: "root".to_string(),
            is_admin: true,
            ..Default::default()
        };
        let _ = access::put_user(backend.as_ref(), &cipher, &root, None).await.unwrap();
    }
    // It also stores what a server can't start without, such as its ssh host keys.
    let mut healthy = Server::start(dir.path(), &config);
    let log = healthy.serving().await;
    assert!(!log.contains(WARNING), "{log}");
    healthy.process.kill().await.unwrap();

    break_writes(&endpoint);
    let mut server = Server::start(dir.path(), &config);
    let log = server.serving().await;
    let warning = log.lines().find(|line| line.contains(WARNING));
    assert!(warning.is_some_and(|line| line.contains(cause)), "{log}");
    assert!(server.process.try_wait().unwrap().is_none(), "{log}");
}

/// As after an upgrade over a bucket that worked, or seemed to.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_on_a_bucket_that_ignores_conditional_writes_serves_and_warns() {
    serves_and_warns(FakeS3::ignore_put_conditions, "doesn't honour conditional writes").await;
}

/// A replica that is only there to be read.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_with_read_only_credentials_serves_and_warns() {
    serves_and_warns(
        FakeS3::refuse_writes,
        "write and delete access to .conf/s3-delete-probe/",
    )
    .await;
}
