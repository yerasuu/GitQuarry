//! `gitquarry backfill-repo-index` run as the real binary against a local
//! bucket that refuses some of its writes.

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, settings};
use gitquarry_test_support::files_backend;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

fn backfill(config: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["backfill-repo-index", "--apply"])
        .env("GITQUARRY_CONFIG", config)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

/// A public repo of alice's, granted to her, that no index knows about.
async fn unindexed_repo(backend: &Arc<dyn Backend>, cipher: &Cipher) -> (Uid, User) {
    let repo = Uid::new();
    let alice = User {
        uid: Uid::new(),
        username: "alice".to_string(),
        repos: [(repo.clone(), Permission::Owner)].into(),
        ..Default::default()
    };
    access::put_user(backend.as_ref(), cipher, &alice, None).await.unwrap();
    let config = RepoConfig {
        full_name: "alice/proj".to_string(),
        visibility: Visibility::Public,
        owner: Some(OwnerRef::User(alice.uid.clone())),
        ..Default::default()
    };
    settings::put_repo_config(backend.as_ref(), repo.as_str(), &config, None, cipher)
        .await
        .unwrap();
    let refs = format!("repos/{repo}/refs.json");
    backend.put_cas(&refs, b"data".to_vec(), None).await.unwrap();
    (repo, alice)
}

fn log_of(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Each index in turn loses an entry that can't be written back, because a
/// directory sits where it goes: the command must say so and fail, not claim
/// the indexes are rebuilt, and finish the job once the bucket takes the write.
#[tokio::test]
async fn an_entry_that_cannot_be_written_fails_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    let backend = files_backend(&bucket);
    let cipher = bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
        .await
        .unwrap();
    let (repo, alice) = unindexed_repo(&backend, &cipher).await;
    let out = backfill(&config);
    assert!(out.status.success(), "{}", log_of(&out));

    for entry in [
        format!("repo-owner/user/{}/{repo}.json", alice.uid),
        format!("repo-visible/{repo}.json"),
        format!("repo-permission/{repo}/{}.json", alice.uid),
        // URL-safe base64 of "alice/proj".
        "repo-name/YWxpY2UvcHJvag.json".to_string(),
    ] {
        let key = format!(".conf/index/{entry}");
        let path = bucket.join(&key);
        assert!(path.is_file(), "{entry} not written");
        backend.delete(&key).await.unwrap();
        std::fs::create_dir(&path).unwrap();

        let out = backfill(&config);
        let log = log_of(&out);
        assert!(!out.status.success(), "{entry}: {log}");
        assert!(!log.contains("indexes rebuilt"), "{entry}: {log}");

        std::fs::remove_dir(&path).unwrap();
        let out = backfill(&config);
        assert!(out.status.success(), "{entry}: {}", log_of(&out));
        assert!(path.is_file(), "{entry} not written once it could be");
    }
}
