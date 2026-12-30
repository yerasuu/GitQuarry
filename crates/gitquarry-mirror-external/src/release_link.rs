//! The release-phase link entity (design doc §9.1, task #517 / plan M4):
//! one `ExternalReleaseLink` per mirror and tag, at
//! `repos/<uid>/mirrors/<id>/release-links/<hex of the tag>`.
//!
//! The key is the tag hex-encoded (decision 6 of #278) so a tag containing
//! `/` does not create sub-prefixes — the same hazard #254 fixed for
//! deletions, where `releases/v1/` also holds `v1/rc1`. The link carries
//! both sides' whole-release digests as of the last sync and the asset map,
//! and **is the tombstone**: a release missing on one side with a link was
//! deleted there; without a link it is new. Every write goes through
//! [`merge_release_link`]'s CAS retry loop, like `merge_mr_link`, because a
//! sync pass accumulates its bookkeeping incrementally.
//!
//! The UI-facing per-release state lives in `ExternalMirror::release_status`
//! (M5), kept separate so an errored release never loses its link's digests.

use anyhow::{Result, bail};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, REPOS_PREFIX};

use crate::access::{OnDiverge, UPDATE_MAX_RETRIES};
use crate::divergence::Side;
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One synced release's memory, keyed by the hex-encoded tag. Fields per
/// §9.1 of the design doc.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExternalReleaseLink {
    /// The tag the release is on, as the release names it (not hex).
    #[serde(default)]
    pub tag: String,
    /// The release's id on the forge: u64 on GitHub and Gitea, the tag
    /// itself on GitLab (kept as a string so both shapes travel the same
    /// field; §9.1).
    #[serde(default)]
    pub remote_id: String,
    /// Whole-release digest (title, notes, draft, prerelease, set of
    /// assets) of the local side as of the last sync. Empty until the
    /// first pass that saw a local release.
    #[serde(default)]
    pub local_digest: String,
    /// Same for the remote side.
    #[serde(default)]
    pub remote_digest: String,
    /// filename -> what the last sync knew about the asset on the forge.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub assets: BTreeMap<String, ExternalReleaseAsset>,
    // Records written before the list ETag moved to
    // `ExternalMirror::release_list_etag` carry an `etag` key; serde drops
    // an unknown key, so they still load and lose it on the next write.
    /// Last error message and how many times in a row it repeated, capped
    /// by the caller; cleared on the first clean pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub attempts: u32,
    /// Unix seconds before which the periodic sweep does not retry this
    /// release after a failure; 0 when it is not backing off.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub retry_after: u64,
    /// The forge release under [`Self::remote_id`] was created by this
    /// mirror's push, so its dates are the push's, not the release's.
    /// `OnDiverge::NewestWins` decides nothing on such a date.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_is_copy: bool,
    /// Whether the forge release under [`Self::remote_id`] was a draft as of
    /// the last sync; `None` on a link written before this was recorded.
    /// GitHub lists drafts only to a token with push access, so a draft
    /// missing from a listing may well still be there: the release pass
    /// never takes one for deleted on the forge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_draft: Option<bool>,
    /// The versions a conflict level overwrote, oldest first, at most
    /// [`MAX_OVERWRITTEN`]: what a user puts back by hand to undo an
    /// automatic resolution. Written before the overwrite itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overwritten: Vec<OverwrittenRelease>,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// How many [`OverwrittenRelease`]s a link keeps. Every pass reads every
/// link, and notes may run to a megabyte, so the history is short: the
/// oldest goes when a new one comes.
pub const MAX_OVERWRITTEN: usize = 3;

/// One side's release as it was just before a conflict level overwrote it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverwrittenRelease {
    /// The side that lost.
    pub side: Side,
    pub title: String,
    pub notes: String,
    pub draft: bool,
    pub prerelease: bool,
    /// The forge's release id when [`Self::side`] is the forge's, else empty.
    #[serde(default)]
    pub remote_id: String,
    /// When it was overwritten, `YYYY-MM-DDTHH:MM:SSZ`.
    pub overwritten_at: String,
    /// The level that overwrote it.
    pub policy: OnDiverge,
}

/// One asset of a linked release: what §9.3's sync compares and deletes.
///
/// Like the link itself, an entry counts as synced only once it has a
/// `sha256`: one written by a failed first transfer holds only the
/// back-off, and reading it as a tombstone would take an asset that was
/// never synced for a deletion.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExternalReleaseAsset {
    #[serde(default)]
    pub remote_id: String,
    /// sha256 of the content both sides held as of the last sync: the
    /// forge's `digest` or what the transfer computed, the two having been
    /// compared whenever both existed.
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    /// Consecutive failed transfers of this asset; 0 after a clean one.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Unix seconds before which the periodic sweep does not retry this
    /// asset; 0 when it is not backing off.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub retry_after: u64,
}

impl ExternalReleaseAsset {
    pub fn synced(&self) -> bool {
        !self.sha256.is_empty()
    }
}

fn release_links_collection(uid: &Uid, remote_key: &str) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/mirrors/{remote_key}/release-links")).without_history()
}

/// The collection key for a tag: hex-encoded, so `v1/rc1` is one key, not a
/// nested prefix.
pub fn link_key(tag: &str) -> String {
    tag.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// `remote_key` is `ExternalMirror::remote_key`, here and in the functions below:
/// the bare id of a mirror whose URL changed names its first remote.
pub async fn get_release_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
    tag: &str,
) -> Result<(Option<ExternalReleaseLink>, Option<String>)> {
    release_links_collection(uid, remote_key)
        .get(backend, cipher, &link_key(tag))
        .await
}

pub async fn put_release_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
    link: &ExternalReleaseLink,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    let key = link_key(&link.tag);
    release_links_collection(uid, remote_key)
        .put(backend, cipher, &key, link, expected_etag)
        .await
}

/// CAS get/modify/put retry loop over one release link — the write half of
/// the release pass, mirroring `access::merge_mr_link`. Unlike the MR
/// variant it creates the link when absent: a first pass that discovers a
/// release on both sides is the normal way a link is born, and the caller
/// passes a closure that fills a default.
pub async fn merge_release_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
    tag: &str,
    apply: impl Fn(&mut ExternalReleaseLink),
) -> Result<()> {
    let collection = release_links_collection(uid, remote_key);
    let key = link_key(tag);
    for attempt in 1..=UPDATE_MAX_RETRIES {
        let (existing, etag) = collection.get::<ExternalReleaseLink>(backend, cipher, &key).await?;
        let mut link = existing.unwrap_or_default();
        if link.tag.is_empty() {
            link.tag = tag.to_string();
        }
        apply(&mut link);
        match collection.put(backend, cipher, &key, &link, etag.as_deref()).await? {
            Cas::Ok => return Ok(()),
            Cas::Conflict if attempt < UPDATE_MAX_RETRIES => {
                gitquarry_core::storage::cas_retry_backoff(attempt).await;
            }
            Cas::Conflict => break,
        }
    }
    bail!(
        "too many CAS conflicts updating release link for tag '{tag}' on mirror '{remote_key}' (giving up after {UPDATE_MAX_RETRIES} attempts)"
    )
}

/// Every link to this remote (tag ascending by key, so hex order).
pub async fn list_release_links(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
) -> Result<Vec<ExternalReleaseLink>> {
    let collection = release_links_collection(uid, remote_key);
    let keys = collection.list_names(backend).await?;
    let mut links = Vec::with_capacity(keys.len());
    for key in keys.iter().filter(|k| !k.contains('/')) {
        if let Some(link) = collection.get::<ExternalReleaseLink>(backend, cipher, key).await?.0 {
            links.push(link);
        }
    }
    links.sort_by_key(|l| link_key(l.tag.as_str()));
    Ok(links)
}

/// Removes one link — the release was deleted on both sides (§9.5) and the
/// tombstone is done.
///
/// # Errors
///
/// The link is still there, or whether it is couldn't be told.
pub async fn delete_release_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
    tag: &str,
) -> Result<()> {
    let collection = release_links_collection(uid, remote_key);
    collection.delete(backend, cipher, &link_key(tag)).await?;
    Ok(())
}
