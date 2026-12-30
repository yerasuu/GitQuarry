use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, Locks, ResolvedRepo};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::maintenance::repack::{KeptObject, RepackOutcome, repack_repo};
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::{git, mirror, storage};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{Work, ctx};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MAIN: &str = "refs/heads/main";

async fn nothing_kept(_: &dyn Backend, _: &Cipher, _: &Uid) -> Result<Vec<KeptObject>> {
    Ok(Vec::new())
}

/// `main` across two pushes, so two packs. Also returns a commit that was
/// pushed but that no ref of the manifest reaches any more.
async fn two_packs(ctx: &AppContext) -> (ResolvedRepo, Work, String, String) {
    let repo = gitquarry_test_support::repo(ctx, "alice/repo").await;
    let work = Work::new().await;
    work.commit(&[("a.txt", "a\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["checkout", "-q", "-b", "side"]).await;
    let orphan = work.commit(&[("side.txt", "side\n")], "side").await;
    work.push(&repo, MAIN).await;
    gitquarry_test_support::git(work.path(), &["checkout", "-q", "main"]).await;
    gitquarry_test_support::git(work.path(), &["branch", "-q", "-D", "side"]).await;
    let head = work.commit(&[("b.txt", "b\n")], "second").await;
    work.push(&repo, MAIN).await;
    assert_eq!(repo.remote.list_pack_names().await.unwrap().len(), 2);
    (repo, work, head, orphan)
}

/// A bare repo synced from the bucket alone, so it holds exactly what the
/// repo's packs hold now.
async fn fresh_copy(repo: &ResolvedRepo, dir: &Path) {
    git::init_bare(dir, mirror::stored_object_format(&repo.remote).await.unwrap())
        .await
        .unwrap();
    mirror::sync_bare_repo_from_s3(&repo.remote, dir).await.unwrap();
}

#[tokio::test]
async fn repack_consolidates_the_packs_and_records_the_real_size() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, head, orphan) = two_packs(&ctx).await;

    let outcome = repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        nothing_kept,
    )
    .await
    .unwrap();

    let RepackOutcome::Repacked {
        before, after, kept, ..
    } = outcome
    else {
        panic!("expected a repack, got {outcome:?}");
    };
    assert_eq!((before.count, after.count, kept), (2, 1, 0));
    assert_eq!(repo.remote.list_pack_names().await.unwrap().len(), 1);
    let (config, _) = storage::settings::get_repo_config(ctx.backend.as_ref(), repo.uid.as_str(), &ctx.cipher)
        .await
        .unwrap();
    assert_eq!(config.pack_bytes, after.bytes);

    let copy = tempfile::tempdir().unwrap();
    fresh_copy(&repo, copy.path()).await;
    assert!(git::objects_complete(copy.path(), &head).await.unwrap());
    assert!(!git::objects_complete(copy.path(), &orphan).await.unwrap());
}

#[tokio::test]
async fn repack_keeps_what_the_caller_names_although_no_ref_reaches_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, _head, orphan) = two_packs(&ctx).await;
    let kept = async |_: &dyn Backend, _: &Cipher, _: &Uid| {
        Ok(vec![
            KeptObject {
                sha: orphan.clone(),
                reason: "test".to_string(),
            },
            KeptObject {
                sha: "0".repeat(40),
                reason: "already gone".to_string(),
            },
        ])
    };

    let outcome = repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        kept,
    )
    .await
    .unwrap();

    assert!(
        matches!(outcome, RepackOutcome::Repacked { kept: 1, .. }),
        "{outcome:?}"
    );
    let copy = tempfile::tempdir().unwrap();
    fresh_copy(&repo, copy.path()).await;
    assert!(git::objects_complete(copy.path(), &orphan).await.unwrap());
}

/// git writes no branch that isn't a commit, so the repack's own copy of the
/// repo lacks these refs, but the manifest still names what they point at.
#[tokio::test]
async fn repack_keeps_the_objects_of_refs_git_refuses_to_write() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, work, _head, orphan) = two_packs(&ctx).await;
    let run = gitquarry_test_support::git;
    run(work.path(), &["tag", "-a", "-m", "note", "v1", &orphan]).await;
    let tag = run(work.path(), &["rev-parse", "v1"]).await;
    run(work.path(), &["tag", "-d", "v1"]).await;
    std::fs::write(work.path().join("loose.txt"), "only a ref names this\n").unwrap();
    let blob = run(work.path(), &["hash-object", "-w", "loose.txt"]).await;
    for (name, oid) in [("a-tag", &tag), ("a-blob", &blob)] {
        std::fs::write(work.git_dir().join("refs/heads").join(name), format!("{oid}\n")).unwrap();
    }
    work.push(&repo, MAIN).await;

    for _ in 0..2 {
        repack_repo(
            &ctx.backend,
            &ctx.cipher,
            &repo.uid,
            git::DEFAULT_MAX_PACK_SIZE_BYTES,
            &ctx.locks,
            nothing_kept,
        )
        .await
        .unwrap();

        let copy = tempfile::tempdir().unwrap();
        fresh_copy(&repo, copy.path()).await;
        for oid in [&tag, &orphan, &blob] {
            assert!(git::objects_complete(copy.path(), oid).await.unwrap(), "{oid}");
        }
        work.commit(&[("c.txt", "c\n")], "third").await;
        work.push(&repo, MAIN).await;
    }
}

#[tokio::test]
async fn repack_of_a_single_pack_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "alice/repo").await;
    let work = Work::new().await;
    work.commit(&[("a.txt", "a\n")], "first").await;
    work.push(&repo, MAIN).await;
    let packs = repo.remote.list_pack_names().await.unwrap();

    let outcome = repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        nothing_kept,
    )
    .await
    .unwrap();

    assert!(
        matches!(outcome, RepackOutcome::AlreadyPacked(stats) if stats.count == 1),
        "{outcome:?}"
    );
    assert_eq!(repo.remote.list_pack_names().await.unwrap(), packs);
}

#[tokio::test]
async fn repack_leaves_every_old_pack_when_the_kept_objects_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, _head, _orphan) = two_packs(&ctx).await;
    let packs = repo.remote.list_pack_names().await.unwrap();
    let failing =
        async |_: &dyn Backend, _: &Cipher, _: &Uid| -> Result<Vec<KeptObject>> { bail!("records unreadable") };

    let result = repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        failing,
    )
    .await;

    assert!(result.is_err());
    assert_eq!(repo.remote.list_pack_names().await.unwrap(), packs);
}

/// A push of this process holds the repo's lock for its whole request
/// (`AppContext::open_mirror`), so a repack waiting on it can't list the
/// packs before that push's own pack is in.
#[tokio::test]
async fn repack_waits_for_the_repo_lock() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, _head, _orphan) = two_packs(&ctx).await;
    let packs = repo.remote.list_pack_names().await.unwrap();
    let push = ctx.locks.lock(repo.uid.as_str()).await;

    let repack = repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        nothing_kept,
    );
    tokio::pin!(repack);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut repack)
            .await
            .is_err()
    );
    assert_eq!(repo.remote.list_pack_names().await.unwrap(), packs);

    drop(push);
    let outcome = repack.await.unwrap();
    assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
}

/// A push landing mid-repack (the repack holds a private `Locks`, so the
/// push isn't excluded) keeps its pack, and the counter must end up at the
/// bucket's real total rather than at a total measured before that push.
#[tokio::test]
async fn repack_counts_a_pack_pushed_while_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, work, _head, _orphan) = two_packs(&ctx).await;
    let private_locks = Locks::default();
    let push_midway = async |_: &dyn Backend, _: &Cipher, _: &Uid| {
        work.commit(&[("c.txt", "c\n")], "third").await;
        work.push(&repo, MAIN).await;
        Ok(Vec::new())
    };

    let outcome = repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &private_locks,
        push_midway,
    )
    .await
    .unwrap();

    let RepackOutcome::Repacked { after, .. } = outcome else {
        panic!("expected a repack, got {outcome:?}");
    };
    assert_eq!(after.count, 2);
    let (config, _) = storage::settings::get_repo_config(ctx.backend.as_ref(), repo.uid.as_str(), &ctx.cipher)
        .await
        .unwrap();
    assert_eq!(config.pack_bytes, after.bytes);
}

/// The purge lists the repo's packs before the new one is there.
#[tokio::test]
async fn a_repo_purged_while_it_is_repacked_keeps_no_pack() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, _head, _orphan) = two_packs(&ctx).await;
    let purged = async |_: &dyn Backend, _: &Cipher, _: &Uid| {
        gitquarry_core::domain::repo::delete(&ctx, &repo, "alice/repo").await?;
        gitquarry_core::domain::repo::purge(&ctx, &repo, "alice/repo").await?;
        Ok(Vec::new())
    };

    let outcome = repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &Locks::default(),
        purged,
    )
    .await;

    let left = storage::list_all_keys(ctx.backend.as_ref(), &format!("repos/{}/", repo.uid)).await;
    assert_eq!(left.unwrap(), Vec::<String>::new());
    let error = outcome.unwrap_err().to_string();
    assert!(error.contains("purged"), "{error}");
}

/// `gitquarry repack` has locks of its own, so a server may sync its mirror when the refs were read
/// but the old packs are still there.
#[tokio::test]
async fn a_mirror_synced_during_the_repack_drops_the_old_packs_afterwards() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, head, _orphan) = two_packs(&ctx).await;
    let synced_midway = async |_: &dyn Backend, _: &Cipher, _: &Uid| {
        let mirror = ctx.open_mirror_read(&repo).await?;
        assert_eq!(git::local_pack_names(&mirror.path).await?.len(), 2);
        Ok(Vec::new())
    };

    repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &Locks::default(),
        synced_midway,
    )
    .await
    .unwrap();

    let mirror = ctx.open_mirror_read(&repo).await.unwrap();
    let mut local: Vec<_> = git::local_pack_names(&mirror.path).await.unwrap().into_iter().collect();
    local.sort();
    assert_eq!(local, repo.remote.list_pack_names().await.unwrap());
    assert!(git::objects_complete(&mirror.path, &head).await.unwrap());
}

/// What says that objects are still needed may have been written by another process a moment ago.
#[tokio::test]
async fn the_kept_objects_are_not_read_from_the_cache() {
    const RECORD: &str = "record";
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, ..) = two_packs(&ctx).await;
    let cached: Arc<dyn Backend> = Arc::new(s3db::CachedBackend::new(
        Arc::clone(&ctx.backend),
        s3db::CacheConfig::default(),
    ));
    let _ = ctx.backend.put_cas(RECORD, b"old".to_vec(), None).await.unwrap();
    let (_, etag) = cached.get(RECORD).await.unwrap();
    let written = ctx.backend.put_cas(RECORD, b"new".to_vec(), etag.as_deref()).await;
    assert_eq!(written.unwrap(), storage::Cas::Ok);
    assert_eq!(cached.get(RECORD).await.unwrap().0, b"old");
    let kept = async |backend: &dyn Backend, _: &Cipher, _: &Uid| {
        assert_eq!(backend.get(RECORD).await?.0, b"new");
        assert!(backend.delete(RECORD).await.is_err());
        Ok(Vec::new())
    };

    let outcome = repack_repo(
        &cached,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        kept,
    )
    .await
    .unwrap();

    assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
}

/// Its objects are in the new pack too, so nothing is lost, but the repo still
/// takes the room a repack was run to free.
#[tokio::test]
async fn an_old_pack_the_bucket_keeps_is_told_and_the_others_go() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, head, _orphan) = two_packs(&ctx).await;
    let old = repo.remote.list_pack_names().await.unwrap();
    let keys = storage::list_all_keys(ctx.backend.as_ref(), &format!("repos/{}/", repo.uid))
        .await
        .unwrap();
    let kept = keys
        .iter()
        .find_map(|key| key.strip_suffix(&format!("{}.pack", old[0])))
        .map(|dir| format!("{dir}{}", old[0]))
        .unwrap();
    let refusing = Undeletable::over(Arc::clone(&ctx.backend), &kept);

    let outcome = repack_repo(
        &refusing,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        nothing_kept,
    )
    .await;

    let error = outcome.unwrap_err().to_string();
    assert!(error.contains("1 of 2 old packs"), "{error}");
    let left = repo.remote.list_pack_names().await.unwrap();
    assert!(left.contains(&old[0]) && !left.contains(&old[1]), "{left:?}");
    assert_eq!(left.len(), 2, "{left:?}");
    let copy = tempfile::tempdir().unwrap();
    fresh_copy(&repo, copy.path()).await;
    assert!(git::objects_complete(copy.path(), &head).await.unwrap());
}

/// The key of the `.idx` of each of the repo's packs.
async fn indexes(ctx: &AppContext, repo: &ResolvedRepo) -> Vec<String> {
    let keys = storage::list_all_keys(ctx.backend.as_ref(), &format!("repos/{}/objects/pack/", repo.uid))
        .await
        .unwrap();
    keys.into_iter().filter(|key| key.ends_with(".idx")).collect()
}

/// As the bucket has a pack while it is uploaded, or one of which it deleted
/// only the `.idx`.
#[tokio::test]
async fn a_repo_with_a_pack_that_has_no_index_is_synced_whole() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, head, orphan) = two_packs(&ctx).await;
    for idx in indexes(&ctx, &repo).await {
        let _ = ctx.backend.delete(&idx).await.unwrap();
    }

    let copy = tempfile::tempdir().unwrap();
    fresh_copy(&repo, copy.path()).await;

    for sha in [&head, &orphan] {
        assert!(git::objects_complete(copy.path(), sha).await.unwrap());
    }
    gitquarry_test_support::git(copy.path(), &["fsck", "--full", "--strict"]).await;
    let mut names: Vec<_> = std::fs::read_dir(git::objects_pack_dir(copy.path()))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let packs = repo.remote.list_pack_names().await.unwrap();
    let expected: Vec<_> = packs
        .iter()
        .flat_map(|name| [format!("{name}.idx"), format!("{name}.pack")])
        .collect();
    assert_eq!(names, expected);
}

/// What only that pack holds, and no ref reaches, is as needed as before.
#[tokio::test]
async fn a_repack_replaces_a_pack_that_has_no_index_and_keeps_what_it_held() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, head, orphan) = two_packs(&ctx).await;
    for idx in indexes(&ctx, &repo).await {
        let _ = ctx.backend.delete(&idx).await.unwrap();
    }
    let kept = async |_: &dyn Backend, _: &Cipher, _: &Uid| {
        Ok(vec![KeptObject {
            sha: orphan.clone(),
            reason: "test".to_string(),
        }])
    };

    let outcome = repack_repo(
        &ctx.backend,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        kept,
    )
    .await
    .unwrap();

    assert!(
        matches!(
            outcome,
            RepackOutcome::Repacked {
                deleted: 2,
                kept: 1,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(repo.remote.list_pack_names().await.unwrap().len(), 1);
    assert_eq!(indexes(&ctx, &repo).await.len(), 1);
    let copy = tempfile::tempdir().unwrap();
    fresh_copy(&repo, copy.path()).await;
    for sha in [&head, &orphan] {
        assert!(git::objects_complete(copy.path(), sha).await.unwrap());
    }
}

/// The key of an `.idx` alone, as a bucket leaves it that deleted only the
/// `.pack`.
async fn lone_index(ctx: &AppContext, repo: &ResolvedRepo) -> String {
    let key = format!("repos/{}/objects/pack/pack-{}.idx", repo.uid, "a".repeat(40));
    let _ = ctx.backend.put_cas(&key, b"index".to_vec(), None).await.unwrap();
    key
}

#[tokio::test]
async fn a_repack_deletes_an_index_whose_pack_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, ..) = two_packs(&ctx).await;

    // The second one finds a single pack, and nothing to consolidate.
    for _ in 0..2 {
        let lone = lone_index(&ctx, &repo).await;
        repack_repo(
            &ctx.backend,
            &ctx.cipher,
            &repo.uid,
            git::DEFAULT_MAX_PACK_SIZE_BYTES,
            &ctx.locks,
            nothing_kept,
        )
        .await
        .unwrap();

        let left = indexes(&ctx, &repo).await;
        assert!(!left.contains(&lone), "{left:?}");
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(repo.remote.list_pack_names().await.unwrap().len(), 1);
    }
}

/// A listing that isn't of one moment can see the end of an upload and not its
/// beginning.
#[tokio::test]
async fn a_repack_leaves_an_index_whose_pack_a_later_listing_has() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, ..) = two_packs(&ctx).await;
    let idx = lone_index(&ctx, &repo).await;
    let pack = idx.replace(".idx", ".pack");
    let (bucket, landed) = (Arc::clone(&ctx.backend), pack.clone());
    let manifest = format!("repos/{}/refs.json", repo.uid);
    let backend = Arc::new(Interrupted::new(
        Arc::clone(&ctx.backend),
        Before::Put,
        manifest,
        async move {
            let _ = bucket.put_cas(&landed, b"pack".to_vec(), None).await.unwrap();
        },
    ));
    let bucket: Arc<dyn Backend> = backend.clone();

    // Whatever comes of the repack: this pack is none git can read.
    let _ = repack_repo(
        &bucket,
        &ctx.cipher,
        &repo.uid,
        git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &ctx.locks,
        nothing_kept,
    )
    .await;

    assert!(backend.happened().await);
    assert!(indexes(&ctx, &repo).await.contains(&idx));
}

/// The name of the only pack of `repo` that has `sha`.
async fn pack_with(repo: &ResolvedRepo, sha: &str) -> String {
    for name in repo.remote.list_pack_names().await.unwrap() {
        let copy = tempfile::tempdir().unwrap();
        git::init_bare(copy.path(), git::ObjectFormat::Sha1).await.unwrap();
        let packs = git::objects_pack_dir(copy.path());
        repo.remote.download_pack(&name, &packs).await.unwrap();
        if git::objects_complete(copy.path(), sha).await.unwrap() {
            return name;
        }
    }
    panic!("no pack has {sha}");
}

/// `repo` as another process sees it, one that runs `change` right before it
/// downloads the pack that has `sha`.
async fn seen_during(
    ctx: &AppContext,
    repo: &ResolvedRepo,
    sha: &str,
    change: impl Future<Output = ()> + Send + 'static,
) -> (ResolvedRepo, Arc<Interrupted>) {
    let pack = pack_with(repo, sha).await;
    let bucket = Arc::new(Interrupted::new(
        Arc::clone(&ctx.backend),
        Before::Download,
        format!("repos/{}/objects/pack/{pack}.idx", repo.uid),
        change,
    ));
    let backend: Arc<dyn Backend> = bucket.clone();
    let seen = ResolvedRepo {
        remote: another(ctx, backend).remote_for_uid(&repo.uid),
        uid: repo.uid.clone(),
    };
    (seen, bucket)
}

/// What `gitquarry repack` does beside a server. On a thread of its own, as the
/// future of `repack_repo` can't be proved `Send`.
async fn repack_all(ctx: AppContext, uid: Uid) {
    let runtime = tokio::runtime::Handle::current();
    let repack = move || {
        runtime.block_on(repack_repo(
            &ctx.backend,
            &ctx.cipher,
            &uid,
            git::DEFAULT_MAX_PACK_SIZE_BYTES,
            &Locks::default(),
            nothing_kept,
        ))
    };
    let outcome = tokio::task::spawn_blocking(repack).await.unwrap().unwrap();
    assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
}

/// Another process on the bucket of `ctx`.
fn another(ctx: &AppContext, backend: Arc<dyn Backend>) -> AppContext {
    AppContext {
        backend,
        cipher: Arc::clone(&ctx.cipher),
        ..gitquarry_test_support::ctx(&ctx.mirrors_root)
    }
}

#[tokio::test]
async fn a_repo_repacked_while_it_is_synced_is_synced_whole() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, head, _orphan) = two_packs(&ctx).await;
    let repack = repack_all(another(&ctx, ctx.backend()), repo.uid.clone());
    let (seen, bucket) = seen_during(&ctx, &repo, &head, repack).await;

    let copy = tempfile::tempdir().unwrap();
    fresh_copy(&seen, copy.path()).await;

    assert!(bucket.happened().await);
    assert!(git::objects_complete(copy.path(), &head).await.unwrap());
    // Without what the first try downloaded.
    mirror::sync_bare_repo_from_s3(&repo.remote, copy.path()).await.unwrap();
    let packs = repo.remote.list_pack_names().await.unwrap();
    assert_eq!(packs.len(), 1);
    assert_eq!(
        git::local_pack_names(copy.path()).await.unwrap(),
        packs.into_iter().collect()
    );
}

/// `main` moved to `to`, and then the objects only its old place reached dropped.
async fn move_and_repack(ctx: AppContext, uid: Uid, to: String) {
    let remote = ctx.remote_for_uid(&uid);
    let (mut manifest, etag) = remote.get_manifest().await.unwrap();
    manifest.refs.insert(MAIN.to_string(), to);
    let written = remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    assert_eq!(written, storage::Cas::Ok);
    repack_all(ctx, uid).await;
}

/// The object the ref named when the sync began is in no pack any more.
#[tokio::test]
async fn a_ref_moved_and_its_repo_repacked_during_a_sync_ends_where_it_was_moved() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, head, orphan) = two_packs(&ctx).await;
    let change = move_and_repack(another(&ctx, ctx.backend()), repo.uid.clone(), orphan.clone());
    let (seen, bucket) = seen_during(&ctx, &repo, &head, change).await;

    let copy = tempfile::tempdir().unwrap();
    fresh_copy(&seen, copy.path()).await;

    assert!(bucket.happened().await);
    let main = gitquarry_test_support::git(copy.path(), &["rev-parse", MAIN]).await;
    assert_eq!(main, orphan);
    assert!(!git::objects_complete(copy.path(), &head).await.unwrap());
}

/// The cache still has the refs of before, which the mirror goes by, and the
/// bucket has lost what they name.
#[tokio::test]
async fn a_mirror_synced_to_cached_refs_keeps_the_objects_they_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let (repo, _work, head, orphan) = two_packs(&ctx).await;
    let copy = tempfile::tempdir().unwrap();
    fresh_copy(&repo, copy.path()).await;
    // One more write, or the mirror is known to be up to date.
    let (manifest, etag) = repo.remote.get_manifest().await.unwrap();
    let written = repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    assert_eq!(written, storage::Cas::Ok);
    let cached = s3db::CachedBackend::new(Arc::clone(&ctx.backend), s3db::CacheConfig::default());
    let cached = another(&ctx, Arc::new(cached)).remote_for_uid(&repo.uid);
    assert_eq!(cached.get_manifest().await.unwrap().0.refs[MAIN], head);
    move_and_repack(another(&ctx, ctx.backend()), repo.uid.clone(), orphan.clone()).await;

    let main = async || gitquarry_test_support::git(copy.path(), &["rev-parse", MAIN]).await;
    mirror::sync_bare_repo_from_s3(&cached, copy.path()).await.unwrap();
    assert!(git::objects_complete(copy.path(), &main().await).await.unwrap());

    mirror::sync_bare_repo_from_s3(&cached, copy.path()).await.unwrap();
    assert_eq!(main().await, orphan);
    assert!(!git::objects_complete(copy.path(), &head).await.unwrap());
}
