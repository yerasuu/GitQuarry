//! The bytes of release assets that no release lists: of an asset whose delete
//! the bucket refused, or of an upload whose process died before the release
//! named it.
//!
//! From the bucket alone the latter looks like an upload another process is
//! still making, whose bytes land before the release lists them, and no backend
//! tells an object's age. So the first [`Remote::sweep_unlisted_assets`] that
//! finds one only notes it, and one that still finds it [`MIN_QUIET_SECS`] later
//! deletes it. Nothing lists an object by then: its name is only ever used by
//! the upload that made it ([`super::unique_asset_object`]).

use super::{RELEASE_META_SUFFIX, RELEASES_PREFIX, Remote, TrashStatus};
use crate::domain::unfinished_creation::{Action, MIN_QUIET_SECS};
use crate::storage::all_deleted;
use crate::storage::uncached::Uncached;
use anyhow::{Context, Result};
use gitquarry_wire::without_contents;
use s3db::Entity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// The unlisted assets of a repo that earlier sweeps found.
#[derive(Debug, Default, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/unlisted-assets", without_history)]
pub struct UnlistedNote {
    #[serde(default)]
    #[entity(key)]
    pub uid: String,
    /// By key, the Unix seconds of the first sweep that found it.
    #[serde(default)]
    pub since: BTreeMap<String, u64>,
}

#[derive(Debug)]
pub struct UnlistedAsset {
    pub key: String,
    pub bytes: u64,
    pub state: UnlistedState,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UnlistedState {
    /// Never noted: the wait hasn't started.
    NotNoted,
    /// Noted, and to be deleted if it is still unlisted in `secs`.
    Waiting {
        secs: u64,
    },
    /// Unlisted for long enough; [`Action::Apply`] deletes it.
    Removable,
    Removed,
    /// It couldn't be deleted, and why.
    Failed(String),
}

impl Remote {
    /// Finds the asset objects that neither a release nor its trash lists and,
    /// with [`Action::Apply`], notes them or deletes those noted long enough
    /// ago. `now` is in Unix seconds. The caller must not apply it to a backup's
    /// replica, which may hold the last copy.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be listed, or a release, a trash record or the note
    /// couldn't be read: nothing is deleted, since what it lists isn't known.
    /// Or the note couldn't be written.
    pub async fn sweep_unlisted_assets(&self, action: Action, now: u64) -> Result<Vec<UnlistedAsset>> {
        let unlisted = self.unlisted_assets().await?;
        let uid = self.repo_uid();
        let (note, etag) = UnlistedNote::get(self.backend.as_ref(), &self.cipher, uid)
            .await
            .context("reading the note of its unlisted assets")?;
        let noted = note.unwrap_or_default().since;
        let mut still = BTreeMap::new();
        let mut found = Vec::with_capacity(unlisted.len());
        for (key, bytes) in unlisted {
            let since = noted.get(&key).copied();
            // A clock behind the one that noted it counts as no time at all.
            let secs = MIN_QUIET_SECS.saturating_sub(since.map_or(0, |since| now.saturating_sub(since)));
            let state = match (action, since, secs) {
                (Action::Report, None, _) => UnlistedState::NotNoted,
                (Action::Report, Some(_), 0) => UnlistedState::Removable,
                (Action::Apply, Some(_), 0) => match self.backend.delete(&key).await.and_then(all_deleted) {
                    Ok(()) => UnlistedState::Removed,
                    Err(e) => UnlistedState::Failed(without_contents(&e)),
                },
                _ => UnlistedState::Waiting { secs },
            };
            if state != UnlistedState::Removed {
                still.insert(key.clone(), since.unwrap_or(now));
            }
            found.push(UnlistedAsset { key, bytes, state });
        }
        if action == Action::Apply && still != noted {
            self.note_unlisted(still, etag.as_deref())
                .await
                .context("noting its unlisted assets")?;
        }
        Ok(found)
    }

    async fn note_unlisted(&self, since: BTreeMap<String, u64>, etag: Option<&str>) -> Result<()> {
        let uid = self.repo_uid();
        if since.is_empty() {
            // Not `Collection::delete`, which would keep a tombstone and a copy
            // of a note nobody restores.
            return all_deleted(self.backend.delete(&UnlistedNote::COLLECTION.key(uid)?).await?);
        }
        let note = UnlistedNote {
            uid: uid.to_string(),
            since,
        };
        // A `Conflict` is another sweep that noted them just now.
        let _ = note.put(self.backend.as_ref(), &self.cipher, etag).await?;
        Ok(())
    }

    /// Keys and sizes, in key order.
    async fn unlisted_assets(&self) -> Result<BTreeMap<String, u64>> {
        let dir = self.key(&format!("{RELEASES_PREFIX}/"));
        let mut stored: BTreeMap<String, u64> = self
            .backend
            .list_prefix(&dir)
            .await?
            .into_iter()
            .filter(|(key, _)| key.strip_prefix(&dir).is_some_and(is_asset))
            .collect();
        if stored.is_empty() {
            return Ok(stored);
        }
        // The cache can miss an asset another process has just uploaded or restored.
        let bucket = Remote {
            backend: Arc::new(Uncached(Arc::clone(&self.backend))),
            ..self.clone()
        };
        let mut listed = bucket.trashed_keys().await?;
        for tag in bucket.list_release_tags().await? {
            let (release, _etag) = bucket
                .get_release(&tag)
                .await
                .with_context(|| format!("reading release {tag}"))?;
            listed.extend(release.assets.iter().map(|a| self.asset_key(&tag, a.object_name())));
        }
        // Again: a release trashed between the two reads above is in neither,
        // since its record is written before its metadata goes.
        listed.extend(bucket.trashed_keys().await?);
        stored.retain(|key, _| !listed.contains(key));
        Ok(stored)
    }

    /// The keys of the objects that belong to the trash.
    async fn trashed_keys(&self) -> Result<BTreeSet<String>> {
        let entries = self.list_release_trash(None).await?;
        Ok(entries
            .iter()
            .filter(|entry| entry.record.status != TrashStatus::Restored)
            .flat_map(|entry| {
                let meta = &entry.record.meta;
                meta.assets.iter().map(|a| self.asset_key(&meta.tag, a.object_name()))
            })
            .collect())
    }

    fn asset_key(&self, tag: &str, object: &str) -> String {
        self.key(&format!("{RELEASES_PREFIX}/{tag}/assets/{object}"))
    }
}

/// Whether `tail`, under `releases/`, is where an upload puts an asset. Not a
/// `meta.json`, which may be the metadata of the release of `<tag>/assets`.
fn is_asset(tail: &str) -> bool {
    tail.rsplit_once("/assets/")
        .is_some_and(|(_tag, object)| !object.is_empty() && !object.contains('/') && object != RELEASE_META_SUFFIX)
}
