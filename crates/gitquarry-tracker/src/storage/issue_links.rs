//! Links between two issues of a repo that say nothing about either: "related
//! to". One object per pair, named `<a>-<b>` with the lower number first, so
//! the pair has one place whichever side it was made from and a listing of
//! names alone answers who is related to whom.
//!
//! Not fields of `IssueMeta`: a link is one write that touches neither issue.

use crate::storage::{REPOS_PREFIX, hard_delete, scan};
use anyhow::Result;
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, Collection};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};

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
    let collection = related_collection(uid);
    let name = pair_name(one, other);
    match collection.get::<IssueLink>(backend, cipher, &name).await {
        Ok((None, _)) => return Ok(false),
        Ok((Some(_), _)) => {}
        Err(e) if scan::is_undecodable(&e) => {}
        Err(e) => return Err(e),
    }
    hard_delete(backend, &collection.key(&name)?).await?;
    Ok(true)
}
