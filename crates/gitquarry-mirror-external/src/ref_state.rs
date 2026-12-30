//! What a sync remembers of each ref on the mirror's stored record. The
//! record is one object holding every ref, so a run gathers its changes here
//! and writes them together: a write per ref would upload the record, growing,
//! once for each.

use crate::access::{ExternalMirror, RefStatusReason, RefSyncStatus, stored_status, update_mirror_if};
use crate::pulled_refs::PulledRef;
use anyhow::{Context, Result};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::REPOS_PREFIX;
use gitquarry_core::storage::remote::Remote;
use gitquarry_core::storage::uid::Uid;
use gitquarry_wire::without_contents;
use s3db::payload::MAX_OBJECT_BYTES;
use serde::Serialize;
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use tracing::{info, warn};

/// Bytes of the record that ref entries never take, so the settings form and
/// `access::set_mirror_error` can still write one that is full of refs.
const RECORD_RESERVE: usize = 16 * 1024;

enum RefChange {
    /// Both sides hold this sha now.
    Synced(String),
    /// `last_synced` stays at the last sha both sides agreed on.
    Status(RefSyncStatus, Option<RefStatusReason>),
    /// Only `last_synced`, for a sha that was recorded wrongly.
    LastSynced(Option<String>),
    /// Gone from both sides. A `last_synced` left behind would make a later
    /// ref of the same name look deleted on one side.
    Forget,
}

/// What a full record had no room for.
#[derive(Default)]
struct LeftOut {
    changes: usize,
    /// The refs among them whose `last_synced` isn't what it should be.
    unsynced: Vec<String>,
}

/// One run's changes, at most one per ref: the last one recorded stands.
#[derive(Default)]
pub(crate) struct RefChanges(BTreeMap<String, RefChange>);

impl RefChanges {
    pub(crate) fn synced(&mut self, ref_name: &str, sha: &str) {
        self.0.insert(ref_name.to_string(), RefChange::Synced(sha.to_string()));
    }

    /// `reason` replaces the one the ref had, `None` clearing it.
    pub(crate) fn status(&mut self, ref_name: &str, status: RefSyncStatus, reason: Option<RefStatusReason>) {
        self.0.insert(ref_name.to_string(), RefChange::Status(status, reason));
    }

    pub(crate) fn last_synced(&mut self, ref_name: &str, sha: Option<&str>) {
        self.0
            .insert(ref_name.to_string(), RefChange::LastSynced(sha.map(str::to_string)));
    }

    pub(crate) fn forget(&mut self, ref_name: &str) {
        self.0.insert(ref_name.to_string(), RefChange::Forget);
    }

    /// Writes the changes in one compare-and-swap, or nothing when the record
    /// already says all of it, or points at another remote than `mirror`, the
    /// one the changes were seen on: an edit made meanwhile reset the state.
    ///
    /// Changes that would grow the record past its size limit are left out and
    /// logged, statuses before synced shas: the sha is what tells a deleted ref
    /// from a new one. Returns the refs whose synced sha was left out, by name:
    /// until there is room, one of those deleted on one side comes back from
    /// the other.
    ///
    /// # Errors
    ///
    /// The mirror is gone, or the record can't be read or written; none of the
    /// changes is stored then.
    pub(crate) async fn write(&self, ctx: &AppContext, uid: &Uid, mirror: &ExternalMirror) -> Result<Vec<String>> {
        if self.0.is_empty() {
            return Ok(Vec::new());
        }
        let mut left_out = LeftOut::default();
        update_mirror_if(
            ctx.backend().as_ref(),
            &ctx.cipher,
            uid,
            &mirror.id,
            "ref state",
            |stored| {
                if stored.remote_url != mirror.remote_url {
                    return Ok(false);
                }
                let (changed, skipped) = self.apply(stored)?;
                left_out = skipped;
                Ok(changed)
            },
        )
        .await?;
        if left_out.changes > 0 {
            warn!(repo = %uid, mirror = %mirror.id, refs = left_out.changes, "the mirror's record is full, some refs' state isn't recorded");
        }
        Ok(left_out.unsynced)
    }

    /// Returns whether `mirror` changed and what didn't fit.
    fn apply(&self, mirror: &mut ExternalMirror) -> Result<(bool, LeftOut)> {
        let mut size = encoded_len(mirror)?;
        let limit = size.max(MAX_OBJECT_BYTES - RECORD_RESERVE);
        let (mut changed, mut left_out) = (false, LeftOut::default());
        let (statuses, first): (Vec<_>, Vec<_>) = self
            .0
            .iter()
            .partition(|(_, change)| matches!(change, RefChange::Status(..)));
        for (ref_name, change) in first.into_iter().chain(statuses) {
            let old = RefEntry::of(mirror, ref_name);
            let new = old.changed(change, mirror);
            if new == old {
                continue;
            }
            let grown = size - old.encoded_len(ref_name)? + new.encoded_len(ref_name)?;
            if grown > limit {
                left_out.changes += 1;
                if new.last_synced != old.last_synced {
                    left_out.unsynced.push(ref_name.clone());
                }
                continue;
            }
            new.store(mirror, ref_name);
            size = grown;
            changed = true;
        }
        Ok((changed, left_out))
    }
}

/// The changes of a run that may be dropped at any await, as the one before
/// serving a clone is after a few seconds. The refs it had synced by then are
/// still recorded, in the background: one that is missing from the record and
/// then deleted on one side would come back from the other.
pub(crate) struct CutSafe<'a> {
    changes: RefChanges,
    /// Refs on their way to the manifest, with the sha the remote has.
    pulling: BTreeMap<String, String>,
    ctx: &'a AppContext,
    uid: &'a Uid,
    mirror: &'a ExternalMirror,
}

impl<'a> CutSafe<'a> {
    /// `mirror` as the run compares by it.
    pub(crate) fn new(ctx: &'a AppContext, resolved: &'a ResolvedRepo, mirror: &'a ExternalMirror) -> Self {
        Self {
            changes: RefChanges::default(),
            pulling: BTreeMap::new(),
            ctx,
            uid: &resolved.uid,
            mirror,
        }
    }

    /// To be called before `pulls` are written to the manifest: from then until
    /// their outcomes are recorded, only the manifest tells which ones landed.
    pub(crate) fn pulling(&mut self, pulls: &[PulledRef]) {
        self.pulling = pulls
            .iter()
            .map(|pull| (pull.ref_name.clone(), pull.sha.clone()))
            .collect();
    }

    /// The run wrote its changes itself, or gave up on it.
    pub(crate) fn settled(mut self) {
        self.changes.0.clear();
        self.pulling.clear();
    }
}

impl Deref for CutSafe<'_> {
    type Target = RefChanges;

    fn deref(&self) -> &RefChanges {
        &self.changes
    }
}

impl DerefMut for CutSafe<'_> {
    fn deref_mut(&mut self) -> &mut RefChanges {
        &mut self.changes
    }
}

impl Drop for CutSafe<'_> {
    fn drop(&mut self) {
        let mut synced = std::mem::take(&mut self.changes);
        let pulling = std::mem::take(&mut self.pulling);
        synced.0.retain(|_, change| matches!(change, RefChange::Synced(_)));
        // Nothing can be spawned where the runtime is already gone.
        if (synced.0.is_empty() && pulling.is_empty()) || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let compared_by: BTreeMap<_, _> = synced
            .0
            .keys()
            .chain(pulling.keys())
            .filter_map(|name| Some((name.clone(), self.mirror.last_synced.get(name)?.clone())))
            .collect();
        // The long-lived backend, since this outlives the request.
        let (backend, cipher) = (Arc::clone(&self.ctx.backend), Arc::clone(&self.ctx.cipher));
        let (uid, id) = (self.uid.clone(), self.mirror.id.clone());
        let remote_url = self.mirror.remote_url.clone();
        self.ctx.shutdown.spawn(async move {
            if !pulling.is_empty() {
                let prefix = format!("{REPOS_PREFIX}/{uid}");
                let remote = Remote::new(Arc::clone(&backend), prefix, Arc::clone(&cipher));
                match remote.get_manifest_uncached().await {
                    Ok(manifest) => {
                        for (name, sha) in pulling.iter().filter(|(name, sha)| manifest.refs.get(*name) == Some(sha)) {
                            synced.synced(name, sha);
                        }
                    }
                    Err(e) => {
                        warn!(repo = %uid, mirror = %id, error = %without_contents(&e), "couldn't tell which refs a sync had pulled before it was cut");
                    }
                }
            }
            if synced.0.is_empty() {
                return;
            }
            let written = update_mirror_if(backend.as_ref(), &cipher, &uid, &id, "ref state", |mirror| {
                if mirror.remote_url != remote_url {
                    return Ok(false);
                }
                // The repo's sweep lock and lease went with the run, so a later
                // one may have recorded a newer sha already.
                synced
                    .0
                    .retain(|name, _| mirror.last_synced.get(name) == compared_by.get(name));
                Ok(synced.apply(mirror)?.0)
            });
            match written.await {
                Ok(()) => info!(repo = %uid, mirror = %id, "recorded the refs a sync had moved before it was cut"),
                Err(e) => {
                    warn!(repo = %uid, mirror = %id, error = %without_contents(&e), "couldn't record the refs a sync had moved before it was cut");
                }
            }
        });
    }
}

/// What the record's three maps hold for one ref.
#[derive(Clone, Default, PartialEq)]
struct RefEntry {
    last_synced: Option<String>,
    status: Option<RefSyncStatus>,
    reason: Option<RefStatusReason>,
}

impl RefEntry {
    fn of(mirror: &ExternalMirror, ref_name: &str) -> Self {
        Self {
            last_synced: mirror.last_synced.get(ref_name).cloned(),
            status: mirror.ref_status.get(ref_name).cloned(),
            reason: mirror.ref_status_reasons.get(ref_name).copied(),
        }
    }

    fn changed(&self, change: &RefChange, mirror: &ExternalMirror) -> Self {
        match change {
            RefChange::Synced(sha) => Self {
                last_synced: Some(sha.clone()),
                status: Some(RefSyncStatus::InSync),
                reason: None,
            },
            RefChange::Status(status, reason) => Self {
                last_synced: self.last_synced.clone(),
                status: Some(stored_status(mirror, status)),
                reason: *reason,
            },
            RefChange::LastSynced(sha) => Self {
                last_synced: sha.clone(),
                ..self.clone()
            },
            RefChange::Forget => Self::default(),
        }
    }

    fn store(self, mirror: &mut ExternalMirror, ref_name: &str) {
        replace(&mut mirror.last_synced, ref_name, self.last_synced);
        replace(&mut mirror.ref_status, ref_name, self.status);
        replace(&mut mirror.ref_status_reasons, ref_name, self.reason);
    }

    /// Bytes of its map entries in the stored record.
    fn encoded_len(&self, ref_name: &str) -> Result<usize> {
        Ok(entry_len(ref_name, self.last_synced.as_ref())?
            + entry_len(ref_name, self.status.as_ref())?
            + entry_len(ref_name, self.reason.as_ref())?)
    }
}

fn replace<T>(map: &mut BTreeMap<String, T>, ref_name: &str, value: Option<T>) {
    match value {
        Some(value) => map.insert(ref_name.to_string(), value),
        None => map.remove(ref_name),
    };
}

fn entry_len<T: Serialize>(ref_name: &str, value: Option<&T>) -> Result<usize> {
    value.map_or(Ok(0), |value| Ok(encoded_len(ref_name)? + encoded_len(value)?))
}

/// Bytes `value` takes in a stored object, encoded as `s3db` does and before
/// sealing, which is what [`MAX_OBJECT_BYTES`] limits.
pub(crate) fn encoded_len<T: Serialize + ?Sized>(value: &T) -> Result<usize> {
    Ok(rmp_serde::to_vec_named(value)
        .context("measuring a stored object")?
        .len())
}
