//! `gitquarry fsck` run as the real binary on a bucket with avatar images that
//! no user has in use: of users that no longer exist, which versions up to 0.7
//! left behind, and those a user replaced or removed.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::set_avatar;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::{Cas, list_all_keys};
use gitquarry_i18n::Locale;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::private_file::write_private;
use gitquarry_test_support::{account, avatar, ctx};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const LISTED: &str = "avatar images of users that don't exist";
const UNUSED: &str = "avatar images that their user replaced or removed";
const UNCHECKED: &str = "avatar images that couldn't be checked, never deleted";
/// The id of an upload whose record doesn't name it.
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

fn remote(endpoint: &FakeS3) -> String {
    let params = endpoint.params();
    format!(
        "driver = \"s3\"\nbucket = {:?}\nregion = \"us-east-1\"\nendpoint_url = {:?}\nallow_insecure_http = true\n\
         path_style = true\naccess_key_id = \"id\"\nsecret_access_key = \"secret\"\n",
        params.bucket,
        params.endpoint_url.unwrap(),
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

/// The record as 0.7.0 leaves it, which doesn't say where the image is.
async fn with_avatar_of_an_earlier_version(ctx: &AppContext, username: &str) {
    let (user, etag) = access::get_user(ctx.backend.as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    let mut user = user.unwrap();
    user.avatar_content_type = Some("image/png".to_string());
    let put = access::put_user(ctx.backend.as_ref(), &ctx.cipher, &user, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

#[tokio::test]
async fn only_images_that_no_user_has_in_use_are_listed_and_deleted_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let upload_of = |name: &str| format!("avatars/{UPLOAD}/{name}");
    let of_nobody = ["avatars/gone".to_string(), upload_of("gone")];
    // Bob has no avatar, so not even the one named after him is in use.
    let unused = [
        "avatars/alice".to_string(),
        upload_of("alice"),
        "avatars/bob".to_string(),
        upload_of("early"),
    ];
    let unchecked = ["avatars/damaged".to_string(), upload_of("damaged")];
    let in_use = {
        let ctx = instance(ctx(dir.path())).await;
        for name in ["alice", "bob", "damaged", "early"] {
            account(&ctx, name, None).await;
        }
        avatar(&ctx, "alice").await;
        let mut in_use = images(&ctx).await;
        with_avatar_of_an_earlier_version(&ctx, "early").await;
        in_use.push("avatars/early".to_string());
        put(&ctx, "avatars/early").await;
        for key in of_nobody.iter().chain(&unused).chain(&unchecked) {
            put(&ctx, key).await;
        }
        put(&ctx, "avatars/not/ours/gone").await;
        let record = ".conf/users/damaged.json";
        let (_, etag) = ctx.backend.get(record).await.unwrap();
        let _ = ctx
            .backend
            .put_cas(record, b"damaged".to_vec(), etag.as_deref())
            .await
            .unwrap();
        in_use
    };
    assert_eq!(in_use.len(), 2);
    let mut kept = [&in_use[..], &unchecked, &["avatars/not/ours/gone".to_string()]].concat();
    kept.sort();
    let mut all = [&kept[..], &of_nobody, &unused].concat();
    all.sort();

    let (ok, out) = fsck(dir.path(), &local(dir.path()), &[]);
    assert!(ok, "{out}");
    let (_, listed) = out.split_once(LISTED).unwrap_or_else(|| panic!("{out}"));
    let (listed_of_nobody, rest) = listed.split_once(UNUSED).unwrap_or_else(|| panic!("{out}"));
    let (listed_unused, listed_unchecked) = rest.split_once(UNCHECKED).unwrap_or_else(|| panic!("{out}"));
    for (listed, keys) in [
        (listed_of_nobody, &of_nobody[..]),
        (listed_unused, &unused),
        (listed_unchecked, &unchecked),
    ] {
        assert!(keys.iter().all(|key| listed.contains(&format!("- {key}"))), "{out}");
    }
    assert!(in_use.iter().all(|key| !out.contains(key)), "{out}");
    assert!(!out.contains("avatars/not/ours"), "{out}");
    assert_eq!(images(&instance(ctx(dir.path())).await).await, all);

    let (_, out) = fsck(dir.path(), &local(dir.path()), &["--apply"]);
    assert!(out.contains("6 avatar image(s) deleted"), "{out}");
    assert_eq!(images(&instance(ctx(dir.path())).await).await, kept);

    let (_, out) = fsck(dir.path(), &local(dir.path()), &["--apply"]);
    assert!(!out.contains(LISTED) && !out.contains(UNUSED), "{out}");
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
    let bucket = remote(&endpoint);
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

/// Its image is stored before the record that names it, so fsck finds it unused.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_under_way_never_ends_up_naming_an_image_fsck_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let calm = instance(endpoint.serve(ctx(dir.path()))).await;
    account(&calm, "alice", None).await;
    avatar(&calm, "alice").await;
    let in_use = images(&calm).await;
    let bucket = remote(&endpoint) + "allow_unconditional_delete = true\n";
    let run_in = dir.path().to_path_buf();
    let interrupted = Arc::new(Interrupted::new(
        Arc::clone(&calm.backend),
        Before::Put,
        ".conf/users/alice.json",
        async move {
            let ran = tokio::task::spawn_blocking(move || fsck(&run_in, &bucket, &["--apply"])).await;
            let (ok, out) = ran.unwrap();
            assert!(ok && out.contains("1 avatar image(s) deleted"), "{out}");
        },
    ));
    let uploading = AppContext {
        backend: Arc::clone(&interrupted) as _,
        ..calm
    };
    let picture = dir.path().join("picture");
    std::fs::write(&picture, b"second").unwrap();

    let set = set_avatar(&uploading, "alice", "image/webp", &picture, Locale::DEFAULT).await;

    assert!(interrupted.happened().await);
    assert_eq!(set.unwrap(), Cas::Conflict);
    assert_eq!(images(&uploading).await, in_use);
    let (alice, _etag) = access::get_user(uploading.backend.as_ref(), &uploading.cipher, "alice")
        .await
        .unwrap();
    let object = alice.unwrap().avatar_object_name().to_string();
    assert_eq!([format!("avatars/{object}")], in_use[..]);
}
