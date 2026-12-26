//! Consolidates a repo's accumulated small packs (one per push — see the "no
//! remote repack" limitation in the README) into as few new ones as fit
//! under a size cap. Downloads every pack into a throwaway local mirror,
//! runs `git repack -a -d` there ([`crate::git::repack`]), uploads whatever
//! new pack(s) that produced, confirms they're on the remote, then deletes
//! the old ones — same "confirm before delete" discipline as
//! `migrate-repos-prefix` and `webui::repo_settings`'s move/delete. The
//! manifest is rewritten with the same refs, only to make concurrent writers
//! notice: a client never sees different content, just fewer/bigger files
//! backing it.
//!
//! `git repack -a -d` leaves out every object no ref reaches, so the objects
//! of a ref an external mirror deleted would go with the first repack after
//! the deletion, and with them the mirror's promise that the ref can be
//! restored (`docs/external-mirror-concept.md` §8.1); the same goes for a sha
//! a forced sync overwrote (§8.3). The caller names what must survive anyway
//! ([`KeptObject`]); core can't read mirrors itself,
//! `gitquarry-mirror-external` depends on core, not the other way round.

use crate::app::Locks;
use crate::crypto::Cipher;
use crate::storage::remote::{Remote, RepoStore};
use crate::storage::uid::Uid;
use crate::storage::uncached::Uncached;
use crate::storage::{Backend, Cas};
use crate::{git, storage, validate};
use anyhow::{Context, Result, bail};
use futures::future::BoxFuture;
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::OwnedRwLockWriteGuard;
use tracing::{info, warn};

/// An object [`repack_repo`] keeps although no ref of the manifest reaches
/// it, with everything it reaches.
#[derive(Debug)]
pub struct KeptObject {
    pub sha: String,
    /// Who needs it, for the operator's log.
    pub reason: String,
}

/// Reads every [`KeptObject`] of a repo. A failure means there may be more, so
/// whoever deletes packs must then leave them.
pub type ReadKeptObjects = for<'a> fn(&'a dyn Backend, &'a Cipher, &'a Uid) -> BoxFuture<'a, Result<Vec<KeptObject>>>;

/// How many `.pack` files a repo has in the bucket and what they weigh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackStats {
    pub count: usize,
    pub bytes: u64,
}

#[derive(Debug)]
pub enum RepackOutcome {
    /// One pack or none: no pack was written or deleted.
    AlreadyPacked(PackStats),
    Repacked {
        before: PackStats,
        after: PackStats,
        /// Old packs removed from the bucket.
        deleted: usize,
        /// [`KeptObject`]s whose objects were still there and survived.
        kept: usize,
    },
}

/// Repacks `repo_uid` holding its exclusive lock in `mirror_locks` from the
/// first pack listing to the last delete. The lock only spares writers that
/// take the same [`Locks`] a retry; correctness doesn't rest on it, since
/// `gitquarry repack` runs beside a server with locks of its own.
///
/// What protects a writer outside the lock is the order here: list the packs,
/// give the manifest a new etag, read the refs. A pack uploaded before the
/// listing has its refs in the manifest by the time they are read, or its
/// writer conflicts and uploads again under a name that isn't in the listing.
/// A pack uploaded later isn't in the listing either, so it stays, outside the
/// new pack until the next repack.
///
/// `kept_objects` is called once the throwaway mirror holds the manifest's
/// refs, never before: a ref deleted after that read is still in the mirror,
/// and one deleted before it has its record written first (the deleting side
/// records before it deletes), so no object is missed between the two reads.
/// It runs with the lock held, so it must not take this repo's lock itself. The
/// backend it gets is read-only and never answers from the read cache, where a
/// record another process has just written may be missing.
///
/// It also deletes each `.idx` whose `.pack` is gone, as [`delete_lone_indexes`]
/// does, and only logs a failure to: nothing reads them.
///
/// Afterwards the repo's best-effort `pack_bytes` counter is set to the
/// measured total with a CAS, correcting the drift `mirror::hook` (which only
/// ever adds) accumulates without overwriting a concurrent push's bump.
///
/// # Errors
///
/// Any failure before the new packs are confirmed in the bucket leaves every
/// old pack in place. That includes a failure of `kept_objects`: what it
/// couldn't read might need keeping. Or the repo was purged meanwhile, and none
/// of the new packs stays in the bucket. Or the bucket kept some of the old
/// packs, with everything else done.
pub async fn repack_repo(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    repo_uid: &Uid,
    max_pack_size_bytes: u64,
    mirror_locks: &Locks,
    kept_objects: impl AsyncFn(&dyn Backend, &Cipher, &Uid) -> Result<Vec<KeptObject>>,
) -> Result<RepackOutcome> {
    let copy = match prepare(backend, cipher, repo_uid, mirror_locks).await? {
        Prepared::AlreadyPacked(stats) => return Ok(RepackOutcome::AlreadyPacked(stats)),
        Prepared::Ready(copy) => copy,
    };
    let kept = kept_objects(&Uncached(Arc::clone(backend)), cipher, repo_uid).await?;
    finish(copy, &kept, backend.as_ref(), cipher, repo_uid, max_pack_size_bytes).await
}

/// [`repack_repo`] for a spawned task: the future of a generic `AsyncFn`
/// can't be proved `Send`, that of a [`ReadKeptObjects`] is.
///
/// # Errors
///
/// As [`repack_repo`].
pub(super) async fn repack_repo_spawned(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    repo_uid: &Uid,
    max_pack_size_bytes: u64,
    mirror_locks: &Locks,
    kept_objects: ReadKeptObjects,
) -> Result<RepackOutcome> {
    let copy = match prepare(backend, cipher, repo_uid, mirror_locks).await? {
        Prepared::AlreadyPacked(stats) => return Ok(RepackOutcome::AlreadyPacked(stats)),
        Prepared::Ready(copy) => copy,
    };
    let kept = kept_objects(&Uncached(Arc::clone(backend)), cipher, repo_uid).await?;
    finish(copy, &kept, backend.as_ref(), cipher, repo_uid, max_pack_size_bytes).await
}

/// Deletes each `.idx` of the repo whose `.pack` is gone, as a bucket leaves it
/// that deleted only the `.pack` of an old pack, and returns how many. For a
/// repo that needs no [`repack_repo`], which does it too.
///
/// # Errors
///
/// The bucket couldn't be listed, or it kept some of them.
pub async fn delete_lone_indexes(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, repo_uid: &Uid) -> Result<usize> {
    let remote = Remote::new(
        Arc::clone(backend),
        format!("{}/{repo_uid}", storage::REPOS_PREFIX),
        Arc::clone(cipher),
    );
    let store = remote.store();
    let found = store.list_lone_indexes().await?;
    store.delete_lone_indexes(&found).await
}

enum Prepared {
    AlreadyPacked(PackStats),
    Ready(ThrowawayCopy),
}

/// The repo as [`prepare`] found it, its exclusive lock held.
struct ThrowawayCopy {
    remote: Remote,
    mirror: tempfile::TempDir,
    old_packs: Vec<String>,
    before: PackStats,
    _guard: OwnedRwLockWriteGuard<()>,
}

/// Lists the packs, fences the writers and downloads the repo, in that order:
/// see [`repack_repo`].
async fn prepare(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    repo_uid: &Uid,
    mirror_locks: &Locks,
) -> Result<Prepared> {
    let guard = mirror_locks.lock(repo_uid.as_str()).await;
    let remote = Remote::new(
        Arc::clone(backend),
        format!("{}/{repo_uid}", storage::REPOS_PREFIX),
        Arc::clone(cipher),
    );

    let store = remote.store();
    let lone_indexes = store.list_lone_indexes().await?;
    let old_packs = store.list_pack_names().await?;
    let before = pack_stats(backend.as_ref(), repo_uid).await?;
    let is_packed = old_packs.len() <= 1;
    if !is_packed {
        store.fence_writers().await.context("nothing was repacked or deleted")?;
    }
    if let Err(e) = store.delete_lone_indexes(&lone_indexes).await {
        warn!(repo = %repo_uid, error = %without_contents(&e), "pack indexes without their pack not deleted from the bucket");
    }
    if is_packed {
        return Ok(Prepared::AlreadyPacked(before));
    }

    let mirror = tempfile::tempdir().context("creating temp directory")?;
    let mirror_path = mirror.path();
    git::init_bare(mirror_path, crate::mirror::stored_object_format(&remote).await?).await?;
    let refused = crate::mirror::sync_bare_repo_from_s3(&remote, mirror_path).await?;
    keep_refused(mirror_path, &refused).await?;
    Ok(Prepared::Ready(ThrowawayCopy {
        remote,
        mirror,
        old_packs,
        before,
        _guard: guard,
    }))
}

/// Repacks `copy` with `kept` in it, and replaces the packs in the bucket.
async fn finish(
    copy: ThrowawayCopy,
    kept: &[KeptObject],
    backend: &dyn Backend,
    cipher: &Cipher,
    repo_uid: &Uid,
    max_pack_size_bytes: u64,
) -> Result<RepackOutcome> {
    let store = copy.remote.store();
    let mirror_path = copy.mirror.path();
    let before = copy.before;
    let kept = keep(mirror_path, kept).await?;
    info!(repo = %repo_uid, packs = before.count, kept, "running git repack");
    git::repack(mirror_path, max_pack_size_bytes).await?;

    let mut new_packs = BTreeSet::new();
    let stored = upload_packs(&store, mirror_path, &mut new_packs).await;
    // After a failure too: a purge is one of the reasons for it.
    if store.purged_meanwhile(&new_packs).await {
        bail!("the repo was purged while it was being repacked, nothing of it was kept");
    }
    stored?;

    let uploaded = store.list_pack_names().await?;
    if let Some(missing) = new_packs.iter().find(|name| !uploaded.contains(*name)) {
        bail!("new pack '{missing}' doesn't appear in the bucket after uploading -- nothing old was deleted, retry");
    }

    let mut deleted = 0;
    for base_name in &copy.old_packs {
        // Not a reason to stop: the mirrors have to hear of the packs that did go.
        if store.delete_pack(base_name).await.is_ok() {
            deleted += 1;
        }
    }
    // Another process may have synced its mirror since the first fence, with the
    // old packs still listed. Its next sync drops them only if the etag moved.
    if let Err(e) = store.fence_writers().await {
        warn!(repo = %repo_uid, error = %without_contents(&e), "a local mirror may keep the packs just deleted until the next push");
    }

    let after = record_pack_bytes(backend, cipher, repo_uid).await?;
    let old = copy.old_packs.len();
    if deleted < old {
        bail!(
            "repacked, but {} of {old} old packs are still in the bucket; the next repack tries again",
            old - deleted
        );
    }
    Ok(RepackOutcome::Repacked {
        before,
        after,
        deleted,
        kept,
    })
}

/// Adds to `uploaded` every pack that may have reached the bucket, also when it
/// fails.
async fn upload_packs(store: &RepoStore<'_>, mirror_path: &Path, uploaded: &mut BTreeSet<String>) -> Result<()> {
    let dest_dir = git::objects_pack_dir(mirror_path);
    for local_name in git::local_pack_names(mirror_path).await? {
        // Even one identical to an old pack: a second repack running at the
        // same time may be about to delete that one.
        let base_name = git::unique_pack_name(local_name.trim_start_matches("pack-"));
        uploaded.insert(base_name.clone());
        store
            .upload_pack(
                &base_name,
                &dest_dir.join(format!("{local_name}.pack")),
                &dest_dir.join(format!("{local_name}.idx")),
            )
            .await?;
    }
    Ok(())
}

/// Writes the measured total into the repo's `pack_bytes`. The config and its
/// etag are read before measuring, so a push whose hook bumps the counter
/// after the measurement changes the etag and the write conflicts instead of
/// replacing that push's bytes with the older total. A conflict re-reads and
/// re-measures; if every attempt conflicts the counter is left alone, which
/// only skews the quota until the next repack.
async fn record_pack_bytes(backend: &dyn Backend, cipher: &Cipher, repo_uid: &Uid) -> Result<PackStats> {
    const MAX_ATTEMPTS: u32 = 5;
    let mut stats = pack_stats(backend, repo_uid).await?;
    for attempt in 1..=MAX_ATTEMPTS {
        let found = storage::settings::find_repo_config(backend, repo_uid.as_str(), cipher).await?;
        stats = pack_stats(backend, repo_uid).await?;
        // The packs are already consolidated, and there is no counter to keep.
        let Some((mut config, etag)) = found else {
            warn!(repo = %repo_uid, "pack_bytes not recorded: the repo has no config.json");
            return Ok(stats);
        };
        if config.pack_bytes == stats.bytes {
            return Ok(stats);
        }
        config.pack_bytes = stats.bytes;
        match storage::settings::put_repo_config(backend, repo_uid.as_str(), &config, Some(&etag), cipher).await? {
            Cas::Ok => return Ok(stats),
            Cas::Conflict => storage::cas_retry_backoff(attempt).await,
        }
    }
    warn!(repo = %repo_uid, "pack_bytes left as it was: the repo config kept changing during the repack");
    Ok(stats)
}

/// Counted straight from the backend's own per-object sizes in one listing,
/// no per-pack round trip.
pub async fn pack_stats(backend: &dyn Backend, repo_uid: &Uid) -> Result<PackStats> {
    let sizes = pack_sizes(backend, repo_uid).await?;
    Ok(PackStats {
        count: sizes.len(),
        bytes: sizes.iter().sum(),
    })
}

pub(super) async fn pack_sizes(backend: &dyn Backend, repo_uid: &Uid) -> Result<Vec<u64>> {
    let prefix = format!("{}/{repo_uid}/objects/pack/", storage::REPOS_PREFIX);
    let objects = backend.list_prefix(&prefix).await?;
    Ok(objects
        .into_iter()
        .filter(|(key, _)| key.ends_with(".pack"))
        .map(|(_, size)| size)
        .collect())
}

/// Prefix of the refs [`keep`] writes. Only ever in the throwaway mirror,
/// which is deleted with its temporary directory: the manifest never names
/// them, so no reader sees them.
const KEEP_REF_PREFIX: &str = "refs/gitquarry-keep/";

/// Points a ref of the throwaway mirror at the object of each ref of the
/// manifest that git refused there, which `git repack -a -d` would drop. The
/// manifest keeps naming it, and without it every sync of the repo fails.
///
/// # Errors
///
/// One of the objects is missing, or can't be kept either.
async fn keep_refused(mirror_path: &Path, refused: &[git::RefusedRef]) -> Result<()> {
    let keep: Vec<_> = refused
        .iter()
        .enumerate()
        .map(|(i, object)| (format!("{KEEP_REF_PREFIX}refused/{i}"), object.sha.clone()))
        .collect();
    let left_out = git::apply_ref_changes(mirror_path, &keep, &[])
        .await
        .context("keeping the objects of the refs git refuses to write")?;
    if !left_out.is_empty() {
        bail!(
            "couldn't keep the objects of {} ref(s) git refuses to write -- nothing was deleted",
            left_out.len()
        );
    }
    Ok(())
}

/// Points a ref of the throwaway mirror at each kept object, so that
/// `git repack -a -d` keeps it and all it reaches, and returns how many.
///
/// A ref per object rather than `git repack --keep-unreachable`: that keeps
/// every unreachable object of the repo, every force-pushed-away commit
/// included, and packs them into the new pack for good, so the repack would
/// stop shrinking anything; a ref keeps exactly what a restore needs, for
/// as long as the record that names it exists.
///
/// An object already gone is logged and skipped rather than failing the
/// repack: nothing can restore that ref any more, and refusing would block
/// every repack of the repo until the record expires.
async fn keep(mirror_path: &Path, kept: &[KeptObject]) -> Result<usize> {
    let mut count = 0;
    for (i, object) in kept.iter().enumerate() {
        if validate::validate_sha(&object.sha).is_err() || !git::objects_complete(mirror_path, &object.sha).await? {
            warn!(sha = %object.sha, reason = %object.reason, "objects to keep are already missing, so that ref can't be restored");
            continue;
        }
        git::update_ref(mirror_path, &format!("{KEEP_REF_PREFIX}{i}"), &object.sha).await?;
        count += 1;
    }
    Ok(count)
}
