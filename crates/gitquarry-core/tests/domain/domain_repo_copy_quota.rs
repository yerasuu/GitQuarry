//! `domain::repo::fork` and `create_from_template` weigh the copy against
//! what is left of its owner's storage quota before they copy anything, and
//! what is under way to an owner counts for the next copy or move to them.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::user::set_storage_quota;
use gitquarry_core::domain::repo::{self, MoveOverQuota};
use gitquarry_core::owner_quota::OverQuota;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::settings::put_repo_config;
use gitquarry_i18n::Locale;
use gitquarry_test_support::leaving_client::HeldWrite;
use std::sync::Arc;
use std::time::Duration;

const PACK_BYTES: u64 = 400;
const LFS_BYTES: u64 = 100;

#[derive(Debug, Clone, Copy)]
enum How {
    Fork,
    Template,
}

/// A template counted as [`PACK_BYTES`] of git and [`LFS_BYTES`] of LFS.
async fn source(ctx: &AppContext) -> ResolvedRepo {
    template(ctx, "team/proj", PACK_BYTES, LFS_BYTES).await
}

async fn template(ctx: &AppContext, name: &str, pack_bytes: u64, lfs_bytes: u64) -> ResolvedRepo {
    let source = repo::create(ctx, name, None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let (config, etag) = source.remote.get_repo_config().await.unwrap();
    let config = RepoConfig {
        pack_bytes,
        lfs_bytes,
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
        let _ = set_storage_quota(&ctx, "alice", Some(size * 2 - 1), Locale::En)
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

        let _ = set_storage_quota(&ctx, "alice", Some(size * 2), Locale::En)
            .await
            .unwrap();
        assert!(copy(&ctx, how, &source, "alice/two", &alice).await.unwrap().is_some());
    }
}

/// A copy of an empty repo takes no room.
#[tokio::test]
async fn an_empty_repo_is_copied_to_an_owner_over_the_quota() {
    for how in [How::Fork, How::Template] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = gitquarry_test_support::ctx(dir.path());
        let alice = OwnerRef::User(gitquarry_test_support::account(&ctx, "alice", None).await.uid);
        let source = source(&ctx).await;
        let empty = template(&ctx, "team/empty", 0, 0).await;
        copy(&ctx, how, &source, "alice/one", &alice).await.unwrap().unwrap();
        let _ = set_storage_quota(&ctx, "alice", Some(1), Locale::En).await.unwrap();

        let Err(err) = copy(&ctx, how, &source, "alice/two", &alice).await else {
            panic!("{how:?} went over the quota");
        };
        assert!(err.is::<OverQuota>(), "{how:?}: {err:#}");
        let copied = copy(&ctx, how, &empty, "alice/empty", &alice).await.unwrap();
        assert!(copied.is_some(), "{how:?}");
    }
}

/// While a copy to alice waits to write its manifest, neither another copy nor
/// a move may take the room it was given; once it is stored, or has failed, the
/// next one is weighed against what the bucket holds.
#[tokio::test]
async fn what_is_under_way_counts_against_the_quota() {
    for how in [How::Fork, How::Template] {
        let dir = tempfile::tempdir().unwrap();
        let base = gitquarry_test_support::ctx(dir.path());
        let held = HeldWrite::over(Arc::clone(&base.backend));
        let ctx = AppContext {
            backend: held.clone(),
            ..base
        };
        let alice = OwnerRef::User(gitquarry_test_support::account(&ctx, "alice", None).await.uid);
        let source = source(&ctx).await;
        let size = PACK_BYTES + LFS_BYTES;
        let _ = set_storage_quota(&ctx, "alice", Some(size * 2 - 1), Locale::En)
            .await
            .unwrap();

        held.arm("/refs.json");
        let both = async {
            tokio::join!(copy(&ctx, how, &source, "alice/one", &alice), async {
                held.reached().await;
                let copied = copy(&ctx, how, &source, "alice/two", &alice).await;
                let moved = repo::rename(
                    &ctx,
                    &source,
                    "team/proj",
                    "alice/moved",
                    alice.clone(),
                    None,
                    Locale::En,
                )
                .await;
                held.let_go();
                (copied, moved)
            })
        };
        let (first, (copied, moved)) = tokio::time::timeout(Duration::from_secs(60), both).await.unwrap();

        assert!(first.unwrap().is_some(), "{how:?}");
        let Err(err) = copied else {
            panic!("{how:?}: two copies went over the quota together");
        };
        assert!(err.is::<OverQuota>(), "{how:?}: {err:#}");
        let expected = MoveOverQuota { repo_bytes: size }.message(Locale::En);
        assert_eq!(moved.unwrap_err().to_string(), expected, "{how:?}");

        // Counted once now, as stored, and no longer as under way.
        let _ = set_storage_quota(&ctx, "alice", Some(size * 2), Locale::En)
            .await
            .unwrap();
        assert!(copy(&ctx, how, &source, "alice/two", &alice).await.unwrap().is_some());
    }
}

/// Room held for a copy that never came to be is free again.
#[tokio::test]
async fn a_copy_that_does_not_happen_gives_its_room_back() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = OwnerRef::User(gitquarry_test_support::account(&ctx, "alice", None).await.uid);
    let source = source(&ctx).await;
    let size = PACK_BYTES + LFS_BYTES;
    let _ = set_storage_quota(&ctx, "alice", Some(size), Locale::En).await.unwrap();

    for how in [How::Fork, How::Template] {
        let taken = copy(&ctx, how, &source, "team/proj", &alice).await.unwrap();
        assert!(taken.is_none(), "{how:?}");
    }
    assert!(
        copy(&ctx, How::Fork, &source, "alice/one", &alice)
            .await
            .unwrap()
            .is_some()
    );
}
