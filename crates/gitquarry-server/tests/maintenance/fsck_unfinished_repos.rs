//! `gitquarry fsck --unfinished-repos` run as the real binary: what an
//! operator sees at each step, and that only the last one deletes.

use gitquarry_core::crypto::Cipher;
use gitquarry_core::crypto::bootstrap::get_or_create_cipher;
use gitquarry_core::domain::unfinished_creation::{MIN_QUIET_SECS, Sighting};
use gitquarry_core::storage::list_all_keys;
use gitquarry_test_support::backend;
use s3db::Entity;
use std::path::{Path, PathBuf};
use std::process::Command;

const UID: &str = "0123456789abcdef0123456789abcdef";

fn fsck(config: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["fsck", "--unfinished-repos"])
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn setup(dir: &Path) -> (PathBuf, PathBuf) {
    let bucket = dir.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    (bucket, config)
}

async fn left(bucket: &Path) -> Vec<String> {
    list_all_keys(backend(bucket).as_ref(), "repos/").await.unwrap()
}

/// Moves the note a day back, which no public call does.
async fn age_note(bucket: &Path, cipher: &Cipher) {
    let b = backend(bucket);
    let (noted, etag) = Sighting::COLLECTION
        .get::<Sighting>(b.as_ref(), cipher, UID)
        .await
        .unwrap();
    let mut noted = noted.expect("--apply noted nothing");
    noted.since -= MIN_QUIET_SECS;
    let _ = Sighting::COLLECTION
        .put(b.as_ref(), cipher, UID, &noted, etag.as_deref())
        .await
        .unwrap();
}

#[tokio::test]
async fn deleting_takes_two_applies_a_day_apart() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, config) = setup(dir.path());
    // Each backend is dropped before the binary runs: redb locks the bucket.
    let cipher = {
        let b = backend(&bucket);
        let cipher = get_or_create_cipher(b.as_ref(), "hunter2").await.unwrap();
        for tail in ["objects/pack/pack-1.idx", "objects/pack/pack-1.pack"] {
            let key = format!("repos/{UID}/{tail}");
            let _ = b.put_cas(&key, b"data".to_vec(), None).await.unwrap();
        }
        cipher
    };
    let planted = left(&bucket).await;
    assert_eq!(planted.len(), 2);

    for (args, says) in [
        (&[][..], "not noted yet"),
        (&["--apply"][..], "may still be under way"),
        (&["--apply"][..], "may still be under way"),
    ] {
        let (ok, out) = fsck(&config, args);
        assert!(ok && out.contains(UID) && out.contains(says), "{args:?}: {out}");
        assert_eq!(left(&bucket).await, planted, "{args:?}");
    }

    age_note(&bucket, &cipher).await;
    let (ok, out) = fsck(&config, &[]);
    assert!(ok && out.contains("--apply deletes it"), "{out}");
    assert_eq!(left(&bucket).await, planted, "a dry run deleted it");
    let (ok, out) = fsck(&config, &["--apply"]);
    assert!(ok && out.contains("1 unfinished repo(s) deleted"), "{out}");
    assert_eq!(left(&bucket).await, Vec::<String>::new());
}

#[tokio::test]
async fn what_holds_issues_is_listed_as_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, config) = setup(dir.path());
    {
        let b = backend(&bucket);
        get_or_create_cipher(b.as_ref(), "hunter2").await.unwrap();
        for tail in ["issues/1.json", "objects/pack/pack-1.pack"] {
            let key = format!("repos/{UID}/{tail}");
            let _ = b.put_cas(&key, b"data".to_vec(), None).await.unwrap();
        }
    }
    let planted = left(&bucket).await;

    for args in [&[][..], &["--apply"]] {
        let (ok, out) = fsck(&config, args);
        assert!(ok && out.contains(UID) && out.contains("never deleted here"), "{out}");
        assert_eq!(left(&bucket).await, planted, "{args:?}");
    }
}

#[test]
fn it_does_not_combine_with_the_other_checks() {
    let dir = tempfile::tempdir().unwrap();
    let (_bucket, config) = setup(dir.path());
    for other in ["--git", "--archived-credentials", "--inherited-data"] {
        let (ok, out) = fsck(&config, &[other]);
        assert!(!ok && out.contains("doesn't combine"), "{other}: {out}");
    }
}
