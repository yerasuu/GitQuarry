//! The binary over a bucket that takes no writes: a server that ignores conditional
//! writes, which would lose updates, or credentials that may only read.

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::migrations::{Step, run_pending};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::module_process::{free_port, listens};
use gitquarry_test_support::private_file;
use s3db::BackendConfig;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const PASSPHRASE: &str = "hunter2";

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

/// Starts the server over a bucket with an admin once `break_writes` is done with it,
/// expecting a warning that says `cause` and then a server that listens.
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
        // A pending migration stops the start by itself when it can't be written.
        let _ = run_pending(&backend, &Arc::new(cipher), Step::Contract).await.unwrap();
    }
    break_writes(&endpoint);

    let web = free_port();
    let mut server = gitquarry(dir.path(), &config)
        .args(["--web-bind", &format!("127.0.0.1:{web}")])
        .args(["--ssh-bind", &format!("127.0.0.1:{}", free_port())])
        .arg("--mirrors-dir")
        .arg(dir.path().join("mirrors"))
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(server.stderr.take().unwrap()).lines();
    let warning = tokio::time::timeout(STARTUP, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("a test write to the bucket failed") {
                return line;
            }
        }
        panic!("{cause}: the server stopped, or never said that the bucket takes no writes");
    })
    .await
    .unwrap();
    assert!(warning.contains(cause), "{warning}");

    tokio::time::timeout(STARTUP, async {
        while !listens(server.id().expect("still running"), web) {
            assert!(server.try_wait().unwrap().is_none(), "{cause}: the server stopped");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    server.kill().await.unwrap();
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
