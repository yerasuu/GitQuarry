//! The real binary against a bucket whose reader floor is above or at its
//! own data revision: the server and `gitquarry migrate` refuse the first
//! without writing, and start on the second as they always did. `gitquarry
//! backup` treats a replica below the bucket's floor as the way back it may be.

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::migrations::{
    self, CURRENT_DATA_VERSION, DataVersion, PREVIOUS_RELEASE_REVISION, STREAM_READER_FLOOR,
};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, list_all_keys};
use gitquarry_test_support::backend;
use gitquarry_test_support::module_process::{free_port, listens};
use s3db::Singleton;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSPHRASE: &str = "hunter2";

/// The server derives its key before it reads the floor or listens: seconds of
/// CPU in a debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

async fn contents(backend: &Arc<dyn Backend>) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for key in list_all_keys(backend.as_ref(), "").await.unwrap() {
        let bytes = backend.get(&key).await.unwrap().0;
        out.push((key, bytes));
    }
    out
}

/// A bucket with an admin (so the server skips the first-run wizard) and
/// the given floor. Returns the config path and the bucket's contents.
async fn bucket_with_floor(dir: &Path, min_reader: u32) -> (PathBuf, Vec<(String, Vec<u8>)>) {
    bucket_at(dir, CURRENT_DATA_VERSION, min_reader).await
}

async fn bucket_at(dir: &Path, version: u32, min_reader: u32) -> (PathBuf, Vec<(String, Vec<u8>)>) {
    let bucket = dir.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    // Dropped before the binary runs: redb holds an exclusive lock.
    let backend = backend(&bucket);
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
    let state = DataVersion {
        version,
        min_reader,
        ..Default::default()
    };
    let _ = Singleton::new(".conf/data-version.json")
        .put(backend.as_ref(), &cipher, &state, None)
        .await
        .unwrap();
    let before = contents(&backend).await;
    (config, before)
}

async fn contents_of(dir: &Path) -> Vec<(String, Vec<u8>)> {
    contents(&backend(&dir.join("bucket"))).await
}

fn serve(dir: &Path, config: &Path, (web_port, ssh_port): (u16, u16), stderr: Stdio) -> Child {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("--web-bind")
        .arg(format!("127.0.0.1:{web_port}"))
        .arg("--ssh-bind")
        .arg(format!("127.0.0.1:{ssh_port}"))
        .arg("--mirrors-dir")
        .arg(dir.join("mirrors"))
        .env("GITQUARRY_CONFIG", config)
        .env("NO_COLOR", "1")
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap()
}

/// `None` if it was still running at the deadline (and has been killed).
async fn exit_within(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether the server gets to listen on both its ports. Relaunched when it
/// ends first: another process can take a port between the pick and the bind.
async fn comes_up(dir: &Path, config: &Path) -> bool {
    for _ in 0..4 {
        let (web, ssh) = (free_port(), free_port());
        let mut server = serve(dir, config, (web, ssh), Stdio::null());
        let deadline = Instant::now() + STARTUP;
        let pid = server.id();
        loop {
            let listening = listens(pid, web) && listens(pid, ssh);
            if listening || Instant::now() > deadline {
                // Killed here rather than by the caller's assert, so a failure
                // doesn't leave it running.
                let _ = server.kill();
                server.wait().unwrap();
                return listening;
            }
            if server.try_wait().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    false
}

fn assert_names_the_floor(log: &str, wanted: u32) {
    for part in [
        format!("data revision {wanted} or later"),
        format!("reads up to data revision {CURRENT_DATA_VERSION}"),
        "nothing was written".to_string(),
    ] {
        assert!(log.contains(&part), "missing {part:?} in:\n{log}");
    }
}

#[tokio::test]
async fn a_floor_above_the_binary_stops_startup_and_migrate_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = CURRENT_DATA_VERSION + 1;
    let (config, before) = bucket_with_floor(dir.path(), wanted).await;

    for args in [&["migrate"][..], &["migrate", "--apply"][..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .args(args)
            .env("GITQUARRY_CONFIG", &config)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?} accepted the bucket");
        assert_names_the_floor(&String::from_utf8_lossy(&out.stderr), wanted);
    }

    let mut server = serve(dir.path(), &config, (free_port(), free_port()), Stdio::piped());
    let status = exit_within(&mut server, STARTUP)
        .await
        .expect("the server kept running over a bucket it can't read");
    assert!(!status.success());
    let mut log = String::new();
    std::io::Read::read_to_string(&mut server.stderr.take().unwrap(), &mut log).unwrap();
    assert_names_the_floor(&log, wanted);

    assert_eq!(contents_of(dir.path()).await, before);
}

#[tokio::test]
async fn a_floor_the_binary_meets_starts_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = bucket_with_floor(dir.path(), CURRENT_DATA_VERSION).await;

    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("migrate")
        .env("GITQUARRY_CONFIG", &config)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let log = String::from_utf8_lossy(&out.stderr);
    let line = format!("reader floor {CURRENT_DATA_VERSION}");
    assert!(log.contains(&line), "missing {line:?} in:\n{log}");

    assert!(
        comes_up(dir.path(), &config).await,
        "the server didn't start over a bucket whose floor it meets"
    );
}

/// One damaged repo must not keep every other one offline while the migration
/// that reads them all is pending.
#[tokio::test]
async fn a_repo_config_that_cannot_be_read_does_not_stop_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = bucket_at(dir.path(), 2, 0).await;
    {
        let backend = backend(&dir.path().join("bucket"));
        for key in ["repos/damaged/refs.json", "repos/damaged/.conf/config.json"] {
            let _ = backend
                .put_cas(key, b"not a sealed record".to_vec(), None)
                .await
                .unwrap();
        }
    }

    assert!(
        comes_up(dir.path(), &config).await,
        "one damaged repo stopped the start"
    );
}

#[tokio::test]
async fn a_backup_raises_a_replicas_floor_only_when_told_to() {
    let dir = tempfile::tempdir().unwrap();
    let (config, live) = bucket_with_floor(dir.path(), STREAM_READER_FLOOR).await;
    let replica = dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    let before = {
        let replica = backend(&replica);
        let (_, key) = live.iter().find(|(key, _)| key == ".conf/encryption.json").unwrap();
        let _ = replica
            .put_cas(".conf/encryption.json", key.clone(), None)
            .await
            .unwrap();
        let cipher = bootstrap::open_cipher(replica.as_ref(), PASSPHRASE).await.unwrap();
        migrations::raise_reader_floor(replica.as_ref(), &cipher, PREVIOUS_RELEASE_REVISION)
            .await
            .unwrap();
        contents(&replica).await
    };
    let dest = format!("path:{}", replica.display());
    let backup = |flag: Option<&str>| {
        Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .args(["backup", "--dest", &dest])
            .args(flag)
            .env("GITQUARRY_CONFIG", &config)
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    };

    let refused = backup(None);
    let log = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{log}");
    assert!(log.contains("--raise-replica-floor"), "{log}");
    assert_eq!(contents(&backend(&replica)).await, before);

    for flag in [Some("--raise-replica-floor"), None] {
        let out = backup(flag);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let replica = backend(&replica);
    let cipher = bootstrap::open_cipher(replica.as_ref(), PASSPHRASE).await.unwrap();
    let stored = migrations::stored_version(replica.as_ref(), &cipher).await.unwrap();
    assert_eq!(stored.min_reader, STREAM_READER_FLOOR);
}
