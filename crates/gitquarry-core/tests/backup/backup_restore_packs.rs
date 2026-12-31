//! The names a restore gives a repo's packs: never one that a repack under way
//! may delete, and never more copies than it takes.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::{Mode, RepoRestoreReport, restore_repo};
use gitquarry_core::backup::snapshot;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::domain::repo;
use gitquarry_core::maintenance::repack::{RepackOutcome, repack_repo};
use gitquarry_core::storage::remote::{
    CatalogPack, Manifest, PACK_CATALOG_FORMAT, PackCatalog, PackKind, PackTier, RetiredPack,
};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, put_json};
use gitquarry_core::{git, mirror};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Work, backend};
use std::sync::Arc;

const MAIN: &str = "refs/heads/main";

/// A repo whose `main` took two pushes, and so has two packs, with a replica and
/// a snapshot of it.
struct BackedUp {
    _dirs: [tempfile::TempDir; 2],
    ctx: AppContext,
    backup: Arc<dyn Backend>,
    repo: ResolvedRepo,
    first: String,
    head: String,
}

#[derive(Debug, Clone, Copy)]
enum From {
    Replica,
    Snapshot,
}

async fn replicate(ctx: &AppContext, backup: &Arc<dyn Backend>) {
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
    replica::sync(
        &ctx.backend,
        &ctx.cipher,
        backup,
        Selection::default(),
        2,
        ReplicaFloor::Keep,
        &mut run,
    )
    .await
    .unwrap();
    assert!(run.failures.is_empty(), "{:?}", run.failures);
}

async fn restore_from(
    from: From,
    backup: &Arc<dyn Backend>,
    live: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
) -> Vec<String> {
    let mode = Mode::ApplyOverRefs;
    match from {
        From::Replica => {
            let report = restore_repo(backup, live, cipher, uid, None, mode).await.unwrap();
            report.failures
        }
        From::Snapshot => {
            let report = snapshot::restore(backup, cipher, live.as_ref(), cipher, "snap1", mode);
            report.await.unwrap().failures
        }
    }
}

impl BackedUp {
    async fn new() -> Self {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let ctx = gitquarry_test_support::ctx(dirs[0].path());
        let _ = ctx
            .backend
            .put_cas(".conf/encryption.json", b"{\"salt\":\"test\"}".to_vec(), None)
            .await
            .unwrap();
        let repo = gitquarry_test_support::repo(&ctx, "alice/repo").await;
        let work = Work::new().await;
        let first = work.commit(&[("a.txt", "a\n")], "first").await;
        work.push(&repo, MAIN).await;
        let head = work.commit(&[("b.txt", "b\n")], "second").await;
        work.push(&repo, MAIN).await;
        let backup = backend(dirs[1].path());
        replicate(&ctx, &backup).await;
        let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
        let (classes, live) = ([Class::Entities, Class::Git], &ctx.backend);
        let captured = snapshot::capture(live, &ctx.cipher, &backup, &ctx.cipher, "snap1", &classes, 2, &mut run);
        assert!(captured.await.unwrap().complete, "{:?}", run.failures);
        let backed_up = Self {
            _dirs: dirs,
            ctx,
            backup,
            repo,
            first,
            head,
        };
        assert_eq!(backed_up.packs().await.len(), 2);
        backed_up
    }

    async fn packs(&self) -> Vec<String> {
        self.repo.remote.list_pack_names().await.unwrap()
    }

    /// As a force push leaves them: the second pack holds nothing they reach.
    async fn take_main_back_to_first(&self) {
        let (mut manifest, etag) = self.repo.remote.get_manifest().await.unwrap();
        manifest.refs.insert(MAIN.to_string(), self.first.clone());
        let written = self.repo.remote.put_manifest(&manifest, etag.as_deref()).await;
        assert_eq!(written.unwrap(), Cas::Ok);
    }

    async fn restore(&self, mode: Mode) -> RepoRestoreReport {
        let live = &self.ctx.backend;
        restore_repo(&self.backup, live, &self.ctx.cipher, &self.repo.uid, None, mode)
            .await
            .unwrap()
    }

    /// From the bucket alone, as a server that never had the repo clones it.
    async fn assert_whole(&self) {
        let remote = &self.repo.remote;
        let (manifest, _etag): (Manifest, _) = remote.get_manifest().await.unwrap();
        assert_eq!(manifest.refs[MAIN], self.head);
        let copy = tempfile::tempdir().unwrap();
        let format = mirror::stored_object_format(remote).await.unwrap();
        git::init_bare(copy.path(), format).await.unwrap();
        mirror::sync_bare_repo_from_s3(remote, copy.path()).await.unwrap();
        assert!(git::objects_complete(copy.path(), &self.head).await.unwrap());
    }

    fn pack_key(&self, name: &str) -> String {
        format!("repos/{}/objects/pack/{name}.pack", self.repo.uid)
    }
}

async fn damage(b: &dyn Backend, key: &str) {
    let (mut sealed, etag) = b.get(key).await.unwrap();
    *sealed.last_mut().unwrap() ^= 0x01;
    assert_eq!(b.put_cas(key, sealed, etag.as_deref()).await.unwrap(), Cas::Ok);
}

/// The repack has read the refs, which don't need the second commit, and is
/// about to replace both packs when the restore brings back the refs that do.
#[tokio::test]
async fn a_repack_under_way_deletes_nothing_that_a_restore_brings_back() {
    for from in [From::Replica, From::Snapshot] {
        let repo = BackedUp::new().await;
        repo.take_main_back_to_first().await;
        let (backup, live) = (Arc::clone(&repo.backup), Arc::clone(&repo.ctx.backend));
        let (cipher, uid) = (Arc::clone(&repo.ctx.cipher), repo.repo.uid.clone());
        let restore = async move {
            let failures = restore_from(from, &backup, &live, &cipher, &uid).await;
            assert!(failures.is_empty(), "{failures:?}");
        };
        let packs = format!("repos/{}/objects/pack/", repo.repo.uid);
        let busy = Arc::new(Interrupted::new(
            Arc::clone(&repo.ctx.backend),
            Before::Upload,
            packs,
            restore,
        ));
        let repacked = repack_repo(
            &(Arc::clone(&busy) as Arc<dyn Backend>),
            &repo.ctx.cipher,
            &repo.repo.uid,
            git::DEFAULT_MAX_PACK_SIZE_BYTES,
            &repo.ctx.locks,
            async |_: &dyn Backend, _: &Cipher, _: &Uid| Ok(Vec::new()),
        )
        .await
        .unwrap();

        assert!(busy.happened().await);
        assert!(
            matches!(repacked, RepackOutcome::Repacked { deleted: 2, .. }),
            "{from:?}"
        );
        repo.assert_whole().await;
    }
}

#[tokio::test]
async fn restoring_again_adds_no_packs() {
    let repo = BackedUp::new().await;
    let original = repo.packs().await;
    let same = repo.restore(Mode::Apply).await;
    assert_eq!((same.packs_kept, same.replica_objects), (2, 0), "{same:?}");
    assert_eq!(repo.packs().await, original);

    repo.take_main_back_to_first().await;
    // One that fails leaves the live refs, and so finds its own packs again.
    let damaged = repo.pack_key(&original[0]);
    damage(repo.backup.as_ref(), &damaged).await;
    let mut stored = Vec::new();
    for _ in 0..3 {
        let report = repo.restore(Mode::ApplyOverRefs).await;
        assert!(!report.refs_restored && report.failures.len() == 1, "{report:?}");
        stored.push(repo.packs().await);
    }
    assert_eq!(stored[0].len(), 3);
    assert!(stored.iter().all(|packs| *packs == stored[0]), "{stored:?}");

    damage(repo.backup.as_ref(), &damaged).await;
    for mode in [Mode::ApplyOverRefs, Mode::Apply, Mode::Apply] {
        assert!(repo.restore(mode).await.refs_restored);
        assert_eq!(repo.packs().await.len(), 4, "{mode:?}");
    }
    let whole = restore_from(
        From::Snapshot,
        &repo.backup,
        &repo.ctx.backend,
        &repo.ctx.cipher,
        &repo.repo.uid,
    );
    assert_eq!(whole.await, Vec::<String>::new());
    assert_eq!(repo.packs().await.len(), 4);
    repo.assert_whole().await;
}

/// The replica keeps the packs of every round, each under its own names.
#[tokio::test]
async fn rounds_of_purge_restore_and_backup_do_not_multiply_the_packs() {
    let repo = BackedUp::new().await;
    for _ in 0..3 {
        repo::delete(&repo.ctx, &repo.repo, "alice/repo").await.unwrap();
        repo::purge(&repo.ctx, &repo.repo, "alice/repo").await.unwrap();
        let report = repo.restore(Mode::Apply).await;
        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(repo.packs().await.len(), 2);
        repo.assert_whole().await;
        replicate(&repo.ctx, &repo.backup).await;
    }
}

/// Any sync downloads every `.pack` there is, so a new copy beside it isn't enough.
#[tokio::test]
async fn a_damaged_live_pack_is_repaired() {
    for differ in [false, true] {
        let repo = BackedUp::new().await;
        if differ {
            repo.take_main_back_to_first().await;
        }
        let packs = repo.packs().await;
        damage(repo.ctx.backend.as_ref(), &repo.pack_key(&packs[0])).await;

        let report = repo.restore(Mode::ApplyOverRefs).await;

        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(repo.packs().await.len(), if differ { 4 } else { 2 });
        repo.assert_whole().await;
    }
}

#[tokio::test]
async fn the_catalog_names_the_packs_as_they_are_stored() {
    for from in [From::Replica, From::Snapshot] {
        let repo = BackedUp::new().await;
        let names = repo.packs().await;
        let catalog = PackCatalog {
            format: PACK_CATALOG_FORMAT,
            generation: 4,
            packs: vec![CatalogPack {
                name: names[0].clone(),
                pack_bytes: 1,
                idx_bytes: 1,
                kind: PackKind::Push,
                tier: PackTier::Hot,
                created_at: 1,
            }],
            retired: vec![RetiredPack {
                name: names[1].clone(),
                bytes: 1,
                retired_at: 1,
            }],
        };
        let key = format!("repos/{}/packs.json", repo.repo.uid);
        let in_backup = match from {
            From::Replica => key,
            From::Snapshot => format!(".conf/backups/snap1/{key}"),
        };
        let stored = put_json(repo.backup.as_ref(), &in_backup, &catalog, None, &repo.ctx.cipher).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
        repo.take_main_back_to_first().await;

        let live = &repo.ctx.backend;
        let failures = restore_from(from, &repo.backup, live, &repo.ctx.cipher, &repo.repo.uid).await;

        assert_eq!(failures, Vec::<String>::new());
        let (restored, _etag) = repo.repo.remote.get_pack_catalog().await.unwrap().unwrap();
        let mut named = vec![restored.packs[0].name.clone(), restored.retired[0].name.clone()];
        named.sort();
        let mut added = repo.packs().await;
        added.retain(|name| !names.contains(name));
        assert_eq!(named, added, "{from:?}");
        assert_eq!(restored.generation, 5);
    }
}
