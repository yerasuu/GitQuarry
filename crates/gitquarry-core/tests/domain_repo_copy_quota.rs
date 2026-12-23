//! `domain::repo::fork` and `create_from_template` weigh the copy against
//! what is left of its owner's storage quota before they copy anything.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::user::set_storage_quota;
use gitquarry_core::domain::repo;
use gitquarry_core::owner_quota::OverQuota;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::settings::put_repo_config;
use gitquarry_i18n::Locale;

const PACK_BYTES: u64 = 400;
const LFS_BYTES: u64 = 100;

#[derive(Debug, Clone, Copy)]
enum How {
    Fork,
    Template,
}

/// A template counted as [`PACK_BYTES`] of git and [`LFS_BYTES`] of LFS.
async fn source(ctx: &AppContext) -> ResolvedRepo {
    let source = repo::create(ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let (config, etag) = source.remote.get_repo_config().await.unwrap();
    let config = RepoConfig {
        pack_bytes: PACK_BYTES,
        lfs_bytes: LFS_BYTES,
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

async fn copy(
    ctx: &AppContext,
    how: How,
    source: &ResolvedRepo,
    name: &str,
    owner: &OwnerRef,
) -> anyhow::Result<Option<ResolvedRepo>> {
    match how {
        How::Fork => repo::fork(ctx, source, name, None, owner.clone(), "alice", Locale::En).await,
        How::Template => repo::create_from_template(ctx, source, name, None, owner.clone(), "alice", Locale::En).await,
    }
}

#[tokio::test]
async fn a_copy_that_does_not_fit_in_the_quota_is_refused_and_leaves_nothing_behind() {
    for how in [How::Fork, How::Template] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = gitquarry_test_support::ctx(dir.path());
        let alice = OwnerRef::User(gitquarry_test_support::account(&ctx, "alice", None).await.uid);
        let source = source(&ctx).await;
        let size = PACK_BYTES + LFS_BYTES;
        set_storage_quota(&ctx, "alice", Some(size * 2 - 1), Locale::En)
            .await
            .unwrap();

        // Exactly the first one fits, the second is a byte too many.
        copy(&ctx, how, &source, "alice/one", &alice).await.unwrap().unwrap();
        let before = ctx.backend.list_prefix("repos/").await.unwrap();
        let Err(err) = copy(&ctx, how, &source, "alice/two", &alice).await else {
            panic!("{how:?} went over the quota");
        };

        let refused = err.downcast_ref::<OverQuota>().expect("refused for the quota");
        assert_eq!((refused.incoming, refused.used), (size, size), "{how:?}");
        assert!(ctx.resolve_repo("alice/two").await.unwrap().is_none(), "{how:?}");
        assert_eq!(ctx.backend.list_prefix("repos/").await.unwrap(), before, "{how:?}");

        set_storage_quota(&ctx, "alice", Some(size * 2), Locale::En)
            .await
            .unwrap();
        assert!(copy(&ctx, how, &source, "alice/two", &alice).await.unwrap().is_some());
    }
}
