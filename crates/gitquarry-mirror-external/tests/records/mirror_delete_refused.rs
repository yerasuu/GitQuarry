//! A mirror whose record the bucket refuses to delete is still configured,
//! token included, and must not be reported removed (#849).

use gitquarry_core::storage::settings::has_enabled_mirror;
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::domain::{self, DeleteConfirmation};
use gitquarry_mirror_external::publish::log::PublishLog;
use gitquarry_mirror_external::publish::{self, MirrorToken, PublishMirror};
use gitquarry_test_support::ctx;
use gitquarry_test_support::undeletable::refusing_deletes;

#[tokio::test]
async fn an_external_mirror_the_bucket_keeps_is_not_reported_deleted() {
    let root = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(ctx(root.path()), "repos/");
    let uid = ctx.create_repo("alice/mirrored").await.unwrap().unwrap().uid;
    let mirror = ExternalMirror {
        remote_url: "https://github.com/acme/demo.git".to_string(),
        token: MirrorToken::new("ghp_token".to_string()),
        label: "backup".to_string(),
        ..Default::default()
    };
    let mirror = domain::create(&ctx, &uid, mirror).await.unwrap();

    let err = domain::delete(&ctx, &uid, &mirror.id, DeleteConfirmation::Unconfirmed)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("still configured"), "{err:#}");
    assert!(domain::get(&ctx, &uid, &mirror.id).await.unwrap().is_some());
}

#[tokio::test]
async fn a_publish_mirror_the_bucket_keeps_is_not_reported_deleted() {
    let root = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(ctx(root.path()), "repos/");
    let uid = ctx.create_repo("alice/published").await.unwrap().unwrap().uid;
    let mirror = PublishMirror {
        label: "public".to_string(),
        remote_url: "https://github.com/acme/public.git".to_string(),
        token: MirrorToken::new("ghp_token".to_string()),
        ..Default::default()
    };
    let mirror = publish::create(&ctx, &uid, mirror).await.unwrap();

    let err = publish::delete(&ctx, &uid, &mirror.id).await.unwrap_err();

    assert!(err.to_string().contains("still configured"), "{err:#}");
    assert!(publish::get(&ctx, &uid, &mirror.id).await.unwrap().is_some());
}

#[tokio::test]
async fn a_run_log_the_bucket_keeps_is_reported_and_the_repo_leaves_the_sweep() {
    let root = tempfile::tempdir().unwrap();
    let plain = ctx(root.path());
    let uid = plain.create_repo("alice/published").await.unwrap().unwrap().uid;
    let ctx = refusing_deletes(plain, &format!("repos/{uid}/publish-log/"));
    let mirror = PublishMirror {
        label: "public".to_string(),
        remote_url: "https://github.com/acme/public.git".to_string(),
        token: MirrorToken::new("ghp_token".to_string()),
        enabled: true,
        ..Default::default()
    };
    let mirror = publish::create(&ctx, &uid, mirror).await.unwrap();
    let log = s3db::Collection::new_owned(format!("repos/{uid}/publish-log"));
    let _ = log
        .put(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &mirror.id,
            &PublishLog::default(),
            None,
        )
        .await
        .unwrap();

    let err = publish::delete(&ctx, &uid, &mirror.id).await.unwrap_err();

    assert!(err.to_string().contains("run log is still in the bucket"), "{err:#}");
    assert!(publish::get(&ctx, &uid, &mirror.id).await.unwrap().is_none());
    assert!(!has_enabled_mirror(ctx.backend().as_ref(), &ctx.cipher, &uid).await);
}
