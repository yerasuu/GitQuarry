//! `gitquarry fsck --archived-credentials` run as the real binary against a
//! local bucket holding the sealed copies s3db archived of credentials
//! deleted before deletes purged them (#355): what a dry run reports, what
//! `--apply` forgets, and what it must leave alone.

use gitquarry_core::config::{BackendConfig, LocalEngine, LocalParams};
use gitquarry_core::crypto::bootstrap::get_or_create_cipher;
use gitquarry_core::storage::{Backend, list_all_keys, put_json};
use gitquarry_test_support::{backend, cipher};
use s3db::Collection;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SECRET: &str = "secret-marker-355-never-printed";

#[allow(deprecated)] // Still the default engine.
const FILES: LocalEngine = LocalEngine::Files;

/// One deleted entry per credential collection the sweep covers, as
/// `(collection prefix, name)`.
const DELETED: [(&str, &str); 7] = [
    (".conf/users", "ghost"),
    (".conf/pat", "pat-gone"),
    (".conf/tokens", "fed-gone"),
    (".conf/peer-tokens/u-alice", "peer-gone"),
    ("repos/r-demo/mirrors", "0123456789abcdef"),
    ("repos/r-demo/publish-mirrors", "fedcba9876543210"),
    ("repos/r-demo/webhooks", "0011223344556677"),
];

async fn put(b: &dyn Backend, prefix: &str, name: &str) {
    let value = BTreeMap::from([("token", SECRET)]);
    let _ = Collection::new_owned(prefix.to_string())
        .put(b, &cipher(), name, &value, None)
        .await
        .unwrap();
}

async fn put_and_delete(b: &dyn Backend, prefix: &str, name: &str) {
    put(b, prefix, name).await;
    Collection::new_owned(prefix.to_string())
        .delete(b, &cipher(), name)
        .await
        .unwrap();
}

/// Plants a leftover copy in every covered collection, plus what the sweep
/// must not touch: live entries, the history of a name that is live again,
/// and the history of a deleted entry in a collection that holds no
/// credentials.
async fn plant(b: &dyn Backend) {
    get_or_create_cipher(b, "hunter2").await.unwrap();
    for (prefix, name) in DELETED {
        put_and_delete(b, prefix, name).await;
    }
    put(b, ".conf/users", "alice").await;
    put(b, ".conf/peer-tokens/u-alice", "peer-live").await;
    put(b, "repos/r-demo/mirrors", "aaaaaaaaaaaaaaaa").await;
    put(b, "repos/r-demo/webhooks", "aaaaaaaaaaaaaaaa").await;
    put_and_delete(b, ".conf/users", "phoenix").await;
    put(b, ".conf/users", "phoenix").await;
    put_and_delete(b, ".conf/groups", "old-group").await;
}

fn config(dir: &Path, bucket: &Path, engine: &str) -> PathBuf {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"{engine}\"\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    config
}

fn fsck(config: &Path, args: &[&str]) -> (Output, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["fsck", "--archived-credentials"])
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
    (out, text)
}

async fn keys(bucket: &Path) -> Vec<String> {
    list_all_keys(backend(bucket).as_ref(), "").await.unwrap()
}

fn is_swept(key: &str) -> bool {
    DELETED
        .iter()
        .any(|(prefix, name)| key.starts_with(&format!("{prefix}/.history/{name}/")))
}

fn bucket(dir: &Path) -> PathBuf {
    let bucket = dir.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    bucket
}

#[tokio::test]
async fn dry_run_counts_every_collection_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = bucket(dir.path());
    // Dropped before the binary runs: redb holds an exclusive lock.
    plant(backend(&bucket).as_ref()).await;
    let config = config(dir.path(), &bucket, "redb");
    let before = keys(&bucket).await;
    assert_eq!(before.iter().filter(|key| is_swept(key)).count(), 2 * DELETED.len());

    let (out, text) = fsck(&config, &[]);

    assert!(out.status.success(), "{text}");
    for line in [
        "users .conf/users: 1 archived copies",
        "personal access tokens .conf/pat: 1 archived copies",
        "federation access tokens .conf/tokens: 1 archived copies",
        "peer credentials .conf/peer-tokens/u-alice: 1 archived copies",
        "external mirrors repos/r-demo/mirrors: 1 archived copies",
        "publish mirrors repos/r-demo/publish-mirrors: 1 archived copies",
        "webhooks repos/r-demo/webhooks: 1 archived copies",
        "total: 7 archived copies of deleted entries",
        "dry run: nothing was changed; run again with --apply",
    ] {
        assert!(text.contains(line), "missing {line:?} in:\n{text}");
    }
    assert!(!text.contains(".conf/groups"), "{text}");
    assert_eq!(keys(&bucket).await, before);
}

#[tokio::test]
async fn apply_forgets_only_deleted_credentials_and_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = bucket(dir.path());
    plant(backend(&bucket).as_ref()).await;
    let config = config(dir.path(), &bucket, "redb");
    let before = keys(&bucket).await;

    let (out, text) = fsck(&config, &["--apply"]);

    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("verified: 7 archived copies forgotten, none left"),
        "{text}"
    );
    let kept: Vec<String> = before.into_iter().filter(|key| !is_swept(key)).collect();
    assert_eq!(keys(&bucket).await, kept);
    for key in [
        ".conf/users/alice.json",
        ".conf/peer-tokens/u-alice/peer-live.json",
        "repos/r-demo/mirrors/aaaaaaaaaaaaaaaa.json",
        "repos/r-demo/webhooks/aaaaaaaaaaaaaaaa.json",
    ] {
        assert!(kept.iter().any(|k| k == key), "{key} not in {kept:?}");
    }
    assert!(kept.iter().any(|k| k.starts_with(".conf/users/.history/phoenix/")));
    assert!(kept.iter().any(|k| k.starts_with(".conf/groups/.history/old-group/")));

    let b = backend(&bucket);
    let (alice, _) = Collection::new(".conf/users")
        .get::<BTreeMap<String, String>>(b.as_ref(), &cipher(), "alice")
        .await
        .unwrap();
    assert_eq!(alice.unwrap()["token"], SECRET);
    drop(b);

    let (out, text) = fsck(&config, &[]);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("total: 0 archived copies"), "{text}");
}

#[tokio::test]
async fn nothing_to_purge_reports_zero_and_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = bucket(dir.path());
    put(backend(&bucket).as_ref(), ".conf/users", "alice").await;
    let config = config(dir.path(), &bucket, "redb");
    let before = keys(&bucket).await;

    for args in [&[][..], &["--apply"][..]] {
        let (out, text) = fsck(&config, args);
        assert!(out.status.success(), "{text}");
        for line in [
            "users .conf/users: 0 archived copies",
            "peer credentials .conf/peer-tokens/*: 0 archived copies",
            "external mirrors repos/*/mirrors: 0 archived copies",
            "webhooks repos/*/webhooks: 0 archived copies",
            "total: 0 archived copies of deleted entries",
            "nothing to purge, nothing was changed",
        ] {
            assert!(text.contains(line), "missing {line:?} in:\n{text}");
        }
    }
    assert_eq!(keys(&bucket).await, before);
}

/// A sister's secret is under an empty uid, which the `files` engine lists
/// with a single slash, as if `.history` were a user.
#[tokio::test]
async fn copies_of_a_sisters_secret_are_swept_on_either_engine() {
    for (engine, name) in [(FILES, "files"), (LocalEngine::Redb, "redb")] {
        let dir = tempfile::tempdir().unwrap();
        let bucket = bucket(dir.path());
        let params = BackendConfig::Local(LocalParams::new(bucket.to_string_lossy(), engine));
        let open = || gitquarry_config::open_bucket(&params).unwrap();
        put_and_delete(open().as_ref(), ".conf/peer-tokens/", "sis-gone").await;
        put(open().as_ref(), ".conf/peer-tokens/", "sis-live").await;
        let config = config(dir.path(), &bucket, name);

        let (out, text) = fsck(&config, &["--apply"]);

        assert!(out.status.success(), "{text}");
        assert!(text.contains("verified: 1 archived copies forgotten"), "{name}: {text}");
        let left = list_all_keys(open().as_ref(), ".conf/peer-tokens/").await.unwrap();
        assert!(!left.iter().any(|key| key.contains(".history/")), "{name}: {left:?}");
        assert!(
            left.iter().any(|key| key.ends_with("/sis-live.json")),
            "{name}: {left:?}"
        );
    }
}

#[tokio::test]
async fn apply_fails_when_a_copy_survives_the_purge() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = bucket(dir.path());
    // The Files engine stores one file per key, so a read-only directory
    // makes the bucket refuse exactly the deletes under it.
    let files = s3db::LocalBackend::new(&LocalParams::new(bucket.to_string_lossy(), FILES));
    put_and_delete(&files, ".conf/users", "ghost").await;
    let config = config(dir.path(), &bucket, "files");
    let locked = bucket.join(".conf/users/.history/ghost");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

    let (out, text) = fsck(&config, &["--apply"]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("still in the bucket after the purge"), "{text}");
}

/// Only the copy still names the entry, so forgetting it alone would leave the
/// entry for good (#1233, #1237).
#[tokio::test]
async fn a_token_s_index_entry_goes_with_its_copy() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = bucket(dir.path());
    {
        let b = backend(&bucket);
        let cipher = get_or_create_cipher(b.as_ref(), "hunter2").await.unwrap();
        for (tokens, uid) in [(".conf/tokens", "fed-gone"), (".conf/pat", "pat-gone")] {
            let token = serde_json::json!({"uid": uid, "token_hash": uid});
            let tokens = Collection::new_owned(tokens.to_string());
            let _ = tokens.put(b.as_ref(), &cipher, uid, &token, None).await.unwrap();
            let entry = format!("{}.index/token_hash/{uid}.json", tokens.prefix);
            let pointer = serde_json::json!({"key": uid});
            let _ = put_json(b.as_ref(), &entry, &pointer, None, &cipher).await.unwrap();
            tokens.delete(b.as_ref(), &cipher, uid).await.unwrap();
        }
    }
    let entries = async || keys(&bucket).await.iter().filter(|key| key.contains(".index/")).count();
    assert_eq!(entries().await, 2);

    let (out, text) = fsck(&config(dir.path(), &bucket, "redb"), &["--apply"]);

    assert!(out.status.success(), "{text}");
    assert_eq!(entries().await, 0);
}

/// What revocations of an earlier version left, which kept every later one in
/// the collection from ending (#1274).
#[tokio::test]
async fn times_without_their_copy_are_reported_and_swept() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = bucket(dir.path());
    plant(backend(&bucket).as_ref()).await;
    let b = backend(&bucket);
    for key in list_all_keys(b.as_ref(), "").await.unwrap() {
        if is_swept(&key) && !key.ends_with(".meta.json") {
            assert_eq!(b.delete(&key).await.unwrap().confirmed, 1);
        }
    }
    drop(b);
    let config = config(dir.path(), &bucket, "redb");
    let before = keys(&bucket).await;
    assert_eq!(before.iter().filter(|key| is_swept(key)).count(), DELETED.len());

    let (out, text) = fsck(&config, &[]);

    assert!(out.status.success(), "{text}");
    for line in [
        ".conf/pat: 0 archived copies of deleted entries and 1 records of when",
        ".conf/tokens: 0 archived copies of deleted entries and 1 records of when",
        "repos/r-demo/mirrors: 0 archived copies of deleted entries and 1 records of when",
        "total: 0 archived copies of deleted entries and 7 records of when",
        "dry run: nothing was changed; run again with --apply",
    ] {
        assert!(text.contains(line), "missing {line:?} in:\n{text}");
    }
    assert_eq!(keys(&bucket).await, before);

    let (out, text) = fsck(&config, &["--apply"]);

    assert!(out.status.success(), "{text}");
    assert!(text.contains("none left"), "{text}");
    let kept: Vec<String> = before.into_iter().filter(|key| !is_swept(key)).collect();
    assert_eq!(keys(&bucket).await, kept);
}
