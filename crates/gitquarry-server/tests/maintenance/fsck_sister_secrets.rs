//! `gitquarry fsck` run as the real binary on a bucket that holds secrets
//! shared with sister instances: it deletes the ones no sister is left for,
//! only with `--apply`, and never one it can't open.

use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::{BackendConfig, LocalEngine, LocalParams};
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::storage::{Backend, list_all_keys};
use s3db::{Collection, CompressionStrategy};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const SECRET: &str = "secret-marker-722-never-printed";

#[allow(deprecated)] // The engine this happened on, and still the default one.
const FILES: LocalEngine = LocalEngine::Files;

fn open(dir: &Path, engine: LocalEngine) -> Arc<dyn Backend> {
    let params = LocalParams::new(dir.join("bucket").to_string_lossy(), engine);
    gitquarry_config::open_bucket(&BackendConfig::Local(params)).unwrap()
}

async fn store(b: &dyn Backend, cipher: &Cipher, prefix: &str, name: &str, value: serde_json::Value) {
    let _ = Collection::new_owned(prefix.to_string())
        .put(b, cipher, name, &value, None)
        .await
        .unwrap();
}

/// `sis` and `asked` are in use, the other secrets aren't; the last three
/// can't be told.
async fn seed(b: &dyn Backend) -> Cipher {
    let cipher = bootstrap::get_or_create_cipher(b, PASSPHRASE).await.unwrap();
    for (name, link, peer) in [
        ("sis", "1", Some(json!({"link_id": "1", "sister_confirmed": true}))),
        ("asked", "2", Some(json!({"link_id": "2", "sister_requested": true}))),
        ("gone", "3", None),
        ("ended", "4", Some(json!({"link_id": "4"}))),
        ("relinked", "5", Some(json!({"link_id": "6", "sister_confirmed": true}))),
    ] {
        let secret = json!({"secret": SECRET, "peer_link_id": link});
        store(b, &cipher, ".conf/peer-tokens/", name, secret).await;
        if let Some(mut peer) = peer {
            peer["name"] = json!(name);
            store(b, &cipher, ".conf/peers", name, peer).await;
        }
    }
    let of_alice = json!({"secret": SECRET, "peer_link_id": "3"});
    store(b, &cipher, ".conf/peer-tokens/u-alice", "gone", of_alice).await;

    let of_other = cipher
        .seal(
            ".conf/peer-tokens//other.json",
            SECRET.as_bytes(),
            CompressionStrategy::None,
        )
        .unwrap();
    for (key, body) in [
        (".conf/peer-tokens//garbage.json", b"not sealed".to_vec()),
        (".conf/peer-tokens//moved.json", of_other),
        (".conf/peers/broken.json", b"not sealed".to_vec()),
    ] {
        let _ = b.put_cas(key, body, None).await.unwrap();
    }
    store(b, &cipher, ".conf/peer-tokens/", "broken", json!({"secret": SECRET})).await;
    cipher
}

fn fsck(dir: &Path, engine: &str, args: &[&str]) -> (Option<i32>, String) {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"{engine}\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("fsck")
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
    assert!(!text.contains(SECRET), "a secret reached the output:\n{text}");
    (out.status.code(), text)
}

async fn keys(b: &dyn Backend) -> Vec<String> {
    let mut keys = list_all_keys(b, ".conf/peer").await.unwrap();
    keys.sort();
    keys
}

const ORPHANS: [&str; 3] = ["ended", "gone", "relinked"];
const UNREADABLE: [&str; 3] = ["broken", "garbage", "moved"];

fn assert_reports(text: &str) {
    for name in ORPHANS {
        assert!(text.contains(&format!("- {name}\n")), "{name} not in:\n{text}");
    }
    for name in UNREADABLE {
        assert!(text.contains(&format!("{name}.json: ")), "{name} not in:\n{text}");
    }
    for line in ["- sis\n", "- asked\n", "u-alice", "sis.json", "asked.json"] {
        assert!(!text.contains(line), "{line:?} in:\n{text}");
    }
}

#[tokio::test]
async fn secrets_without_a_sister_are_deleted_only_when_applied_and_only_if_they_open() {
    for (engine, name) in [(FILES, "files"), (LocalEngine::Redb, "redb")] {
        let dir = tempfile::tempdir().unwrap();
        // Dropped before the binary runs: redb holds an exclusive lock.
        seed(open(dir.path(), engine).as_ref()).await;
        let before = keys(open(dir.path(), engine).as_ref()).await;

        let (code, text) = fsck(dir.path(), name, &[]);
        assert_eq!(code, Some(0), "{text}");
        assert_reports(&text);
        assert_eq!(keys(open(dir.path(), engine).as_ref()).await, before);

        let (code, text) = fsck(dir.path(), name, &["--apply"]);
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("3 sister secret(s) deleted"), "{text}");
        let kept: Vec<String> = before
            .into_iter()
            .filter(|key| {
                !ORPHANS.iter().any(|name| {
                    key == &format!(".conf/peer-tokens/{name}.json")
                        || key == &format!(".conf/peer-tokens//{name}.json")
                })
            })
            .collect();
        assert_eq!(keys(open(dir.path(), engine).as_ref()).await, kept, "{name}");

        let (code, text) = fsck(dir.path(), name, &["--apply"]);
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("nothing --apply can fix"), "{text}");
    }
}

/// The copy `s3db-local-migrate` makes of a `files` bucket.
#[tokio::test]
async fn a_secret_moved_off_the_files_engine_is_found_under_the_listed_key() {
    let dir = tempfile::tempdir().unwrap();
    {
        let b = open(dir.path(), LocalEngine::Redb);
        seed(b.as_ref()).await;
        for name in ["gone", "sis"] {
            let sealed_for = format!(".conf/peer-tokens//{name}.json");
            let (sealed, _) = b.get(&sealed_for).await.unwrap();
            let _ = b
                .put_cas(&format!(".conf/peer-tokens/{name}.json"), sealed, None)
                .await
                .unwrap();
            let _ = b.delete(&sealed_for).await.unwrap();
        }
    }

    let (code, text) = fsck(dir.path(), "redb", &["--apply"]);

    assert_eq!(code, Some(0), "{text}");
    let left = keys(open(dir.path(), LocalEngine::Redb).as_ref()).await;
    assert!(!left.contains(&".conf/peer-tokens/gone.json".to_string()), "{left:?}");
    assert!(left.contains(&".conf/peer-tokens/sis.json".to_string()), "{left:?}");
}

#[tokio::test]
async fn none_is_deleted_from_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    let before = {
        let b = open(dir.path(), FILES);
        seed(b.as_ref()).await;
        let _ = b.put_cas(replica_mark::KEY, b"{}".to_vec(), None).await.unwrap();
        keys(b.as_ref()).await
    };

    let (code, text) = fsck(dir.path(), "files", &["--apply"]);

    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("3 sister secret(s) weren't deleted"), "{text}");
    assert_eq!(keys(open(dir.path(), FILES).as_ref()).await, before);
}
