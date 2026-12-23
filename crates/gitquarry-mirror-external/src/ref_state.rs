//! What a sync remembers of each ref on the mirror's stored record. The
//! record is one object holding every ref, so a run gathers its changes here
//! and writes them together: a write per ref would upload the record, growing,
//! once for each.

use crate::access::{ExternalMirror, RefStatusReason, RefSyncStatus, stored_status, update_mirror_if};
use anyhow::{Context, Result};
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::uid::Uid;
use s3db::payload::MAX_OBJECT_BYTES;
use serde::Serialize;
use std::collections::BTreeMap;
use tracing::warn;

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
    /// already says all of it.
    ///
    /// Changes that would grow the record past its size limit are left out and
    /// logged, statuses before synced shas: the sha is what tells a deleted ref
    /// from a new one.
    ///
    /// # Errors
    ///
    /// The mirror is gone, or the record can't be read or written; none of the
    /// changes is stored then.
    pub(crate) async fn write(self, ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut left_out = 0;
        update_mirror_if(
            ctx.backend().as_ref(),
            &ctx.cipher,
            uid,
            mirror_id,
            "ref state",
            |mirror| {
                let (changed, skipped) = self.apply(mirror)?;
                left_out = skipped;
                Ok(changed)
            },
        )
        .await?;
        if left_out > 0 {
            warn!(repo = %uid, mirror = mirror_id, refs = left_out, "the mirror's record is full, some refs' state isn't recorded");
        }
        Ok(())
    }

    /// Returns whether `mirror` changed and how many changes didn't fit.
    fn apply(&self, mirror: &mut ExternalMirror) -> Result<(bool, usize)> {
        let mut size = encoded_len(mirror)?;
        let limit = size.max(MAX_OBJECT_BYTES - RECORD_RESERVE);
        let (mut changed, mut left_out) = (false, 0);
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
                left_out += 1;
                continue;
            }
            new.store(mirror, ref_name);
            size = grown;
            changed = true;
        }
        Ok((changed, left_out))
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
