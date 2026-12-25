//! The repack a push starts by itself, `[maintenance] repack_at_packs`.

use futures::future::BoxFuture;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::events::{RepoEvent, emit};
use gitquarry_core::maintenance::auto::push_consumer;
use gitquarry_core::maintenance::repack::{KeptObject, ReadKeptObjects, pack_stats};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, settings};
use gitquarry_core::{git, mirror};
use gitquarry_test_support::{Work, ctx, no_kept_objects};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const MAIN: &str = "refs/heads/main";
const AT_PACKS: usize = 3;

async fn with_auto_repack(root: &Path, kept_objects: ReadKeptObjects) -> (Arc<AppContext>, ResolvedRepo) {
    let ctx = Arc::new(ctx(root));
    ctx.events
        .register(push_consumer(Arc::clone(&ctx), AT_PACKS, kept_objects));
    let repo = gitquarry_test_support::repo(&ctx, "alice/repo").await;
    (ctx, repo)
}

/// One commit more on `main`, in a pack of its own, announced as the server does.
async fn push(ctx: &AppContext, repo: &ResolvedRepo, work: &Work, file: &str) -> String {
    let head = work.commit(&[(file, file)], file).await;
    work.push(repo, MAIN).await;
    announce(ctx, repo);
    head
}

fn announce(ctx: &AppContext, repo: &ResolvedRepo) {
    let event = RepoEvent::Push {
        repo_uid: repo.uid.clone(),
        refs: Vec::new(),
        pusher: None,
    };
    emit(ctx, event);
}

/// Waits for everything the events started.
async fn settled(ctx: &AppContext) {
    let done = tokio::time::timeout(Duration::from_secs(60), async {
        while ctx.shutdown.in_flight().tasks > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    done.await.expect("the automatic repack never ended");
}

async fn stored_packs(repo: &ResolvedRepo) -> Vec<String> {
    repo.remote.list_pack_names().await.unwrap()
}

#[tokio::test]
async fn a_push_that_reaches_the_number_of_packs_repacks_and_earlier_ones_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = with_auto_repack(dir.path(), no_kept_objects).await;
    let work = Work::new().await;
    for (file, packs) in [("a", 1), ("b", 2)] {
        push(&ctx, &repo, &work, file).await;
        settled(&ctx).await;
        assert_eq!(stored_packs(&repo).await.len(), packs);
    }
    let mirror = ctx.open_mirror(&repo).await.unwrap().path.clone();

    let head = push(&ctx, &repo, &work, "c").await;
    settled(&ctx).await;

    let stored = stored_packs(&repo).await;
    assert_eq!(stored.len(), 1);
    drop(ctx.open_mirror(&repo).await.unwrap());
    let local: Vec<_> = git::local_pack_names(&mirror).await.unwrap().into_iter().collect();
    assert_eq!(local, stored);
    assert!(git::objects_complete(&mirror, &head).await.unwrap());
}

/// What a hook that failed between its upload and the manifest leaves: a pack nothing names, which the
/// total never counted.
#[tokio::test]
async fn packs_left_by_a_failed_push_count_and_go_and_the_total_is_corrected() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = with_auto_repack(dir.path(), no_kept_objects).await;
    let work = Work::new().await;
    let head = push(&ctx, &repo, &work, "a").await;
    let failed = Work::new().await;
    let orphan = failed.commit(&[("lost", "lost")], "never landed").await;
    let packs = tempfile::tempdir().unwrap();
    let pack = git::pack_all_objects(&failed.git_dir(), packs.path(), 1 << 30)
        .await
        .unwrap()
        .unwrap();
    for n in ["1", "2"] {
        let name = format!("{}{n}", &pack.base_name[..pack.base_name.len() - 1]);
        repo.remote
            .upload_pack(&name, &pack.pack_path, &pack.idx_path)
            .await
            .unwrap();
    }

    announce(&ctx, &repo);
    settled(&ctx).await;

    assert_eq!(stored_packs(&repo).await.len(), 1);
    let measured = pack_stats(ctx.backend.as_ref(), &repo.uid).await.unwrap();
    let (config, _) = settings::get_repo_config(ctx.backend.as_ref(), repo.uid.as_str(), &ctx.cipher)
        .await
        .unwrap();
    assert_eq!(config.pack_bytes, measured.bytes);
    let copy = tempfile::tempdir().unwrap();
    git::init_bare(copy.path(), git::ObjectFormat::Sha1).await.unwrap();
    mirror::sync_bare_repo_from_s3(&repo.remote, copy.path()).await.unwrap();
    assert!(git::objects_complete(copy.path(), &head).await.unwrap());
    assert!(!git::objects_complete(copy.path(), &orphan).await.unwrap());
}

#[tokio::test]
async fn the_repack_and_the_cleanup_of_the_mirror_wait_for_whoever_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = with_auto_repack(dir.path(), no_kept_objects).await;
    let work = Work::new().await;
    for file in ["a", "b", "c"] {
        work.commit(&[(file, file)], file).await;
        work.push(&repo, MAIN).await;
    }
    let reader = ctx.open_mirror_read(&repo).await.unwrap();
    let before = git::local_pack_names(&reader.path).await.unwrap();

    announce(&ctx, &repo);
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(ctx.shutdown.in_flight().tasks, 1, "the repack didn't wait");
    assert_eq!(stored_packs(&repo).await.len(), 3);
    assert_eq!(git::local_pack_names(&reader.path).await.unwrap(), before);
    drop(reader);
    settled(&ctx).await;
    assert_eq!(stored_packs(&repo).await.len(), 1);
}

#[tokio::test]
async fn a_repo_whose_repack_failed_is_not_tried_again_at_the_next_push() {
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    fn unreadable<'a>(_: &'a dyn Backend, _: &'a Cipher, _: &'a Uid) -> BoxFuture<'a, anyhow::Result<Vec<KeptObject>>> {
        ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { anyhow::bail!("records unreadable") })
    }
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = with_auto_repack(dir.path(), unreadable).await;
    let work = Work::new().await;

    for file in ["a", "b", "c", "d"] {
        push(&ctx, &repo, &work, file).await;
        settled(&ctx).await;
    }

    assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 1);
    assert_eq!(stored_packs(&repo).await.len(), 4);
}
