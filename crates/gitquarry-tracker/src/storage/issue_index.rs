//! A per-repo index of who points at an issue (as parent, as a dependency,
//! by mentioning it) and who mentions a merge request, so an issue page
//! doesn't read every issue of the repo to find them.
//!
//! Derived, never authoritative: `IssueMeta` stays the truth and the index
//! is only trusted while [`IndexState::trusted`] holds; `domain::issue::index`
//! owns when it is written, checked and rebuilt. Entries hold issue numbers
//! only, sealed like every other object, and are written with a plain CAS
//! `put` (no history), since an old version of an index entry is worth
//! nothing.

use crate::storage::REPOS_PREFIX;
use anyhow::{Result, ensure};
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, Collection, Update};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// What one issue says about others, as the index last applied it: the
/// facts the reverse sets of other entries were built from.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnLinks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub blocks: BTreeSet<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub blocked_by: BTreeSet<u64>,
    /// Issue numbers its body mentions as `#N`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub mentions: BTreeSet<u64>,
    /// Merge request numbers its body mentions as `!N`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub merge_request_mentions: BTreeSet<u64>,
}

impl OwnLinks {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The index entry of issue number `N`. An entry can exist for a number no
/// issue has yet (another body mentions `#N` first); its [`Self::own`] is
/// then empty.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueLinks {
    #[serde(default)]
    pub own: OwnLinks,
    /// Issues whose `parent` is `N`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub children: BTreeSet<u64>,
    /// Issues whose `blocks` lists `N`, i.e. the other side of `N` being
    /// blocked by them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub listed_in_blocks: BTreeSet<u64>,
    /// Issues whose `blocked_by` lists `N`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub listed_in_blocked_by: BTreeSet<u64>,
    /// Issues whose body mentions `#N`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub mentioned_by: BTreeSet<u64>,
}

/// The index entry of merge request number `N`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRequestLinks {
    /// Issues whose body mentions `!N`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub mentioned_by: BTreeSet<u64>,
}

/// Bumped when an entry's meaning changes, so an index built by another
/// version reads as not built and is rebuilt rather than misread.
const BUILT_NAME: &str = "built-v1";

/// In place of [`BUILT_NAME`] when the rebuild met issues it couldn't parse,
/// so a tracker that doesn't know it takes the index as not built instead of
/// complete.
const PARTLY_BUILT_NAME: &str = "partly-built-v1";

const PENDING_PREFIX: &str = "pending-";

/// The marker body is never read back: its name carries everything a
/// reader or a rebuild needs. It still goes through the sealed `put` like
/// every object in the bucket.
#[derive(Default, Serialize, Deserialize)]
struct Marker {}

#[derive(Default, Serialize, Deserialize)]
struct PartlyBuilt {
    /// The issues no entry says anything about.
    unread: BTreeSet<u64>,
}

fn state_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issue-index/state")).without_history()
}

fn issues_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issue-index/issues")).without_history()
}

fn merge_requests_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issue-index/merge-requests")).without_history()
}

/// A write that may have changed an issue without finishing its index
/// update yet.
#[derive(Debug)]
pub struct PendingWrite {
    /// The marker's name, for [`clear_pending`].
    pub name: String,
    /// Unix millis. A marker name this version can't parse reads as 0, the
    /// oldest possible: it is still a write that may not have finished.
    pub started_ms: u128,
}

/// What one listing of the index's state prefix says.
#[derive(Debug, Default)]
pub struct IndexState {
    /// A full rebuild finished, with this version's entry layout.
    pub built: bool,
    /// That rebuild couldn't parse every issue; [`unread_issues`] names the
    /// ones its entries leave out.
    pub partly: bool,
    pub pending: Vec<PendingWrite>,
}

impl IndexState {
    /// Whether entries can answer for the scan right now.
    pub fn trusted(&self) -> bool {
        self.built && self.pending.is_empty()
    }
}

pub fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// One listing of a prefix that holds at most the build marker and the
/// pending markers of writes in flight, so its cost doesn't follow the
/// number of issues.
pub async fn read_state(backend: &dyn Backend, uid: &Uid) -> Result<IndexState> {
    let mut state = IndexState::default();
    for name in state_collection(uid).list_names(backend).await? {
        if name == BUILT_NAME {
            state.built = true;
        } else if name == PARTLY_BUILT_NAME {
            state.built = true;
            state.partly = true;
        } else if let Some(rest) = name.strip_prefix(PENDING_PREFIX) {
            let started_ms = rest.split('-').next().and_then(|m| m.parse().ok()).unwrap_or(0);
            state.pending.push(PendingWrite { name, started_ms });
        }
    }
    Ok(state)
}

/// Records that a write which may change what the index says is starting;
/// returns the marker's name for [`clear_pending`]. The name holds its start
/// time so a rebuild can tell an abandoned marker from one in flight without
/// reading it.
pub async fn mark_pending(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<String> {
    let name = format!("{PENDING_PREFIX}{:020}-{:08x}", now_millis(), rand::random::<u32>());
    let written = state_collection(uid)
        .put(backend, cipher, &name, &Marker {}, None)
        .await?;
    ensure!(written == Cas::Ok, "index marker {name} is already taken");
    Ok(name)
}

/// A hard delete: a marker is bookkeeping with nothing worth restoring, so
/// `Collection::delete`'s archive-and-tombstone would only leave litter.
pub async fn clear_pending(backend: &dyn Backend, uid: &Uid, name: &str) -> Result<()> {
    hard_delete(backend, &state_collection(uid).key(name)?).await
}

/// # Errors
///
/// Un-building deletes both build markers, or neither when one doesn't
/// decrypt.
pub async fn set_built(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, built: bool) -> Result<()> {
    let collection = state_collection(uid);
    if !built {
        let markers = [IndexObject::Built, IndexObject::PartlyBuilt];
        for marker in markers {
            ensure!(
                decrypts(backend, cipher, uid, marker).await?,
                "{} doesn't decrypt; it is left in place",
                marker.key(uid)?
            );
        }
        for marker in markers {
            delete(backend, uid, marker).await?;
        }
        return Ok(());
    }
    let (_, etag) = collection.get::<Marker>(backend, cipher, BUILT_NAME).await?;
    if etag.is_none() {
        // A conflict means another rebuild marked it first, which is the
        // same outcome.
        let _ = collection.put(backend, cipher, BUILT_NAME, &Marker {}, None).await?;
    }
    Ok(())
}

/// Marks the index built from every issue but `unread`, which couldn't be
/// parsed. Expects the index marked not built; [`Cas::Conflict`] means that
/// another rebuild marked it since, perhaps without the same issues.
pub async fn set_partly_built(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    unread: &BTreeSet<u64>,
) -> Result<Cas> {
    let marker = PartlyBuilt { unread: unread.clone() };
    state_collection(uid)
        .put(backend, cipher, PARTLY_BUILT_NAME, &marker, None)
        .await
}

/// The issues left out of an index whose state says [`IndexState::partly`];
/// `None` if it stopped being so since that state was read.
pub async fn unread_issues(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<Option<BTreeSet<u64>>> {
    let (marker, _etag) = state_collection(uid)
        .get::<PartlyBuilt>(backend, cipher, PARTLY_BUILT_NAME)
        .await?;
    Ok(marker.map(|marker| marker.unread))
}

/// One object of the index, for [`decrypts`] and [`delete`].
#[derive(Debug, Clone, Copy)]
pub enum IndexObject {
    IssueLinks(u64),
    MergeRequestLinks(u64),
    Built,
    /// What [`unread_issues`] reads.
    PartlyBuilt,
}

impl IndexObject {
    fn key(self, uid: &Uid) -> Result<String> {
        match self {
            Self::IssueLinks(number) => issues_collection(uid).key(&number.to_string()),
            Self::MergeRequestLinks(number) => merge_requests_collection(uid).key(&number.to_string()),
            Self::Built => state_collection(uid).key(BUILT_NAME),
            Self::PartlyBuilt => state_collection(uid).key(PARTLY_BUILT_NAME),
        }
    }
}

/// `false` if `object` is stored and doesn't decrypt: a wrong key or a swapped
/// object, which nothing may delete or replace on its own, derived or not. A
/// missing one counts as decrypting.
///
/// # Errors
///
/// The bucket failed the read, so nothing is known about the object.
pub async fn decrypts(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, object: IndexObject) -> Result<bool> {
    let key = object.key(uid)?;
    let (sealed, _etag) = backend.get(&key).await?;
    // An empty object holds nothing that another key could have sealed.
    Ok(sealed.is_empty() || cipher.open(&key, &sealed).is_ok())
}

/// Hard delete, as for markers: the index is rebuilt from the issues, never
/// restored. Only for an object that [`decrypts`].
pub async fn delete(backend: &dyn Backend, uid: &Uid, object: IndexObject) -> Result<()> {
    hard_delete(backend, &object.key(uid)?).await
}

async fn hard_delete(backend: &dyn Backend, key: &str) -> Result<()> {
    ensure!(
        backend.delete(key).await?.confirmed == 1,
        "the bucket still has {key} after a delete it accepted"
    );
    Ok(())
}

/// `number`'s entry and its etag, for a CAS write with [`put_issue_links`];
/// a missing entry reads as empty, with no etag.
pub async fn get_issue_links(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
) -> Result<(IssueLinks, Option<String>)> {
    issues_collection(uid)
        .get_or_default(backend, cipher, &number.to_string())
        .await
}

pub async fn put_issue_links(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    links: &IssueLinks,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    issues_collection(uid)
        .put(backend, cipher, &number.to_string(), links, expected_etag)
        .await
}

/// Applies `mutate` to `number`'s entry under `Collection::update`'s own
/// CAS retry loop; `mutate` answers whether anything changed, so an entry
/// already right costs one read and no write.
pub async fn update_issue_links(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    mut mutate: impl FnMut(&mut IssueLinks) -> bool,
) -> Result<()> {
    issues_collection(uid)
        .update(backend, cipher, &number.to_string(), |links: &mut IssueLinks| {
            Ok(if mutate(links) { Update::Write } else { Update::Keep })
        })
        .await?;
    Ok(())
}

pub async fn get_merge_request_links(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
) -> Result<MergeRequestLinks> {
    let (links, _etag) = merge_requests_collection(uid)
        .get_or_default(backend, cipher, &number.to_string())
        .await?;
    Ok(links)
}

/// As [`update_issue_links`], for a merge request's entry.
pub async fn update_merge_request_links(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    mut mutate: impl FnMut(&mut MergeRequestLinks) -> bool,
) -> Result<()> {
    merge_requests_collection(uid)
        .update(backend, cipher, &number.to_string(), |links: &mut MergeRequestLinks| {
            Ok(if mutate(links) { Update::Write } else { Update::Keep })
        })
        .await?;
    Ok(())
}

/// Numbers that have an issue entry, for a rebuild to drop the ones it no
/// longer needs.
pub async fn issue_link_numbers(backend: &dyn Backend, uid: &Uid) -> Result<Vec<u64>> {
    Ok(issues_collection(uid)
        .list_names(backend)
        .await?
        .iter()
        .filter_map(|name| name.parse().ok())
        .collect())
}

pub async fn merge_request_link_numbers(backend: &dyn Backend, uid: &Uid) -> Result<Vec<u64>> {
    Ok(merge_requests_collection(uid)
        .list_names(backend)
        .await?
        .iter()
        .filter_map(|name| name.parse().ok())
        .collect())
}
