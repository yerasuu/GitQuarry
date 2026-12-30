//! Recoverable deletion of a release or one asset (external-mirror concept
//! §8.2, decision D1 of #510): a sealed record under `release-trash/` keeps
//! the metadata while the asset objects stay where they are. Moving them is
//! not an option, since each is sealed with its own S3 key as AAD and a move
//! would mean decrypting and re-sealing every byte.
//!
//! The objects a record in any status but [`TrashStatus::Restored`] lists
//! belong to the trash: [`Remote::delete_release`] and
//! [`Remote::purge_trashed`] never delete one that another such record of the
//! tag or the tag's live release still lists.
//!
//! A restore and a purge of the same record exclude each other through the
//! record itself: each first moves it by CAS on its etag to
//! [`TrashStatus::Restoring`] or [`TrashStatus::Purging`], and neither
//! proceeds from the other's state. Without that a restore landing between
//! the purge's read of the live release and its deletes left a live release
//! listing deleted objects. The purge claims last, at the etag it read before
//! deciding what to delete, so one that ends up deleting nothing leaves a
//! record that can still be restored.
//!
//! [`Remote::purge_expired_trash`] is the same purge decided by age instead of
//! by a person, so it adds refusals of its own and keeps whatever is in doubt.

use super::{AccessLost, AssetMeta, RELEASE_META_SUFFIX, RELEASES_PREFIX, ReleaseMeta, Remote};
use crate::crypto::Cipher;
use crate::storage::audit::format_unix_secs;
use crate::storage::uncached::Uncached;
use crate::storage::{Backend, Cas, cas_retry_backoff, get_json, list_all_keys, put_json};
use anyhow::{Context, Result};
use gitquarry_wire::time::unix_secs;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use tracing::warn;

const TRASH_PREFIX: &str = "release-trash";
const RECORD_SUFFIX: &str = ".json";

/// How many read-modify-CAS rounds a trash, an asset restore or a delete makes before
/// giving up, the same budget `domain::release::WRITE_ATTEMPTS` gives a
/// release write that shares the record with the source-archive task.
pub(super) const WRITE_ATTEMPTS: u32 = 5;

/// How many later seconds a new record id tries when the one for the current
/// second is taken: trashing two assets of one tag within a second is
/// ordinary, and the id has no other component to tell them apart.
const ID_ATTEMPTS: u64 = 64;

/// `<hex tag>-<unix secs>`, the name of a record under `release-trash/`.
/// The tag is hex-encoded so a tag holding `/` stays one key segment and
/// `<hex>-` is a prefix that matches one tag and no other (hex has no `-`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashId(String);

impl TrashId {
    fn new(tag: &str, secs: u64) -> Self {
        TrashId(format!("{}-{secs}", hex_tag(tag)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The second the record was written under. `None` when it doesn't fit,
    /// which only a record nobody here wrote can cause.
    fn secs(&self) -> Option<u64> {
        self.0.rsplit_once('-').and_then(|(_, secs)| secs.parse().ok())
    }
}

impl fmt::Display for TrashId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Refuses anything but the `<hex>-<digits>` shape, so an id taken from a
/// request can only ever name a key under `release-trash/`.
impl FromStr for TrashId {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let valid = s.split_once('-').is_some_and(|(hex, secs)| {
            !hex.is_empty()
                && hex.len().is_multiple_of(2)
                && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                && !secs.is_empty()
                && secs.bytes().all(|b| b.is_ascii_digit())
        });
        anyhow::ensure!(valid, "not a release trash record id: {s:?}");
        Ok(TrashId(s.to_string()))
    }
}

fn hex_tag(tag: &str) -> String {
    use std::fmt::Write;
    tag.bytes().fold(String::with_capacity(tag.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Whether a record's objects still belong to the trash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum TrashStatus {
    #[default]
    Trashed,
    /// Its metadata is live again; the objects belong to the release.
    Restored,
    /// Claimed by a restore that may not have finished: the live release may
    /// or may not list the objects yet. Never purged; a new restore takes it
    /// over and settles it either way.
    Restoring,
    /// Claimed by a purge, which may have deleted some objects already.
    /// Never restored; a new purge finishes it.
    Purging,
    /// Written by a newer version. Read without failing, and treated as
    /// still owning its objects: neither restored nor purged by this one.
    #[serde(other)]
    Unknown,
}

/// What a record took out of the live metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum TrashKind {
    /// The whole release: `meta` is its metadata as it was.
    #[default]
    Release,
    /// One asset: `meta` is the release as it was with only that asset.
    Asset,
    /// Written by a newer version; never restored by this one.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TrashedRelease {
    #[serde(default)]
    pub meta: ReleaseMeta,
    #[serde(default)]
    pub kind: TrashKind,
    /// Unix seconds. The id carries a second too, which may be later than
    /// this one when ids of the same second collided.
    #[serde(default)]
    pub deleted_at: u64,
    #[serde(default)]
    pub deleted_by: String,
    #[serde(default)]
    pub reason: String,
    /// What deleted it, `mirror:<id>` for an external mirror's sync.
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub status: TrashStatus,
}

impl TrashedRelease {
    /// Whether the record under `id` was certainly deleted before the unix
    /// second `cutoff` and still holds what it deleted. The bytes can't be
    /// brought back, so anything its stamps leave in doubt answers `false`:
    ///
    /// - no `deleted_at`, or one the id contradicts;
    /// - a deletion older than the release or an asset it holds, which is what
    ///   a host whose clock ran behind (a board without a battery-backed one,
    ///   before it reaches a time server) leaves, and which would look long
    ///   expired once the clock is right;
    /// - any status but `Trashed` or `Purging`: a restored record's objects
    ///   are live, a `Restoring` one's may be.
    fn expired(&self, id: &TrashId, cutoff: u64) -> bool {
        let deleted_at = self.deleted_at;
        let deleted_stamp = format_unix_secs(deleted_at);
        // Same fixed-width `YYYY-MM-DDTHH:MM:SSZ` on both sides, so the
        // string order is the time order; a stamp of another shape is doubt,
        // an empty one says nothing.
        let not_after =
            |stamp: &str| stamp.is_empty() || (stamp.len() == deleted_stamp.len() && stamp <= deleted_stamp.as_str());
        matches!(self.status, TrashStatus::Trashed | TrashStatus::Purging)
            && self.kind != TrashKind::Unknown
            && deleted_at != 0
            && deleted_at < cutoff
            && id
                .secs()
                .and_then(|secs| secs.checked_sub(deleted_at))
                .is_some_and(|bumped| bumped < ID_ATTEMPTS)
            && self.meta.updated_at.is_none_or(|edited| edited <= deleted_at)
            && not_after(&self.meta.created_at)
            && self.meta.assets.iter().all(|a| not_after(&a.uploaded_at))
    }
}

/// Who and why, stored on the record as given.
#[derive(Debug, Clone, Copy)]
pub struct TrashCause<'a> {
    pub deleted_by: &'a str,
    pub reason: &'a str,
    pub origin: &'a str,
}

#[derive(Debug)]
pub struct TrashEntry {
    pub id: TrashId,
    pub record: TrashedRelease,
}

/// A trash call refused on purpose, as opposed to a storage failure:
/// `anyhow::Error::downcast_ref` tells them apart.
#[derive(Debug)]
pub enum TrashRefusal {
    NoRelease {
        tag: String,
    },
    NoAsset {
        tag: String,
        filename: String,
    },
    NoRecord(TrashId),
    /// Restored already, claimed by the other of a restore or a purge, or
    /// written by a newer version ([`TrashStatus::Unknown`] or
    /// [`TrashKind::Unknown`]).
    NotTrashed(TrashId),
    /// The release kept changing for every attempt.
    Busy {
        tag: String,
    },
    /// The release is no longer at the etag the caller expected.
    Changed {
        tag: String,
    },
}

impl fmt::Display for TrashRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrashRefusal::NoRelease { tag } => write!(f, "release {tag} doesn't exist"),
            TrashRefusal::NoAsset { tag, filename } => write!(f, "release {tag} has no asset {filename}"),
            TrashRefusal::NoRecord(id) => write!(f, "no release trash record {id}"),
            TrashRefusal::NotTrashed(id) => write!(f, "release trash record {id} is not in the trash"),
            TrashRefusal::Busy { tag } => write!(f, "release {tag} kept changing, retry"),
            TrashRefusal::Changed { tag } => write!(f, "release {tag} changed since it was read"),
        }
    }
}

impl std::error::Error for TrashRefusal {}

/// The object names a record's assets may be deleted under. A legacy asset
/// object containing `/` or named `meta.json` may be another tag's (see
/// [`Remote::delete_release`]), so it never is.
fn deletable_objects(meta: &ReleaseMeta) -> impl Iterator<Item = &str> {
    meta.assets
        .iter()
        .map(AssetMeta::object_name)
        .filter(|object| !object.contains('/') && *object != RELEASE_META_SUFFIX)
}

fn release_shell(meta: &ReleaseMeta, assets: Vec<AssetMeta>) -> ReleaseMeta {
    ReleaseMeta {
        tag: meta.tag.clone(),
        title: meta.title.clone(),
        notes: meta.notes.clone(),
        assets,
        created_at: meta.created_at.clone(),
        created_by: meta.created_by.clone(),
        is_prerelease: meta.is_prerelease,
        is_draft: meta.is_draft,
        updated_at: meta.updated_at,
    }
}

impl Remote {
    fn trash_key(&self, id: &TrashId) -> String {
        self.key(&format!("{TRASH_PREFIX}/{id}{RECORD_SUFFIX}"))
    }

    /// Writes `record` under a fresh id for its tag.
    async fn put_new_record(&self, record: &TrashedRelease) -> Result<TrashId> {
        for secs in record.deleted_at..record.deleted_at + ID_ATTEMPTS {
            let id = TrashId::new(&record.meta.tag, secs);
            let cas = put_json(self.backend.as_ref(), &self.trash_key(&id), record, None, &self.cipher).await?;
            if cas == Cas::Ok {
                return Ok(id);
            }
        }
        anyhow::bail!(
            "release {}: no free trash record id in {ID_ATTEMPTS} seconds",
            record.meta.tag
        )
    }

    /// Deletes a record that holds nothing any more.
    ///
    /// # Errors
    ///
    /// The bucket didn't confirm it. A record left behind would offer a
    /// restore of what was purged, or of what was never trashed.
    async fn drop_record(&self, id: &TrashId) -> Result<()> {
        let outcome = self.backend.delete(&self.trash_key(id)).await?;
        if outcome.confirmed < outcome.attempted {
            anyhow::bail!("the bucket refused to delete the trash record {id}");
        }
        Ok(())
    }

    /// Moves the release of `tag` to the trash: the record first, then the
    /// metadata, so no moment exists where the release is in neither. Its
    /// asset objects stay in place.
    ///
    /// The metadata is deleted only at the etag the record was copied from
    /// ([`Backend::delete_cas`]), so an edit landing after the read is never
    /// discarded with it: the record is dropped and the release read again,
    /// up to [`WRITE_ATTEMPTS`] times.
    ///
    /// # Errors
    ///
    /// [`TrashRefusal::NoRelease`] or [`TrashRefusal::Busy`]; a storage or
    /// decrypt failure otherwise. A failure after the record landed leaves
    /// the record, and the release unless the failed delete landed anyway;
    /// [`Self::purge_trashed`] and [`Self::delete_release`] tolerate both.
    pub async fn trash_release(&self, tag: &str, cause: TrashCause<'_>) -> Result<TrashId> {
        for attempt in 1..=WRITE_ATTEMPTS {
            if let Some(id) = self.trash_release_once(tag, None, cause).await? {
                return Ok(id);
            }
            if attempt < WRITE_ATTEMPTS {
                cas_retry_backoff(attempt).await;
            }
        }
        Err(TrashRefusal::Busy { tag: tag.to_string() }.into())
    }

    /// [`Self::trash_release`] of the release only as it was at
    /// `expected_etag`, for a caller that decided on that version: one
    /// attempt, no read again.
    ///
    /// # Errors
    ///
    /// [`TrashRefusal::NoRelease`], or [`TrashRefusal::Changed`] when the
    /// release is at another etag or changes before its delete; otherwise as
    /// [`Self::trash_release`].
    pub async fn trash_release_at(&self, tag: &str, expected_etag: &str, cause: TrashCause<'_>) -> Result<TrashId> {
        self.trash_release_once(tag, Some(expected_etag), cause)
            .await?
            .ok_or_else(|| TrashRefusal::Changed { tag: tag.to_string() }.into())
    }

    /// `None` when the release is not at `expected_etag`, or changed between
    /// the read and the delete; the record is dropped then.
    async fn trash_release_once(
        &self,
        tag: &str,
        expected_etag: Option<&str>,
        cause: TrashCause<'_>,
    ) -> Result<Option<TrashId>> {
        let (mut meta, etag) = self.get_release(tag).await?;
        let Some(etag) = etag else {
            return Err(TrashRefusal::NoRelease { tag: tag.to_string() }.into());
        };
        if expected_etag.is_some_and(|expected| expected != etag) {
            return Ok(None);
        }
        // The restore writes back under `meta.tag`, never under the tag
        // the record was trashed from, so the two must agree.
        meta.tag = tag.to_string();
        let record = TrashedRelease {
            meta,
            kind: TrashKind::Release,
            deleted_at: unix_secs(),
            deleted_by: cause.deleted_by.to_string(),
            reason: cause.reason.to_string(),
            origin: cause.origin.to_string(),
            status: TrashStatus::Trashed,
        };
        let id = self.put_new_record(&record).await?;
        let deleted = self
            .backend
            .delete_cas(&self.release_key(tag), &etag)
            .await
            .with_context(|| format!("deleting release {tag} after trashing it as {id}"))?;
        if deleted == Cas::Ok {
            return Ok(Some(id));
        }
        self.drop_record(&id).await?;
        Ok(None)
    }

    /// Moves one asset of the release of `tag` to the trash: a record holding
    /// the release with only that asset, then a CAS of the metadata without
    /// it. The object stays in place.
    ///
    /// # Errors
    ///
    /// [`TrashRefusal::NoRelease`], [`TrashRefusal::NoAsset`] or
    /// [`TrashRefusal::Busy`]; a storage or decrypt failure otherwise.
    pub async fn trash_asset(&self, tag: &str, filename: &str, cause: TrashCause<'_>) -> Result<TrashId> {
        for attempt in 1..=WRITE_ATTEMPTS {
            if let Some(id) = self.trash_asset_once(tag, filename, None, cause).await? {
                return Ok(id);
            }
            if attempt < WRITE_ATTEMPTS {
                cas_retry_backoff(attempt).await;
            }
        }
        Err(TrashRefusal::Busy { tag: tag.to_string() }.into())
    }

    /// [`Self::trash_asset`] of the asset only while its recorded sha256 is
    /// `expected_sha256` (compared ignoring case), for a caller that decided
    /// on that content: one attempt, no read again.
    ///
    /// # Errors
    ///
    /// [`TrashRefusal::NoRelease`] or [`TrashRefusal::NoAsset`];
    /// [`TrashRefusal::Changed`] when the asset holds other content or the
    /// release changes before the write; otherwise as [`Self::trash_asset`].
    pub async fn trash_asset_at(
        &self,
        tag: &str,
        filename: &str,
        expected_sha256: &str,
        cause: TrashCause<'_>,
    ) -> Result<TrashId> {
        self.trash_asset_once(tag, filename, Some(expected_sha256), cause)
            .await?
            .ok_or_else(|| TrashRefusal::Changed { tag: tag.to_string() }.into())
    }

    /// `None` when the asset's content is not `expected_sha256`, or the
    /// release changed between the read and the write; the record is dropped
    /// then.
    async fn trash_asset_once(
        &self,
        tag: &str,
        filename: &str,
        expected_sha256: Option<&str>,
        cause: TrashCause<'_>,
    ) -> Result<Option<TrashId>> {
        let (mut meta, etag) = self.get_release(tag).await?;
        if etag.is_none() {
            return Err(TrashRefusal::NoRelease { tag: tag.to_string() }.into());
        }
        let Some(index) = meta.assets.iter().position(|a| a.filename == filename) else {
            return Err(TrashRefusal::NoAsset {
                tag: tag.to_string(),
                filename: filename.to_string(),
            }
            .into());
        };
        if expected_sha256.is_some_and(|expected| !meta.assets[index].sha256.eq_ignore_ascii_case(expected)) {
            return Ok(None);
        }
        let asset = meta.assets.remove(index);
        let record = TrashedRelease {
            meta: release_shell(&meta, vec![asset]),
            kind: TrashKind::Asset,
            deleted_at: unix_secs(),
            deleted_by: cause.deleted_by.to_string(),
            reason: cause.reason.to_string(),
            origin: cause.origin.to_string(),
            status: TrashStatus::Trashed,
        };
        let id = self.put_new_record(&record).await?;
        if self.put_release(&meta, etag.as_deref()).await? == Cas::Ok {
            return Ok(Some(id));
        }
        self.drop_record(&id).await?;
        Ok(None)
    }

    /// Every record, or only those of `tag`, in id order (per tag, oldest
    /// first). Restored records are included; [`TrashedRelease::status`]
    /// tells them apart.
    ///
    /// # Errors
    ///
    /// Any record that can't be read or decrypted fails the whole listing:
    /// skipping it would hide trashed bytes from the quota and from the
    /// objects [`Self::delete_release`] must keep.
    pub async fn list_release_trash(&self, tag: Option<&str>) -> Result<Vec<TrashEntry>> {
        let dir = self.key(&format!("{TRASH_PREFIX}/"));
        let scan = match tag {
            Some(tag) => format!("{dir}{}-", hex_tag(tag)),
            None => dir.clone(),
        };
        let keys = list_all_keys(self.backend.as_ref(), &scan).await?;
        let mut entries = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(id) = key
                .strip_prefix(&dir)
                .and_then(|name| name.strip_suffix(RECORD_SUFFIX))
                .and_then(|name| name.parse::<TrashId>().ok())
            else {
                warn!(key, "release trash: object that isn't a record, ignored");
                continue;
            };
            let (record, _etag): (TrashedRelease, _) = get_json(self.backend.as_ref(), &key, &self.cipher)
                .await
                .with_context(|| format!("reading release trash record {id}"))?;
            entries.push(TrashEntry { id, record });
        }
        Ok(entries)
    }

    /// Object names under `releases/<tag>/assets/` that a record of `tag`
    /// other than `except` still holds in the trash. A record of unknown
    /// status keeps its objects too.
    pub(super) async fn trashed_objects(&self, tag: &str, except: Option<&TrashId>) -> Result<BTreeSet<String>> {
        Ok(self
            .list_release_trash(Some(tag))
            .await?
            .into_iter()
            .filter(|entry| Some(&entry.id) != except && entry.record.status != TrashStatus::Restored)
            .flat_map(|entry| {
                entry
                    .record
                    .meta
                    .assets
                    .into_iter()
                    .map(|a| a.object_name().to_string())
            })
            .collect())
    }

    async fn get_record(&self, id: &TrashId) -> Result<(TrashedRelease, String)> {
        let (record, etag) = get_json(self.backend.as_ref(), &self.trash_key(id), &self.cipher)
            .await
            .with_context(|| format!("reading release trash record {id}"))?;
        let etag = etag.ok_or_else(|| TrashRefusal::NoRecord(id.clone()))?;
        Ok((record, etag))
    }

    /// Moves a trashed record, or one an earlier restore left behind, to
    /// [`TrashStatus::Restoring`] by CAS on its etag and returns it as
    /// written. Any other, or a kind written by a newer version, is
    /// [`TrashRefusal::NotTrashed`].
    async fn claim_for_restore(&self, id: &TrashId) -> Result<TrashedRelease> {
        let mut tag = String::new();
        for attempt in 1..=WRITE_ATTEMPTS {
            let (mut record, etag) = self.get_record(id).await?;
            if !matches!(record.status, TrashStatus::Trashed | TrashStatus::Restoring)
                || record.kind == TrashKind::Unknown
            {
                return Err(TrashRefusal::NotTrashed(id.clone()).into());
            }
            record.status = TrashStatus::Restoring;
            if self.write_record(id, &record, Some(&etag)).await? == Cas::Ok {
                return Ok(record);
            }
            tag = record.meta.tag;
            if attempt < WRITE_ATTEMPTS {
                cas_retry_backoff(attempt).await;
            }
        }
        Err(TrashRefusal::Busy { tag }.into())
    }

    async fn write_record(&self, id: &TrashId, record: &TrashedRelease, etag: Option<&str>) -> Result<Cas> {
        put_json(self.backend.as_ref(), &self.trash_key(id), record, etag, &self.cipher).await
    }

    /// Puts a trashed release or asset back. A release is created with
    /// `put_release(None)`, so it never replaces a release made since; an
    /// asset is appended to the tag's live release by CAS.
    ///
    /// The record is claimed as [`TrashStatus::Restoring`] before the
    /// metadata is written, so a purge can't delete its objects meanwhile. A
    /// record left `Restoring` by a restore that stopped is taken over.
    ///
    /// `Cas::Conflict` is a refusal by the release's current state: the tag
    /// has a release again (release record), or it has none or already has
    /// an asset of that filename (asset record), or the release kept
    /// changing. The record goes back to [`TrashStatus::Trashed`] then. A
    /// conflict is also what a retry gets once an earlier attempt's metadata
    /// did land; the record then says trashed while the live release lists
    /// its objects, which only keeps them from being deleted.
    ///
    /// # Errors
    ///
    /// [`TrashRefusal::NoRecord`], [`TrashRefusal::NotTrashed`] (also while
    /// a purge holds it) or [`TrashRefusal::Busy`]; a storage or decrypt
    /// failure otherwise. A failure after the claim leaves the record
    /// `Restoring`, and a new restore settles it, except for an
    /// [`AccessLost`], which puts it back to [`TrashStatus::Trashed`].
    pub async fn restore_release(&self, id: &TrashId) -> Result<Cas> {
        let mut record = self.claim_for_restore(id).await?;
        let restored = match record.kind {
            TrashKind::Release => self.put_release(&record.meta, None).await,
            TrashKind::Asset => self.append_asset(&record.meta).await,
            TrashKind::Unknown => return Err(TrashRefusal::NotTrashed(id.clone()).into()),
        };
        record.status = match &restored {
            Ok(Cas::Ok) => TrashStatus::Restored,
            Ok(Cas::Conflict) => TrashStatus::Trashed,
            // Nothing was written, so a purge may have the record again.
            Err(e) if AccessLost::of(e).is_some() => TrashStatus::Trashed,
            // Any other failure may have landed: a purge would delete live objects.
            Err(_) => return restored,
        };
        let (_, etag) = self.get_record(id).await?;
        let marked = self.write_record(id, &record, Some(&etag)).await.with_context(|| {
            format!(
                "release {} restore settled, but not its trash record {id}",
                record.meta.tag
            )
        })?;
        if marked == Cas::Conflict {
            warn!(tag = record.meta.tag, %id, "release restore settled, its trash record changed meanwhile");
        }
        restored
    }

    async fn append_asset(&self, trashed: &ReleaseMeta) -> Result<Cas> {
        let Some(asset) = trashed.assets.first() else {
            return Ok(Cas::Conflict);
        };
        for attempt in 1..=WRITE_ATTEMPTS {
            let (mut meta, etag) = self.get_release(&trashed.tag).await?;
            if etag.is_none() || meta.assets.iter().any(|a| a.filename == asset.filename) {
                return Ok(Cas::Conflict);
            }
            meta.assets.push(AssetMeta {
                filename: asset.filename.clone(),
                size: asset.size,
                sha256: asset.sha256.clone(),
                uploaded_at: asset.uploaded_at.clone(),
                uploaded_by: asset.uploaded_by.clone(),
                signature: asset.signature.clone(),
                signature_verified: asset.signature_verified,
                object: Some(asset.object_name().to_string()),
            });
            if self.put_release(&meta, etag.as_deref()).await? == Cas::Ok {
                return Ok(Cas::Ok);
            }
            if attempt < WRITE_ATTEMPTS {
                cas_retry_backoff(attempt).await;
            }
        }
        Ok(Cas::Conflict)
    }

    /// Deletes a record's asset objects, then the record: irreversible. A
    /// restored record's objects belong to the live release, so only the
    /// record goes; any object the tag's live release or another trashed
    /// record still lists is kept too.
    ///
    /// A trashed record is claimed as [`TrashStatus::Purging`] right before
    /// the deletes and only if it didn't change since the objects to keep
    /// were read, so a restore either lands before the claim and stops the
    /// purge, or is refused. A record left `Purging` is finished.
    ///
    /// # Errors
    ///
    /// [`TrashRefusal::NoRecord`], [`TrashRefusal::NotTrashed`] for a record
    /// a newer version wrote or a restore holds, or [`TrashRefusal::Busy`],
    /// also when the trash or the live release changed while the objects to
    /// keep were read; a storage or decrypt failure otherwise. An error
    /// before the claim leaves the record as it was, still restorable. If the
    /// backend doesn't confirm every object delete the record stays
    /// `Purging`, since some may be gone, and the purge can be retried.
    pub async fn purge_trashed(&self, id: &TrashId) -> Result<()> {
        let (record, _etag) = self.get_record(id).await?;
        self.check_guard().await?;
        if record.status == TrashStatus::Restored && record.kind != TrashKind::Unknown {
            return self.drop_record(id).await;
        }
        self.purge_if(id, |record| {
            matches!(record.status, TrashStatus::Trashed | TrashStatus::Purging)
        })
        .await?;
        Ok(())
    }

    /// The ids of the records, of any tag, that may have been deleted before
    /// the unix second `cutoff`, oldest first. Read from the key names alone,
    /// so it costs one listing whatever the trash holds; each is only a
    /// candidate for [`Self::purge_expired_trash`], which reads the record.
    ///
    /// # Errors
    ///
    /// The listing fails.
    pub async fn trash_older_than(&self, cutoff: u64) -> Result<Vec<TrashId>> {
        let dir = self.key(&format!("{TRASH_PREFIX}/"));
        let mut old: Vec<(u64, TrashId)> = list_all_keys(self.backend.as_ref(), &dir)
            .await?
            .iter()
            .filter_map(|key| {
                let id: TrashId = key.strip_prefix(&dir)?.strip_suffix(RECORD_SUFFIX)?.parse().ok()?;
                Some((id.secs()?, id))
            })
            .filter(|(secs, _)| *secs < cutoff)
            .collect();
        old.sort_by_key(|(secs, _)| *secs);
        Ok(old.into_iter().map(|(_, id)| id).collect())
    }

    /// [`Self::purge_trashed`] of the record only if `origin` deleted it and
    /// it was deleted before the unix second `cutoff`: for a retention, where
    /// nobody looked at the record. Returns the record purged.
    ///
    /// `None`, with nothing changed, when it must be kept: it is gone, another
    /// origin's, restored, being restored, written by a newer version, or its
    /// stamps don't prove its age. All of it is judged on the record as the
    /// claim's CAS replaces it, so a restore that lands after the caller chose
    /// `id` always wins. A restored record is kept too, unlike in
    /// [`Self::purge_trashed`]: it holds no bytes, only what happened.
    ///
    /// # Errors
    ///
    /// Those of [`Self::purge_trashed`] but the refusals above.
    pub async fn purge_expired_trash(&self, id: &TrashId, origin: &str, cutoff: u64) -> Result<Option<TrashedRelease>> {
        let purged = self
            .purge_if(id, |record| record.origin == origin && record.expired(id, cutoff))
            .await;
        match purged {
            Ok(record) => Ok(Some(record)),
            Err(e)
                if matches!(
                    e.downcast_ref::<TrashRefusal>(),
                    Some(TrashRefusal::NoRecord(_) | TrashRefusal::NotTrashed(_))
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Purges the record if `eligible` accepts it, judged again on every
    /// version of it the claim meets, and returns it as claimed. A record it
    /// doesn't accept, or a kind written by a newer version, is
    /// [`TrashRefusal::NotTrashed`].
    async fn purge_if(&self, id: &TrashId, eligible: impl Fn(&TrashedRelease) -> bool) -> Result<TrashedRelease> {
        let mut tag = String::new();
        for attempt in 1..=WRITE_ATTEMPTS {
            let (mut record, etag) = self.get_record(id).await?;
            if !eligible(&record) || record.kind == TrashKind::Unknown {
                return Err(TrashRefusal::NotTrashed(id.clone()).into());
            }
            // Read after the record and before the claim: a restore of this
            // record rewrites it first, so the claim at `etag` fails if one
            // could have made the live release list its objects since.
            let keys = self.purgeable_keys(id, &record.meta).await?;
            record.status = TrashStatus::Purging;
            if self.write_record(id, &record, Some(&etag)).await? == Cas::Ok {
                self.delete_purged(id, &keys).await?;
                return Ok(record);
            }
            tag = record.meta.tag;
            if attempt < WRITE_ATTEMPTS {
                cas_retry_backoff(attempt).await;
            }
        }
        Err(TrashRefusal::Busy { tag }.into())
    }

    /// The keys of the objects a purge of `id` deletes: the record's own but
    /// those something else still lists.
    async fn purgeable_keys(&self, id: &TrashId, meta: &ReleaseMeta) -> Result<Vec<String>> {
        let tag = &meta.tag;
        // The trash is read before the live release, so a trash of the live
        // release landing between the two reads is in neither: it writes its
        // record before deleting the metadata. Reading both again catches it,
        // as a record the first read didn't have or a keep-set that shrank.
        let (records, kept) = self.purge_keep_set(tag, id).await?;
        let (records_again, kept_again) = self.purge_keep_set(tag, id).await?;
        let appeared = records_again
            .iter()
            .any(|(other, status)| records.get(other) != Some(status));
        if appeared || kept_again != kept {
            return Err(TrashRefusal::Busy { tag: tag.clone() }.into());
        }
        Ok(deletable_objects(meta)
            .filter(|object| !kept.contains(*object))
            .map(|object| self.key(&format!("{RELEASES_PREFIX}/{tag}/assets/{object}")))
            .collect())
    }

    /// Deletes the objects of a record claimed as [`TrashStatus::Purging`],
    /// then the record.
    async fn delete_purged(&self, id: &TrashId, keys: &[String]) -> Result<()> {
        if !keys.is_empty() {
            let outcome = self.backend.delete_many(keys).await?;
            if outcome.confirmed < outcome.attempted {
                anyhow::bail!(
                    "purging {id}: {} of {} asset objects not deleted, record kept for a retry",
                    outcome.attempted - outcome.confirmed,
                    outcome.attempted
                );
            }
        }
        self.drop_record(id).await
    }

    /// The status of every record of `tag` but `except`, and the objects a
    /// purge of `except` must keep: those of every unrestored record and of
    /// the live release.
    async fn purge_keep_set(
        &self,
        tag: &str,
        except: &TrashId,
    ) -> Result<(BTreeMap<String, TrashStatus>, BTreeSet<String>)> {
        // The cache can miss a release, or an asset of it, that another process has just restored.
        let bucket = Remote {
            backend: Arc::new(Uncached(Arc::clone(&self.backend))),
            ..self.clone()
        };
        let mut records = BTreeMap::new();
        let mut kept = BTreeSet::new();
        for entry in bucket.list_release_trash(Some(tag)).await? {
            if &entry.id == except {
                continue;
            }
            if entry.record.status != TrashStatus::Restored {
                kept.extend(entry.record.meta.assets.iter().map(|a| a.object_name().to_string()));
            }
            records.insert(entry.id.as_str().to_string(), entry.record.status);
        }
        let (live, live_etag) = bucket
            .get_release(tag)
            .await
            .with_context(|| format!("reading release {tag} before purging {except}"))?;
        if live_etag.is_some() {
            kept.extend(live.assets.iter().map(|a| a.object_name().to_string()));
        }
        Ok((records, kept))
    }
}

/// Plaintext bytes of a repo's release assets, live and trashed, for the
/// owner's storage quota. `repo` is the bare uid, as
/// `storage::settings::get_repo_config` takes it.
///
/// Read from the sizes the release metadata and the trash records store,
/// not from a counter: every asset write already rewrites one of those, so
/// the figure can't drift and needs no reconcile, and no object is listed
/// or fetched. One listing of `releases/` and one of the trash, then one
/// read per release and per record.
///
/// An object counts once even when a trash record lists it too: a restore
/// whose record update was lost, or that a retry found already done, leaves
/// the record unrestored while the release lists the object again.
///
/// # Errors
///
/// A record or a live release that can't be read or decrypted, like
/// [`Remote::list_release_trash`]: skipping it would undercount the quota.
pub(crate) async fn release_bytes(backend: &dyn Backend, cipher: &Cipher, repo: &str) -> Result<u64> {
    let repo_dir = format!("{}/{repo}", crate::storage::REPOS_PREFIX);
    let releases_dir = format!("{repo_dir}/{RELEASES_PREFIX}/");
    let mut live = BTreeMap::new();
    let mut total = 0u64;
    for tag in super::release_tags(backend, cipher, &releases_dir).await? {
        let (release, _etag): (ReleaseMeta, _) =
            get_json(backend, &format!("{releases_dir}{tag}/{RELEASE_META_SUFFIX}"), cipher)
                .await
                .with_context(|| format!("reading release {tag}"))?;
        total = release.assets.iter().fold(total, |sum, a| sum.saturating_add(a.size));
        live.insert(
            tag,
            release
                .assets
                .iter()
                .map(|a| a.object_name().to_string())
                .collect::<BTreeSet<_>>(),
        );
    }
    let dir = format!("{repo_dir}/{TRASH_PREFIX}/");
    let unlisted = BTreeSet::new();
    for key in list_all_keys(backend, &dir).await? {
        if !key.ends_with(RECORD_SUFFIX) {
            continue;
        }
        let (record, _etag): (TrashedRelease, _) = get_json(backend, &key, cipher)
            .await
            .with_context(|| format!("reading release trash record {key}"))?;
        if record.status == TrashStatus::Restored {
            continue;
        }
        let listed = live.get(&record.meta.tag).unwrap_or(&unlisted);
        total = record
            .meta
            .assets
            .iter()
            .filter(|a| !listed.contains(a.object_name()))
            .fold(total, |sum, a| sum.saturating_add(a.size));
    }
    Ok(total)
}
