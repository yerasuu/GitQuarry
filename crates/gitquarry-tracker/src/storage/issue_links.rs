//! Links stored apart from the issues they join, one object each. Not fields
//! of `IssueMeta`: a link is one write that touches no issue, and an older
//! release that rewrites the issue doesn't drop it.
//!
//! `related/<a>-<b>`: two issues related to each other, the lower number
//! first, so the pair has one place whichever side it was made from.
//! `merge/<mr>-<issue>`: an issue a merge request is linked to, and whether
//! merging it closes the issue. In both, a listing of names alone answers what
//! is linked to what.

use crate::storage::scan::{self, Undecodable};
use crate::storage::{REPOS_PREFIX, cas_retry_backoff, hard_delete};
use anyhow::{Result, bail};
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, Collection};
use s3db_crypto::Cipher;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Who made a link and when; the issues are in its name.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct IssueLink {
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub created_at: String,
}

fn related_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issue-links/related")).without_history()
}

fn pair_name(one: u64, other: u64) -> String {
    format!("{}-{}", one.min(other), one.max(other))
}

/// `None` for a name [`pair_name`] never gives.
fn parse_pair(name: &str) -> Option<(u64, u64)> {
    let (low, high) = name.split_once('-')?;
    let (low, high) = (low.parse().ok()?, high.parse().ok()?);
    (low < high && pair_name(low, high) == name).then_some((low, high))
}

/// Every pair of related issues of the repo, the lower number first. Costs one
/// listing and reads no object.
pub async fn list_related(backend: &dyn Backend, uid: &Uid) -> Result<Vec<(u64, u64)>> {
    let names = related_collection(uid).list_names(backend).await?;
    Ok(names.iter().filter_map(|name| parse_pair(name)).collect())
}

/// Relates two different issues; whether they weren't already.
pub async fn add_related(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    one: u64,
    other: u64,
    link: &IssueLink,
) -> Result<bool> {
    let written = related_collection(uid)
        .put(backend, cipher, &pair_name(one, other), link, None)
        .await?;
    Ok(written == Cas::Ok)
}

/// Whether the two were related. Nothing of the link is kept: the history of
/// both issues tells of it.
///
/// # Errors
///
/// A link that doesn't decrypt is left in place: that is the wrong key or
/// tampering, not a link someone made.
pub async fn remove_related(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, one: u64, other: u64) -> Result<bool> {
    remove::<IssueLink>(backend, cipher, &related_collection(uid), &pair_name(one, other)).await
}

/// A merge request's link to an issue; both numbers are in its name.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MergeLink {
    /// Who made the link or last chose whether it closes.
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub created_at: String,
    /// Whether merging closes the issue. It stands above a `closes #N` in the
    /// merge request's text, so `false` keeps the issue open.
    #[serde(default)]
    pub closes: bool,
}

/// How often [`set_merge_link`] reads again after losing a race.
const SET_ATTEMPTS: u32 = 4;

fn merge_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issue-links/merge")).without_history()
}

fn merge_name((merge_request, issue): (u64, u64)) -> String {
    format!("{merge_request}-{issue}")
}

/// `None` for a name [`merge_name`] never gives.
fn parse_merge_name(name: &str) -> Option<(u64, u64)> {
    let (merge_request, issue) = name.split_once('-')?;
    let pair = (merge_request.parse().ok()?, issue.parse().ok()?);
    (merge_name(pair) == name).then_some(pair)
}

/// Every link of the repo's merge requests, as `(merge request, issue)`. Costs
/// one listing and reads no object.
pub async fn list_merge_links(backend: &dyn Backend, uid: &Uid) -> Result<Vec<(u64, u64)>> {
    let names = merge_collection(uid).list_names(backend).await?;
    Ok(names.iter().filter_map(|name| parse_merge_name(name)).collect())
}

/// Whether each of `links` closes its issue; one removed meanwhile is left
/// out. One that can't be parsed doesn't close: somebody chose, and nobody
/// can tell what.
///
/// # Errors
///
/// A link that can't be read or decrypted.
pub async fn merge_links_closing(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    links: &[(u64, u64)],
) -> Result<BTreeMap<(u64, u64), bool>> {
    let names = links.iter().copied().map(merge_name).collect();
    let collection = merge_collection(uid);
    let what = "merge request link";
    let found =
        scan::read_entries::<MergeLink>(&collection, names, backend, cipher, uid, what, Undecodable::Skip).await?;
    let read = found.items.iter().map(|(name, link, _etag)| (name, link.closes));
    let damaged = found.undecodable.iter().map(|name| (name, false));
    Ok(read
        .chain(damaged)
        .filter_map(|(name, closes)| Some((parse_merge_name(name)?, closes)))
        .collect())
}

/// Links a merge request to an issue, or changes whether an existing link
/// closes it; whether anything changed.
///
/// # Errors
///
/// A link in its place that doesn't decrypt, which is left there, or one that
/// others keep changing.
pub async fn set_merge_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    pair: (u64, u64),
    link: &MergeLink,
) -> Result<bool> {
    let collection = merge_collection(uid);
    let name = merge_name(pair);
    for attempt in 1..=SET_ATTEMPTS {
        let etag = match collection.get::<MergeLink>(backend, cipher, &name).await {
            Ok((Some(stored), _)) if stored.closes == link.closes => return Ok(false),
            Ok((_, etag)) => etag,
            Err(e) if scan::is_undecodable(&e) => {
                hard_delete(backend, &collection.key(&name)?).await?;
                None
            }
            Err(e) => return Err(e),
        };
        if collection.put(backend, cipher, &name, link, etag.as_deref()).await? == Cas::Ok {
            return Ok(true);
        }
        cas_retry_backoff(attempt).await;
    }
    bail!("the link {name} kept changing while it was written")
}

/// Whether the two were linked; otherwise as [`remove_related`].
///
/// # Errors
///
/// As [`remove_related`].
pub async fn remove_merge_link(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, pair: (u64, u64)) -> Result<bool> {
    remove::<MergeLink>(backend, cipher, &merge_collection(uid), &merge_name(pair)).await
}

async fn remove<T: DeserializeOwned + Default>(
    backend: &dyn Backend,
    cipher: &Cipher,
    collection: &Collection,
    name: &str,
) -> Result<bool> {
    match collection.get::<T>(backend, cipher, name).await {
        Ok((None, _)) => return Ok(false),
        Ok((Some(_), _)) => {}
        Err(e) if scan::is_undecodable(&e) => {}
        Err(e) => return Err(e),
    }
    hard_delete(backend, &collection.key(name)?).await?;
    Ok(true)
}
