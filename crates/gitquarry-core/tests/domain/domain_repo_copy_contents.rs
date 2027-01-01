//! What `domain::repo::fork` and `create_from_template` take from their
//! source's prefix, and what stays the source's.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::user::set_storage_quota;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::domain::{release, repo};
use gitquarry_core::owner_quota::OverQuota;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::remote::{AssetMeta, TrashCause, unique_asset_object};
use gitquarry_core::storage::settings::{put_repo_config, sum_owner_repo_bytes};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::ctx;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use std::path::Path;
use std::sync::Arc;

/// A fork of `source` and a repo made from it as a template.
async fn copies(ctx: &AppContext, source: &ResolvedRepo) -> [ResolvedRepo; 2] {
    let bob = OwnerRef::User(Uid::from("u-bob".to_string()));
    let fork = repo::fork(ctx, source, "bob/fork", None, bob.clone(), "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();
    let made = repo::create_from_template(ctx, source, "bob/made", None, bob, "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();
    [fork, made]
}

async fn template(ctx: &AppContext) -> ResolvedRepo {
    let source = repo::create(ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let (config, etag) = source.remote.get_repo_config().await.unwrap();
    let config = RepoConfig {
        is_template: true,
        ..config
    };
    let backend = ctx.backend();
    let _ = put_repo_config(
        backend.as_ref(),
        source.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    source
}

async fn suffixes(ctx: &AppContext, repo: &ResolvedRepo) -> Vec<String> {
    let prefix = format!("repos/{}/", repo.uid);
    let mut suffixes: Vec<String> = ctx
        .backend
        .list_prefix(&prefix)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|(key, _)| Some(key.strip_prefix(&prefix)?.to_string()))
        .collect();
    suffixes.sort();
    suffixes
}

/// One object of every store that lives under a repo, and of one that doesn't
/// exist yet: that one must stay behind until someone decides otherwise.
#[tokio::test]
async fn a_copy_takes_only_what_is_listed_as_inherited() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let source = template(&ctx).await;
    for suffix in [
        "objects/pack/pack-a.pack",
        "objects/pack/pack-a.idx",
        "lfs/0a",
        "search-index/index",
        "issues/1",
        "issues/1/comments/c1",
        "issues/1/events/e1",
        "issues/1/comments/.history/c2/1",
        "issue-index/issues/1",
        "issue-links/related/1-2",
        "issue-links/merge/1-2",
        "issue-questions/1-2-3",
        "issue-time/1-2-3",
        "board/board",
        "milestones/1",
        "merges/1",
        "merges/1/comments/c1",
        "lfs-locks/l1",
        "lfs-lock-paths/p1",
        "mirrors/m1",
        "publish/m1/1/map/0",
        "publish-mirrors/m1",
        "publish-log/r1",
        "webhooks/w1",
        "webhook-deliveries/w1/d1",
        "webhook-queue/w1/d1",
        "not-invented-yet/x",
    ] {
        let key = format!("repos/{}/{suffix}", source.uid);
        let sealed = ctx.cipher.seal(&key, b"{}", CompressionStrategy::None).unwrap();
        let _ = ctx.backend.put_cas(&key, sealed, None).await.unwrap();
    }

    for copy in copies(&ctx, &source).await {
        assert_eq!(
            suffixes(&ctx, &copy).await,
            [
                ".conf/config.json",
                "lfs/0a",
                "objects/pack/pack-a.idx",
                "objects/pack/pack-a.pack",
                "refs.json",
                "search-index/index",
            ]
        );
    }
}

/// Adds an asset of `size` bytes to the release of `tag`, creating it if there
/// is none. Returns the asset's object.
async fn add_asset(source: &ResolvedRepo, tag: &str, size: u64, is_draft: bool, dir: &Path) -> String {
    let filename = format!("{size}.bin");
    let object = unique_asset_object(&filename);
    let path = dir.join(&filename);
    tokio::fs::write(&path, vec![7; size as usize]).await.unwrap();
    source.remote.upload_asset(tag, &object, &path).await.unwrap();
    let (mut release, etag) = source.remote.get_release(tag).await.unwrap();
    release.tag = tag.to_string();
    release.is_draft = is_draft;
    release.assets.push(AssetMeta {
        filename,
        size,
        sha256: "0".repeat(64),
        uploaded_at: "2026-12-01T00:00:00Z".to_string(),
        uploaded_by: "alice".to_string(),
        signature: None,
        signature_verified: false,
        object: Some(object.clone()),
    });
    let stored = source.remote.put_release(&release, etag.as_deref()).await.unwrap();
    assert_eq!(stored, Cas::Ok);
    object
}

/// Drafts are for the source's developers and the trash for whoever manages it,
/// while forking takes read. `v1/rc1` is a draft inside `v1`'s own prefix, and the
/// trashed asset of `v1` lies next to the live one.
#[tokio::test]
async fn a_copy_gets_the_published_releases_and_no_draft_or_trash() {
    const CAUSE: TrashCause<'static> = TrashCause {
        deleted_by: "alice",
        reason: "it held a key",
        origin: "",
    };
    let dir = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let source = template(&ctx).await;
    let live = add_asset(&source, "v1", 10, false, files.path()).await;
    add_asset(&source, "v1", 200, false, files.path()).await;
    source.remote.trash_asset("v1", "200.bin", CAUSE).await.unwrap();
    add_asset(&source, "v1/rc1", 3000, true, files.path()).await;
    add_asset(&source, "v0", 40_000, false, files.path()).await;
    source.remote.trash_release("v0", CAUSE).await.unwrap();

    let copies = copies(&ctx, &source).await;

    for copy in &copies {
        let stored: Vec<_> = suffixes(&ctx, copy)
            .await
            .into_iter()
            .filter(|suffix| suffix.starts_with("release"))
            .collect();
        assert_eq!(
            stored,
            [
                format!("releases/v1/assets/{live}"),
                "releases/v1/meta.json".to_string()
            ]
        );
        let downloaded = files.path().join("downloaded");
        copy.remote.download_asset("v1", &live, &downloaded).await.unwrap();
        assert_eq!(tokio::fs::read(&downloaded).await.unwrap(), [7; 10]);
    }
    let bob = OwnerRef::User(Uid::from("u-bob".to_string()));
    let backend = ctx.backend();
    let used = sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, &bob).await.unwrap();
    assert_eq!(used, 2 * 10);
    // The source keeps its own, to restore or to publish.
    assert_eq!(source.remote.list_release_trash(None).await.unwrap().len(), 2);
    assert!(source.remote.get_release("v1/rc1").await.unwrap().1.is_some());
}

/// The release swaps one asset for another between the read that decides what
/// the copy gets and the copy.
#[tokio::test]
async fn a_copy_never_lists_an_asset_it_did_not_get() {
    let dir = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let source = template(&ctx).await;
    let kept = add_asset(&source, "v1", 10, false, files.path()).await;
    add_asset(&source, "v1", 20, false, files.path()).await;
    let swap = {
        let source = ctx.resolve_repo("team/proj").await.unwrap().unwrap();
        let late = tempfile::tempdir().unwrap();
        async move {
            let _ = release::remove_asset(&source, "v1", "20.bin", Locale::En)
                .await
                .unwrap();
            add_asset(&source, "v1", 30, false, late.path()).await;
        }
    };
    let racing = Arc::new(Interrupted::new(
        Arc::clone(&ctx.backend),
        Before::Put,
        // The claim on `bob/fork`, in base64.
        ".conf/index/repo-name/Ym9iL2Zvcms.json",
        swap,
    ));
    let ctx = AppContext {
        backend: Arc::clone(&racing) as _,
        ..ctx
    };
    let source = ctx.resolve_repo("team/proj").await.unwrap().unwrap();
    let bob = OwnerRef::User(Uid::from("u-bob".to_string()));

    let copy = repo::fork(&ctx, &source, "bob/fork", None, bob, "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();

    assert!(racing.happened().await);
    let (release, _) = copy.remote.get_release("v1").await.unwrap();
    let listed: Vec<_> = release.assets.iter().map(AssetMeta::object_name).collect();
    assert_eq!(listed, [kept.as_str()]);
    let downloaded = files.path().join("downloaded");
    copy.remote.download_asset("v1", &kept, &downloaded).await.unwrap();
}

/// What a copy leaves behind isn't weighed against its owner's quota either.
#[tokio::test]
async fn a_copy_is_weighed_without_the_drafts_and_trash_it_does_not_get() {
    let dir = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let source = template(&ctx).await;
    let bob = OwnerRef::User(gitquarry_test_support::account(&ctx, "bob", None).await.uid);
    add_asset(&source, "v1", 10, false, files.path()).await;
    add_asset(&source, "v2", 3000, true, files.path()).await;
    let quota = async |bytes| set_storage_quota(&ctx, "bob", Some(bytes), Locale::En).await.unwrap();

    let _ = quota(9).await;
    let Err(refused) = repo::fork(&ctx, &source, "bob/fork", None, bob.clone(), "bob", Locale::En).await else {
        panic!("a published release went over the quota");
    };
    assert_eq!(refused.downcast_ref::<OverQuota>().unwrap().incoming, 10);

    let _ = quota(10).await;
    let forked = repo::fork(&ctx, &source, "bob/fork", None, bob, "bob", Locale::En).await;
    assert!(forked.unwrap().is_some());
}
