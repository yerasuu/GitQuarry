//! The log of forced overwrites (`docs/external-mirror-concept.md` §8.3): one
//! record per forced sync, under `repos/<uid>/mirrors/<id>/forced-overwrites`,
//! written before anything is overwritten and kept for the mirror's
//! [`ExternalMirror::applied_retention`], the same retention as the records
//! of applied deletions. While a record is restorable `gitquarry repack`
//! keeps the overwritten sha and all it reaches ([`restore_points`]).

use crate::access::{self, ExternalMirror, OnDiverge};
use crate::divergence::Side;
use anyhow::{Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, REPOS_PREFIX};
use gitquarry_wire::time::unix_secs;
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::fmt::Write;

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForcedStatus {
    /// The overwrite happened; the overwritten sha can be put back.
    #[default]
    Applied,
    /// A user put the overwritten sha back (`force::restore_overwritten`).
    /// Kept as history until the retention ends, no longer restorable, and
    /// its objects are no longer kept by `gitquarry repack`.
    Restored,
}

/// One forced sync of one ref.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForcedOverwrite {
    pub ref_name: String,
    /// The side that was overwritten.
    pub side: Side,
    /// What the side held before: the sha a restore puts back.
    pub overwritten_sha: String,
    /// What the force wrote there. A restore only replaces exactly this.
    pub written_sha: String,
    /// When the force was applied; the retention counts from here.
    #[serde(default)]
    pub created_at: String,
    /// The user who confirmed the force, or `mirror:<id>` for one a
    /// conflict level applied.
    #[serde(default)]
    pub forced_by: String,
    /// The mirror's conflict level that applied this force on its own in a
    /// sync (#298); `None` for a user's force.
    #[serde(default)]
    pub policy: Option<OnDiverge>,
    #[serde(default)]
    pub status: ForcedStatus,
    #[serde(default)]
    pub restored_by: Option<String>,
    #[serde(default)]
    pub restored_at: Option<String>,
    /// The [`ExternalMirror::remote_generation`] the force ran under.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remote_generation: String,
}

/// Only because `s3db`'s reads require it: a stored record without a `side`
/// fails to deserialize rather than reading as this one's.
impl Default for ForcedOverwrite {
    fn default() -> Self {
        ForcedOverwrite {
            ref_name: String::new(),
            side: Side::Remote,
            overwritten_sha: String::new(),
            written_sha: String::new(),
            created_at: String::new(),
            forced_by: String::new(),
            policy: None,
            status: ForcedStatus::Applied,
            restored_by: None,
            restored_at: None,
            remote_generation: String::new(),
        }
    }
}

pub(super) fn forced_collection(uid: &Uid, mirror_id: &str) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/mirrors/{mirror_id}/forced-overwrites")).without_history()
}

pub(super) fn now() -> String {
    gitquarry_core::storage::audit::format_unix_secs(unix_secs())
}

/// `<side>-<hex of the ref>-<unix secs>`: hex because a ref name carries `/`
/// and characters an object key segment can't, the time so that a ref forced
/// twice keeps both records.
fn record_name(side: Side, ref_name: &str, secs: u64) -> String {
    let mut name = String::with_capacity(side.as_str().len() + ref_name.len() * 2 + 24);
    name.push_str(side.as_str());
    name.push('-');
    for byte in ref_name.bytes() {
        let _ = write!(name, "{byte:02x}");
    }
    let _ = write!(name, "-{secs}");
    name
}

/// Every forced overwrite of one mirror, oldest first.
pub async fn list_forced(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<Vec<ForcedOverwrite>> {
    Ok(list_named(ctx.backend().as_ref(), &ctx.cipher, uid, mirror_id)
        .await?
        .into_iter()
        .map(|(_name, record)| record)
        .collect())
}

pub(crate) async fn list_named(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
) -> Result<Vec<(String, ForcedOverwrite)>> {
    let collection = forced_collection(uid, mirror_id);
    let names = collection.list_names(backend).await?;
    let mut records = Vec::with_capacity(names.len());
    // `list_names` also walks s3db's bookkeeping of deleted entries
    // (`.deleted/…`), which is no record.
    for name in names.into_iter().filter(|n| !n.contains('/')) {
        if let (Some(record), _etag) = collection.get::<ForcedOverwrite>(backend, cipher, &name).await? {
            records.push((name, record));
        }
    }
    records.sort_by(|(_, a), (_, b)| a.created_at.cmp(&b.created_at).then(a.ref_name.cmp(&b.ref_name)));
    Ok(records)
}

/// Whether `record` is of an overwrite on a remote `mirror` stood for before
/// its URL changed. The one it stands for now may hold another project, so
/// nothing is put back there from it.
pub fn on_former_remote(mirror: &ExternalMirror, record: &ForcedOverwrite) -> bool {
    record.side == Side::Remote && record.remote_generation != mirror.remote_generation
}

/// Whether `record` can be restored now: applied, not restored, within
/// `mirror`'s retention, and not [`on_former_remote`].
pub fn restorable(mirror: &ExternalMirror, record: &ForcedOverwrite) -> bool {
    kept(mirror, record) && !on_former_remote(mirror, record)
}

fn kept(mirror: &ExternalMirror, record: &ForcedOverwrite) -> bool {
    record.status == ForcedStatus::Applied && !expired(record, &retention_cutoff(mirror))
}

/// The forced overwrite of a mirror still within its retention: a sha that
/// can be put back, and so objects `gitquarry repack` must keep. Also one
/// [`on_former_remote`]: only this repo may still have what that remote lost.
#[derive(Debug, Clone)]
pub struct ForcedRestorePoint {
    pub mirror_id: String,
    pub record: ForcedOverwrite,
}

/// Every [`ForcedRestorePoint`] of every mirror of the repo.
///
/// # Errors
///
/// A mirror or one of its records can't be read. `gitquarry repack` then
/// fails rather than drop objects a record it couldn't read still needs.
pub async fn restore_points(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<Vec<ForcedRestorePoint>> {
    let mut points = Vec::new();
    for mirror in access::list_external_mirrors(backend, cipher, uid).await? {
        for (_name, record) in list_named(backend, cipher, uid, &mirror.id).await? {
            if kept(&mirror, &record) {
                points.push(ForcedRestorePoint {
                    mirror_id: mirror.id.clone(),
                    record,
                });
            }
        }
    }
    Ok(points)
}

/// Writes the record of an overwrite about to happen, before anything is
/// overwritten, so an overwrite that lands is never without the record that
/// can undo it. Returns the record's name, for [`discard`], and the record as
/// stored.
///
/// # Errors
///
/// A bucket error, or a record of the same name already there (the same ref
/// and side forced twice within one second); either way the caller must not
/// overwrite anything.
pub(super) async fn record_forced(
    ctx: &AppContext,
    uid: &Uid,
    mirror_id: &str,
    record: &ForcedOverwrite,
) -> Result<(String, ForcedOverwrite)> {
    let secs = unix_secs();
    let name = record_name(record.side, &record.ref_name, secs);
    let record = ForcedOverwrite {
        created_at: gitquarry_core::storage::audit::format_unix_secs(secs),
        status: ForcedStatus::Applied,
        restored_by: None,
        restored_at: None,
        ..record.clone()
    };
    match forced_collection(uid, mirror_id)
        .put(ctx.backend().as_ref(), &ctx.cipher, &name, &record, None)
        .await?
    {
        Cas::Ok => Ok((name, record)),
        Cas::Conflict => bail!("a forced-overwrite record named '{name}' already exists; try again"),
    }
}

/// Removes the record [`record_forced`] wrote for an overwrite that then
/// didn't happen, so no record claims an overwrite a restore would find
/// undone.
pub(super) async fn discard(ctx: &AppContext, uid: &Uid, mirror_id: &str, name: &str) -> Result<()> {
    crate::discard::discard_record(ctx.backend().as_ref(), &forced_collection(uid, mirror_id), name).await
}

/// Deletes every forced-overwrite record of `mirror`, restored or not, older
/// than its retention, and returns how many. Only the record goes: the
/// objects stay in the bucket's packs until an operator's
/// `gitquarry repack --apply`, which keeps them only while the record is here.
pub(crate) async fn purge_expired(ctx: &AppContext, uid: &Uid, mirror: &ExternalMirror) -> Result<usize> {
    let backend = ctx.backend();
    let collection = forced_collection(uid, &mirror.id);
    let cutoff = retention_cutoff(mirror);
    let mut purged = 0;
    for (name, record) in list_named(backend.as_ref(), &ctx.cipher, uid, &mirror.id).await? {
        if expired(&record, &cutoff) {
            collection.delete(backend.as_ref(), &ctx.cipher, &name).await?;
            purged += 1;
        }
    }
    Ok(purged)
}

/// How many forces of `mirror` were applied since `since` (seconds ago).
pub(super) async fn applied_since(ctx: &AppContext, uid: &Uid, mirror_id: &str, since: u64) -> Result<usize> {
    let cutoff = gitquarry_core::storage::audit::format_unix_secs(unix_secs().saturating_sub(since));
    Ok(list_named(ctx.backend().as_ref(), &ctx.cipher, uid, mirror_id)
        .await?
        .iter()
        .filter(|(_, r)| r.created_at.len() != cutoff.len() || r.created_at >= cutoff)
        .count())
}

fn retention_cutoff(mirror: &ExternalMirror) -> String {
    gitquarry_core::storage::audit::format_unix_secs(unix_secs().saturating_sub(mirror.applied_retention().as_secs()))
}

/// Whether `record` was created before `cutoff`. A record without a readable
/// `created_at` never expires: losing a restore point to a malformed date is
/// the worse mistake.
fn expired(record: &ForcedOverwrite, cutoff: &str) -> bool {
    // Same fixed-width `YYYY-MM-DDTHH:MM:SSZ` on both sides, so the string
    // order is the time order.
    record.created_at.len() == cutoff.len() && record.created_at.as_str() < cutoff
}
