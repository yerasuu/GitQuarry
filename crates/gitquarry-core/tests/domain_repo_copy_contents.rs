//! What `domain::repo::fork` and `create_from_template` take from their
//! source's prefix, and what stays the source's.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::settings::put_repo_config;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::ctx;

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
    put_repo_config(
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
        ctx.backend.put_cas(&key, sealed, None).await.unwrap();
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
