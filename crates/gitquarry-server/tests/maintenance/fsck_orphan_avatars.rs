//! `gitquarry fsck` run as the real binary on a bucket with avatar images of
//! users that no longer exist, which versions up to 0.7 left behind.

use gitquarry_core::app::AppContext;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::list_all_keys;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::private_file::write_private;
use gitquarry_test_support::{account, avatar, ctx};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const LISTED: &str = "avatar images of users that don't exist";
/// How a later version names each upload.
const UPLOAD: &str = "0123456789abcdef0123456789abcdef";

/// Dropped before the binary runs: redb holds an exclusive lock.
async fn instance(base: AppContext) -> AppContext {
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        ..base
    }
}

async fn put(ctx: &AppContext, key: &str) {
    let _ = ctx.backend.put_cas(key, b"image".to_vec(), None).await.unwrap();
}

async fn images(ctx: &AppContext) -> Vec<String> {
    let mut keys = list_all_keys(ctx.backend.as_ref(), "avatars/").await.unwrap();
    keys.sort();
    keys
}

fn local(dir: &Path) -> String {
    let bucket = dir.join("bucket");
    format!(
        "driver = \"local\"\nengine = \"redb\"\nbucket = {:?}\n",
        bucket.to_string_lossy()
    )
}

fn fsck(dir: &Path, bucket: &str, args: &[&str]) -> (bool, String) {
    let config = dir.join("gitquarry.toml");
    write_private(
        &config,
        format!("[buckets.main]\n{bucket}passphrase = {PASSPHRASE:?}\n"),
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
async fn only_images_of_users_that_do_not_exist_are_listed_and_deleted_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let of_a_later_version = format!("avatars/{UPLOAD}/alice");
    let orphan_of_a_later_version = format!("avatars/{UPLOAD}/gone");
    let kept = [
        of_a_later_version.as_str(),
        "avatars/alice",
        "avatars/bob",
        "avatars/damaged",
        "avatars/not/ours/gone",
    ];
    let mut all = [&kept[..], &["avatars/gone", &orphan_of_a_later_version]].concat();
    all.sort_unstable();
    {
        let ctx = instance(ctx(dir.path())).await;
        for name in ["alice", "bob", "damaged"] {
            account(&ctx, name, None).await;
        }
        avatar(&ctx, "alice").await;
        // The image of an upload that never reached bob's record.
        for key in &all {
            put(&ctx, key).await;
        }
        let record = ".conf/users/damaged.json";
        let (_, etag) = ctx.backend.get(record).await.unwrap();
        let _ = ctx
            .backend
            .put_cas(record, b"damaged".to_vec(), etag.as_deref())
            .await
            .unwrap();
        assert_eq!(images(&ctx).await, all);
    }

    let (ok, out) = fsck(dir.path(), &local(dir.path()), &[]);
    let listed = out.split(LISTED).nth(1).unwrap_or_else(|| panic!("{out}"));
    assert!(
        ok && listed.contains("- avatars/gone") && listed.contains(&orphan_of_a_later_version),
        "{out}"
    );
    assert!(kept.iter().all(|key| !out.contains(key)), "{out}");
    assert_eq!(images(&instance(ctx(dir.path())).await).await, all);

    let (_, out) = fsck(dir.path(), &local(dir.path()), &["--apply"]);
    assert!(out.contains("2 avatar image(s) deleted"), "{out}");
    let mut left = kept.to_vec();
    left.sort_unstable();
    assert_eq!(images(&instance(ctx(dir.path())).await).await, left);

    let (_, out) = fsck(dir.path(), &local(dir.path()), &["--apply"]);
    assert!(!out.contains(LISTED), "{out}");
}

#[tokio::test]
async fn no_avatar_is_deleted_from_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(ctx(dir.path())).await;
        put(&ctx, "avatars/gone").await;
        put(&ctx, replica_mark::KEY).await;
    }

    let (ok, out) = fsck(dir.path(), &local(dir.path()), &["--apply"]);

    assert!(!ok && out.contains("no avatar image is deleted from it"), "{out}");
    assert_eq!(images(&instance(ctx(dir.path())).await).await, ["avatars/gone"]);
}

/// As MinIO and R2 do until an operator says otherwise. The delete is
/// conditional because the name can be signed up again, and given an avatar,
/// while fsck runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_bucket_without_conditional_deletes_keeps_them_and_the_key_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let ctx = instance(endpoint.serve(ctx(dir.path()))).await;
    put(&ctx, "avatars/gone").await;
    let params = endpoint.params();
    let bucket = format!(
        "driver = \"s3\"\nbucket = {:?}\nregion = \"us-east-1\"\nendpoint_url = {:?}\nallow_insecure_http = true\n\
         path_style = true\naccess_key_id = \"id\"\nsecret_access_key = \"secret\"\n",
        params.bucket,
        params.endpoint_url.unwrap(),
    );
    let run = async |bucket: String| {
        let dir = dir.path().to_path_buf();
        tokio::task::spawn_blocking(move || fsck(&dir, &bucket, &["--apply"]))
            .await
            .unwrap()
    };

    let (ok, out) = run(bucket.clone()).await;
    assert!(!ok && out.contains("allow_unconditional_delete"), "{out}");
    assert!(out.contains("1 avatar image(s) weren't deleted"), "{out}");
    assert_eq!(images(&ctx).await, ["avatars/gone"]);

    let (ok, out) = run(bucket + "allow_unconditional_delete = true\n").await;
    assert!(ok && out.contains("1 avatar image(s) deleted"), "{out}");
    assert!(images(&ctx).await.is_empty());
}
