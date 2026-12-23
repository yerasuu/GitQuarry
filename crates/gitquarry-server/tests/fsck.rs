//! `gitquarry fsck` run as the real binary against a local bucket, so what is
//! checked is what an operator gets: which objects `--apply` deletes and
//! which it must leave alone.

use gitquarry_test_support::backend;
use std::path::Path;
use std::process::Command;

const KNOWN: [&str; 5] = [
    "repos/a/refs.json",
    "repos/a/packs.json",
    "repos/a/.conf/config.json",
    "repos/a/objects/pack/pack-abc123.pack",
    "repos/a/objects/pack/pack-abc123.idx",
];
const MARKERS: [&str; 2] = ["repos/a/objects/", "repos/a/.conf/"];
const UNEXPECTED: [&str; 2] = ["repos/a/README.md", "repos/a/objects/pack/junk.txt"];

async fn present(bucket: &Path) -> Vec<String> {
    let b = backend(bucket);
    let mut keys = Vec::with_capacity(KNOWN.len() + MARKERS.len() + UNEXPECTED.len());
    for key in KNOWN.iter().chain(&MARKERS).chain(&UNEXPECTED) {
        // An existing key always carries an etag, even a zero-byte placeholder.
        if b.get(key).await.unwrap().1.is_some() {
            keys.push(key.to_string());
        }
    }
    keys
}

/// Runs the binary and returns what it printed, stdout then stderr.
fn fsck(config: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("fsck")
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn write_config(dir: &Path, bucket: &Path) -> std::path::PathBuf {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    config
}

/// The pack catalog is something gitquarry writes, so a repo holding it
/// beside its manifest and packs is clean, not "unexpected".
#[tokio::test]
async fn a_repo_with_only_known_objects_is_reported_clean() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    {
        let b = backend(&bucket);
        for key in KNOWN {
            b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
    }
    let config = write_config(dir.path(), &bucket);

    let out = fsck(&config, &[]);
    assert!(out.contains("fsck clean"), "{out}");
}

#[tokio::test]
async fn apply_deletes_only_folder_placeholders_and_never_unexpected_data() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    {
        // Dropped before the binary runs: redb holds an exclusive lock.
        let b = backend(&bucket);
        for key in KNOWN.iter().chain(&UNEXPECTED) {
            b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
        for key in MARKERS {
            b.put_cas(key, Vec::new(), None).await.unwrap();
        }
    }
    let config = write_config(dir.path(), &bucket);

    let everything: Vec<String> = KNOWN
        .iter()
        .chain(&MARKERS)
        .chain(&UNEXPECTED)
        .map(|k| k.to_string())
        .collect();

    fsck(&config, &[]);
    assert_eq!(present(&bucket).await, everything, "a dry run deletes nothing");

    fsck(&config, &["--apply"]);
    let kept: Vec<String> = KNOWN.iter().chain(&UNEXPECTED).map(|k| k.to_string()).collect();
    assert_eq!(present(&bucket).await, kept);
}

/// Such a repo is served to nobody, so this is where an operator learns why
/// it vanished.
#[tokio::test]
async fn a_repo_without_its_config_is_reported_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let kept = ["repos/a/refs.json", "repos/a/packs.json"];
    {
        let b = backend(&bucket);
        for key in kept {
            b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
    }
    let config = write_config(dir.path(), &bucket);

    for args in [&[][..], &["--apply"]] {
        let out = fsck(&config, args);
        assert!(!out.contains("fsck clean"), "{out}");
        assert!(out.contains("without a config.json"), "{out}");
        assert!(out.contains("repos/a"), "{out}");
    }
    assert_eq!(present(&bucket).await, kept);
}
