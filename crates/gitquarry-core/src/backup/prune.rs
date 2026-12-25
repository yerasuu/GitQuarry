//! Retention: the only part of this system that deletes anything.
//!
//! Off unless configured, and for one reason: the replica's whole value in
//! the "oops" case — a `repack` that dropped the wrong pack, a repo purged
//! by mistake, a malicious deletion — is that it still has what the source
//! no longer does. Propagating deletions eagerly would trade that away for
//! disk space.
//!
//! ## Why an orphan ledger
//!
//! "Delete destination keys the source no longer has, but only after N
//! days" needs to know *when* a key stopped existing at the source, and no
//! backend here exposes an object's age ([`crate::storage::Backend`]'s
//! listing is `(key, size)`). So the first pass that notices a key is
//! orphaned writes that down — one small entity per orphan under
//! [`ORPHAN_ROOT`] at the destination — and a later pass deletes the ones
//! whose note is old enough. An orphan that comes back (a pack re-uploaded,
//! a repo restored) has its note dropped instead, so the grace period always
//! measures continuous absence rather than "we saw this once".
//!
//! ## What is never deleted
//!
//! An object the source lost, rather than deleted, looks just as absent, and the
//! copy here is then the last good one. So nothing goes that something at the
//! source still needs ([`super::still_needed`]), be it at the replica or in the
//! only snapshot that holds it; [`PruneOutcome::kept`] says what stayed and why.
//!
//! Orphans are rare by nature (a repack, a purge), so the ledger stays small
//! and cleans itself up.

use crate::backup::inventory::{self, Class, Selection};
use crate::backup::pager::{KeyPages, PAGE_SIZE};
use crate::backup::replica::DEFAULT_CONCURRENCY;
use crate::backup::replica_remains::only_at_backup;
use crate::backup::report::MAX_SAMPLES;
use crate::backup::restore_blobs::stored;
use crate::backup::snapshot::{self, SNAPSHOT_ROOT, SnapshotManifest};
use crate::backup::still_needed::{is_costly, still_needed};
use crate::crypto::Cipher;
use crate::maintenance::repack::ReadKeptObjects;
use crate::storage::Backend;
use anyhow::{Context, Result};
use futures::stream::{StreamExt, TryStreamExt};
use s3db::Entity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Where the orphan ledger lives, at the *destination*. Classified
/// [`Class::Never`] by [`inventory::classify`] so that promoting a replica to
/// a live bucket and backing that up onward can't carry the ledger along as
/// real data.
pub const ORPHAN_ROOT: &str = ".conf/backup-orphans";

/// One destination key the source no longer has, and when that was first
/// noticed.
#[derive(Debug, Default, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/backup-orphans", without_history)]
pub struct Orphan {
    /// Hex sha256 of [`Self::key`]. The key itself can't be a key segment —
    /// it contains `/`, which would scatter one entity across a directory
    /// tree — and hashing gives a fixed-length segment with no escaping
    /// rules to get wrong.
    #[serde(default)]
    #[entity(key)]
    pub key_hash: String,
    /// The destination key this note is about, stored because a hash can't
    /// be reversed and the delete pass needs the real key.
    #[serde(default)]
    pub key: String,
    /// Unix seconds when a pass first found this key orphaned.
    #[serde(default)]
    pub first_seen: u64,
}

fn key_hash(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Default)]
pub struct PruneOutcome {
    /// Keys, or snapshots, deleted at the destination.
    pub deleted: u64,
    /// Keys newly noted as orphaned (nothing deleted for these yet).
    pub noted: u64,
    /// Notes dropped because the key came back at the source.
    pub cleared: u64,
    /// Sample of `key: reason` lines, one per key or snapshot that would have
    /// been noted or deleted if the source didn't still need it. Capped at
    /// [`MAX_SAMPLES`].
    pub kept: Vec<String>,
    /// How many there were in total, past [`Self::kept`]'s cap.
    pub kept_total: u64,
}

impl PruneOutcome {
    fn keep(&mut self, key: &str, why: &str) {
        self.kept_total += 1;
        if self.kept.len() < MAX_SAMPLES {
            self.kept.push(format!("{key}: {why}"));
        }
    }
}

/// Notes destination keys the source no longer has, and deletes the ones
/// noted longer than `grace_secs` ago.
///
/// Never touches a key the source still has, and never deletes on the first
/// pass that sees an orphan — that's what the ledger is for. `grace_secs`
/// of 0 still requires two passes: the note has to exist before it can be
/// old enough.
///
/// `selection` is what the run that just ended copied; a key it doesn't let go
/// of ([`Selection::may_prune`]) is no orphan. Call this only after a run with
/// no failures: otherwise the destination may still need a key the source has
/// already replaced.
///
/// A key the source still needs is no orphan either, and loses its note: the
/// grace period starts once nothing needs it. Packs are the exception, since
/// telling takes a download of their repo ([`is_costly`]): they are looked at
/// only when they are due, and keep their note.
///
/// `kept_objects` reads what else of a repo's packs is needed besides the history
/// of its refs, as for [`crate::maintenance::repack::repack_repo`]; while it fails,
/// the repo's packs stay.
pub async fn prune_replica(
    src: &Arc<dyn Backend>,
    dest: &Arc<dyn Backend>,
    dest_cipher: &Arc<Cipher>,
    selection: Selection,
    grace_secs: u64,
    now: u64,
    kept_objects: ReadKeptObjects,
) -> Result<PruneOutcome> {
    let mut outcome = PruneOutcome::default();

    // Same merge join as the copy pass, read the other way round: walk the
    // destination and ask what the source no longer has.
    let mut src_keys = KeyPages::new(Arc::clone(src), "");
    let mut dest_keys = KeyPages::new(Arc::clone(dest), "");
    let mut src_next = src_keys.next().await?;
    let mut orphans: Vec<String> = Vec::new();

    while let Some((dest_key, _size)) = dest_keys.next().await? {
        // The ledger, previous snapshots, and the backup system's own
        // records are not copies of anything at the source, so they'd look
        // orphaned to every pass. They have their own retention.
        if matches!(inventory::classify(&dest_key), Class::Never) || dest_key.starts_with(ORPHAN_ROOT) {
            continue;
        }
        if !selection.may_prune(&dest_key) {
            continue;
        }
        while let Some((src_key, _)) = &src_next {
            if src_key < &dest_key {
                src_next = src_keys.next().await?;
            } else {
                break;
            }
        }
        match &src_next {
            Some((src_key, _)) if src_key == &dest_key => continue,
            _ => orphans.push(dest_key),
        }
    }

    // The replica shares the source's data key, so its cipher opens both.
    let (packs, others): (Vec<_>, Vec<_>) = orphans.into_iter().partition(|key| is_costly(key));
    let needed = still_needed(src, dest_cipher, &others, kept_objects).await;

    let mut to_delete: Vec<String> = Vec::new();
    let mut due_packs: Vec<String> = Vec::new();
    for key in others.iter().chain(&packs) {
        let name = key_hash(key);
        let (existing, _etag) = Orphan::COLLECTION
            .get::<Orphan>(dest.as_ref(), dest_cipher, &name)
            .await?;
        if let Some(why) = needed.get(key) {
            if existing.is_some() {
                forget(dest, dest_cipher, &name).await?;
            }
            outcome.keep(key, why);
            continue;
        }
        match existing {
            Some(note) if is_costly(key) && now.saturating_sub(note.first_seen) >= grace_secs => {
                due_packs.push(key.clone());
            }
            Some(note) if now.saturating_sub(note.first_seen) >= grace_secs => {
                to_delete.push(key.clone());
                if to_delete.len() >= PAGE_SIZE {
                    outcome.deleted += flush_deletes(dest, dest_cipher, &mut to_delete).await?;
                }
            }
            // Noted, but not old enough yet: left exactly as it is.
            Some(_) => {}
            None => {
                let note = Orphan {
                    key_hash: name.clone(),
                    key: key.clone(),
                    first_seen: now,
                };
                // `Conflict`: another prune noted it just now.
                let _ = Orphan::COLLECTION
                    .put(dest.as_ref(), dest_cipher, &name, &note, None)
                    .await?;
                outcome.noted += 1;
            }
        }
    }
    let needed = still_needed(src, dest_cipher, &due_packs, kept_objects).await;
    for key in due_packs {
        match needed.get(&key) {
            Some(why) => outcome.keep(&key, why),
            None => to_delete.push(key),
        }
    }
    outcome.deleted += flush_deletes(dest, dest_cipher, &mut to_delete).await?;

    // Notes whose key is back at the source: dropped, so the grace period
    // measures continuous absence rather than "was missing once".
    //
    // `list_names` rather than a raw prefix walk: it filters out the
    // collection's own `.deleted/`/`.history/` bookkeeping, which a raw walk
    // would hand back as entity names that can't even be built into keys.
    // Materializing the names is fine here in a way it isn't for the bucket
    // walks above — the ledger only ever holds one entry per *currently*
    // orphaned key.
    for name in Orphan::COLLECTION.list_names(dest.as_ref()).await? {
        let (note, _etag) = Orphan::COLLECTION
            .get::<Orphan>(dest.as_ref(), dest_cipher, &name)
            .await?;
        let Some(note) = note else { continue };
        if stored(src.as_ref(), &note.key).await? {
            forget(dest, dest_cipher, &name).await?;
            outcome.cleared += 1;
        }
    }
    Ok(outcome)
}

/// Deletes a batch of destination keys plus their ledger notes, and clears
/// `batch`. `delete_many` chunks to each driver's own limit internally.
async fn flush_deletes(dest: &Arc<dyn Backend>, dest_cipher: &Cipher, batch: &mut Vec<String>) -> Result<u64> {
    if batch.is_empty() {
        return Ok(0);
    }
    let count = batch.len() as u64;
    let deleted = dest.delete_many(batch).await.and_then(crate::storage::all_deleted);
    deleted.context("deleting orphaned objects")?;
    for key in batch.iter() {
        // The note has done its job; a leftover note for a key that's gone
        // would just make the next pass re-derive the same answer.
        forget(dest, dest_cipher, &key_hash(key)).await?;
    }
    batch.clear();
    Ok(count)
}

/// Removes a ledger note completely — the tombstone `Collection::delete`
/// leaves behind included. The ledger is bookkeeping about the destination,
/// not data anyone recovers, and a tombstone per orphan ever seen would
/// accumulate forever with nothing to read it.
async fn forget(dest: &Arc<dyn Backend>, dest_cipher: &Cipher, name: &str) -> Result<()> {
    Orphan::COLLECTION.delete(dest.as_ref(), dest_cipher, name).await?;
    Orphan::COLLECTION
        .forget_tombstone(dest.as_ref(), dest_cipher, name)
        .await?;
    Ok(())
}

/// Deletes every snapshot past the newest `keep`. `keep` of 0 is treated as
/// "keep one": a retention setting should never be able to leave an instance
/// with no snapshot at all in one pass. The newest complete snapshot stays
/// too, however many incomplete ones came after it.
///
/// Only ever deletes under `.conf/backups/<id>/` and that id's manifest.
/// Snapshots share no objects (each copy is sealed under its own snapshot
/// key, blobs included), so deleting one never takes an object a newer
/// snapshot or the live bucket still needs; the price is that space is
/// never shared either. One that holds the last copy of an object `src` lost and
/// still needs is kept until that object is back, or nothing needs it;
/// `kept_objects` is the same as [`prune_replica`]'s.
pub async fn prune_snapshots(
    src: &Arc<dyn Backend>,
    src_cipher: &Arc<Cipher>,
    dest: &Arc<dyn Backend>,
    dest_cipher: &Cipher,
    keep: u32,
    kept_objects: ReadKeptObjects,
) -> Result<PruneOutcome> {
    let mut outcome = PruneOutcome::default();
    let keep = keep.max(1) as usize;
    let manifests = snapshot::list(dest, dest_cipher).await?;
    if manifests.len() <= keep {
        return Ok(outcome);
    }
    let newest_complete = manifests.iter().position(|manifest| manifest.complete);
    let stays = |position: usize| position < keep || Some(position) == newest_complete;
    let mut staying: Vec<&str> = manifests
        .iter()
        .enumerate()
        .filter(|(position, _)| stays(*position))
        .map(|(_, manifest)| manifest.id.as_str())
        .collect();
    // Newest first, so of the snapshots that hold a lost object only one is kept.
    for (position, manifest) in manifests.iter().enumerate() {
        if stays(position) {
            continue;
        }
        if holds_blobs(manifest) {
            let only_here = only_copies(src, dest, &manifest.id, &staying).await?;
            let needed = still_needed(src, src_cipher, &only_here, kept_objects).await;
            if let Some((key, why)) = needed.first_key_value() {
                let why = format!("the last copy of {} object(s), the first {key}: {why}", needed.len());
                outcome.keep(&format!("{SNAPSHOT_ROOT}/{}", manifest.id), &why);
                staying.push(&manifest.id);
                continue;
            }
        }
        snapshot::delete(dest, dest_cipher, &manifest.id)
            .await
            .with_context(|| format!("deleting snapshot {}", manifest.id))?;
        outcome.deleted += 1;
    }
    Ok(outcome)
}

/// The classes only a snapshot taken with [`snapshot::Blobs::Capture`] has.
const BLOB_CLASSES: [Class; 3] = [Class::Git, Class::Lfs, Class::Releases];

fn holds_blobs(manifest: &SnapshotManifest) -> bool {
    BLOB_CLASSES
        .iter()
        .any(|class| manifest.classes.iter().any(|label| label == class.label()))
}

/// The objects of the [`BLOB_CLASSES`] in snapshot `id` that neither `src`, the
/// replica at `dest` nor the snapshots `staying` hold.
async fn only_copies(
    src: &Arc<dyn Backend>,
    dest: &Arc<dyn Backend>,
    id: &str,
    staying: &[&str],
) -> Result<Vec<String>> {
    let base = format!("{SNAPSHOT_ROOT}/{id}/");
    let lost = only_at_backup(src, dest, &base, "artifacts/blobs/").chain(only_at_backup(src, dest, &base, "repos/"));
    lost.try_filter(|key| std::future::ready(BLOB_CLASSES.contains(&inventory::classify(key))))
        .map_ok(|key| async move {
            if stored(dest.as_ref(), &key).await? {
                return Ok(None);
            }
            for other in staying {
                if stored(dest.as_ref(), &format!("{SNAPSHOT_ROOT}/{other}/{key}")).await? {
                    return Ok(None);
                }
            }
            Ok(Some(key))
        })
        .try_buffered(DEFAULT_CONCURRENCY)
        .try_filter_map(|key| std::future::ready(Ok(key)))
        .try_collect()
        .await
}

/// Deletes whole `.conf/audit/<YYYY-MM>/` months past the newest
/// `keep_months` at the destination.
///
/// The audit trail is the one class that grows without bound, which is why
/// it gets a retention knob the other classes don't. Month granularity keeps
/// this a prefix delete rather than a per-entry scan, and it never touches
/// the source's own audit trail — only the destination's copy of it.
pub async fn prune_audit_months(dest: &Arc<dyn Backend>, keep_months: u32) -> Result<u64> {
    let keep = keep_months.max(1) as usize;
    let root = format!("{}/", crate::storage::audit::AUDIT_ROOT_PUBLIC);
    let mut months: Vec<String> = Vec::new();
    let mut pages = KeyPages::new(Arc::clone(dest), &root);
    while let Some((key, _size)) = pages.next().await? {
        let Some(month) = key.strip_prefix(&root).and_then(|rest| rest.split('/').next()) else {
            continue;
        };
        // Month directories are `YYYY-MM`; a flat legacy entry directly under
        // the root (written before month bucketing existed) has no month
        // segment and is left alone rather than guessed at.
        if month.len() == 7 && !months.iter().any(|m| m == month) {
            months.push(month.to_string());
        }
    }
    if months.len() <= keep {
        return Ok(0);
    }
    months.sort_unstable_by(|a, b| b.cmp(a));

    let mut deleted = 0;
    for month in &months[keep..] {
        let prefix = format!("{root}{month}/");
        let mut batch: Vec<String> = Vec::new();
        let mut pages = KeyPages::new(Arc::clone(dest), &prefix);
        loop {
            match pages.next().await? {
                Some((key, _size)) => {
                    batch.push(key);
                    if batch.len() < PAGE_SIZE {
                        continue;
                    }
                }
                None if batch.is_empty() => break,
                None => {}
            }
            dest.delete_many(&std::mem::take(&mut batch))
                .await
                .and_then(crate::storage::all_deleted)
                .with_context(|| format!("deleting audit month {month}"))?;
        }
        deleted += 1;
    }
    Ok(deleted)
}
