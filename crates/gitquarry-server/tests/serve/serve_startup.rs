//! `gitquarry` startup as the real binary over a bucket that already has an
//! admin, so it goes straight to serving instead of the first-run wizard.

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::backend;
use gitquarry_test_support::module_process::free_port;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PASSPHRASE: &str = "hunter2";

/// The server derives its key before it serves or fails: seconds of CPU in a
/// debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

/// Starting on defaults would quietly drop whatever the operator configured
/// in `.conf/global.json` until the next restart.
#[tokio::test]
async fn an_unreadable_bucket_config_fails_startup_instead_of_using_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    {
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
        let _ = backend
            .put_cas(".conf/global.json", b"not a sealed object".to_vec(), None)
            .await
            .unwrap();
    }

    let mut server = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("--web-bind")
        .arg(format!("127.0.0.1:{}", free_port()))
        .arg("--ssh-bind")
        .arg(format!("127.0.0.1:{}", free_port()))
        .arg("--mirrors-dir")
        .arg(dir.path().join("mirrors"))
        .env("GITQUARRY_CONFIG", &config)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STARTUP;
    let status = loop {
        if let Some(status) = server.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            server.kill().unwrap();
            server.wait().unwrap();
            break None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let status = status.expect("the server kept running on default settings");
    assert!(!status.success());
}

/// A volume an image that ran as root wrote stays root-owned when an image
/// running as uid 10001 mounts it; the start must name the fix, not fail a
/// later push with a bare EACCES.
#[tokio::test]
async fn an_unwritable_mirrors_dir_fails_startup_naming_the_fix() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    {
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
    }
    let mirrors = dir.path().join("mirrors");
    std::fs::create_dir(&mirrors).unwrap();
    std::fs::set_permissions(&mirrors, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(mirrors.join("probe"), b"").is_ok() {
        // Running as root: permissions don't bind, nothing to show.
        return;
    }

    let output = tokio::time::timeout(
        STARTUP,
        tokio::process::Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("--web-bind")
            .arg(format!("127.0.0.1:{}", free_port()))
            .arg("--ssh-bind")
            .arg(format!("127.0.0.1:{}", free_port()))
            .arg("--mirrors-dir")
            .arg(&mirrors)
            .env("GITQUARRY_CONFIG", &config)
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("the server kept running on an unwritable mirrors dir")
    .unwrap();
    std::fs::set_permissions(&mirrors, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("is not writable by the user this server runs as") && stderr.contains("chown -R 10001:10001"),
        "{stderr}"
    );
}
