//! The operator commands against a bucket no server has started on: a mistyped
//! name, or a replica's bucket before its first copy. A data key minted there
//! would stop the real data from ever being replicated into it.

use gitquarry_core::storage::list_all_keys;
use gitquarry_test_support::{backend, private_file};
use std::process::Command;

const UID: &str = "0123456789abcdef0123456789abcdef";

#[tokio::test]
async fn no_operator_command_initializes_a_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.path().join("gitquarry.toml");
    private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();

    for args in [
        "migrate",
        "backfill-repo-index",
        "fsck --git",
        "repack team/proj",
        "backup --dest self",
        "repos list",
        "record-deploy --action deploy --result ok --tag v1.1.0 --previous v1.0.0",
        &format!("recreate-repo-config {UID}"),
        "mirror deletions --repo team/proj",
        "publish-gc",
        "publish-inverse-backfill",
        "publish-inbound-dry-run --repo team/proj --mirror 0123456789abcdef --pr 1 --base main",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .args(args.split(' '))
            .env("GITQUARRY_CONFIG", &config)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args}: {err}");
        assert!(err.contains("has no .conf/encryption.json"), "{args}: {err}");
        let keys = list_all_keys(backend(&bucket).as_ref(), "").await.unwrap();
        assert!(keys.is_empty(), "{args} wrote {keys:?}");
    }
}
