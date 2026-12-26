//! `gitquarry fsck` run as the real binary on a repo with bytes of a release
//! asset that no release lists.

use gitquarry_core::app::AppContext;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::domain::unfinished_creation::MIN_QUIET_SECS;
use gitquarry_core::storage::list_all_keys;
use gitquarry_core::storage::remote::{Remote, UnlistedNote, unique_asset_object};
use gitquarry_test_support::ctx;
use gitquarry_test_support::private_file::write_private;
use s3db::Entity;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const UID: &str = "0123456789abcdef0123456789abcdef";
const LISTED: &str = "release asset bytes that no release lists";

/// Dropped before the binary runs: redb holds an exclusive lock.
async fn instance(dir: &Path) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        ..base
    }
}

/// A repo with an asset uploaded and in no release. Returns its key.
async fn unlisted_asset(ctx: &AppContext, dir: &Path) -> String {
    let prefix = format!("repos/{UID}");
    let _ = ctx
        .backend
        .put_cas(&format!("{prefix}/refs.json"), b"refs".to_vec(), None)
        .await
        .unwrap();
    let source = dir.join("source");
    std::fs::write(&source, b"bytes").unwrap();
    let object = unique_asset_object("app.bin");
    Remote::new(ctx.backend.clone(), prefix.clone(), ctx.cipher.clone())
        .upload_asset("v1", &object, &source)
        .await
        .unwrap();
    format!("{prefix}/releases/v1/assets/{object}")
}

async fn assets(dir: &Path) -> Vec<String> {
    let ctx = instance(dir).await;
    list_all_keys(ctx.backend.as_ref(), &format!("repos/{UID}/releases/"))
        .await
        .unwrap()
}

fn fsck(dir: &Path, args: &[&str]) -> (bool, String) {
    let config = dir.join("gitquarry.toml");
    let bucket = dir.join("bucket");
    write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            bucket.to_string_lossy()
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
    let printed = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8_lossy(&printed).into_owned())
}

#[tokio::test]
async fn unlisted_asset_bytes_take_two_applies_a_day_apart() {
    let dir = tempfile::tempdir().unwrap();
    let key = unlisted_asset(&instance(dir.path()).await, dir.path()).await;

    for (args, says) in [
        (&[][..], "not noted yet"),
        (&["--apply"][..], "1 unlisted release asset(s) noted"),
        (&["--apply"][..], "may be an upload under way"),
    ] {
        let (_, out) = fsck(dir.path(), args);
        assert!(
            out.contains(LISTED) && out.contains(&key) && out.contains(says),
            "{args:?}: {out}"
        );
        assert_eq!(assets(dir.path()).await, [key.as_str()], "{args:?}");
    }

    {
        // Moves the note a day back, which no public call does.
        let ctx = instance(dir.path()).await;
        let (note, etag) = UnlistedNote::get(ctx.backend.as_ref(), &ctx.cipher, UID).await.unwrap();
        let mut note = note.expect("--apply noted nothing");
        for since in note.since.values_mut() {
            *since -= MIN_QUIET_SECS;
        }
        let _ = note
            .put(ctx.backend.as_ref(), &ctx.cipher, etag.as_deref())
            .await
            .unwrap();
    }
    let (_, out) = fsck(dir.path(), &[]);
    assert!(out.contains("--apply deletes it"), "{out}");
    assert_eq!(assets(dir.path()).await, [key.as_str()], "a dry run deleted it");
    let (_, out) = fsck(dir.path(), &["--apply"]);
    assert!(out.contains("1 unlisted release asset(s) deleted"), "{out}");
    assert!(assets(dir.path()).await.is_empty());
}

#[tokio::test]
async fn no_release_asset_is_deleted_from_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    let key = {
        let ctx = instance(dir.path()).await;
        let _ = ctx
            .backend
            .put_cas(replica_mark::KEY, b"replica".to_vec(), None)
            .await
            .unwrap();
        unlisted_asset(&ctx, dir.path()).await
    };

    let (ok, out) = fsck(dir.path(), &["--apply"]);

    assert!(!ok && out.contains("no release asset is deleted from it"), "{out}");
    assert_eq!(assets(dir.path()).await, [key]);
}
