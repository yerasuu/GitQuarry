//! Time that people logged on an issue, one object each:
//! `issue-time/<issue>-<id>`. Apart from the issue, so that logging it never races
//! an edit of it. Whether an entry may be told of is its issue's to say
//! ([`super::issues::IssueMeta::visible_to`]): nothing here checks it, nor does the
//! object hold it.
//!
//! No total is stored. It could drift, and one over several issues would tell
//! whoever reads it of the confidential ones.

use crate::storage::issue_entries::{self, EntryKey};
use crate::storage::issue_questions::Person;
use crate::storage::scan::{Undecodable, read_entries};
use crate::storage::{REPOS_PREFIX, hard_delete, require_reader_floor};
use anyhow::{Result, bail};
use gitquarry_config::TIME_READER_FLOOR;
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, Collection};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

/// Entries held in memory at once while adding them up.
const SUM_STEP: usize = 1000;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeEntry {
    /// Who spent it, who is also who logged it.
    #[serde(default)]
    pub person: Person,
    #[serde(default)]
    pub minutes: u32,
    /// When it was spent, `YYYY-MM-DD` as the person's own calendar has it.
    #[serde(default)]
    pub day: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<String>,
}

/// Where an entry is.
pub type TimeKey = EntryKey;

fn collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issue-time")).without_history()
}

/// Where every entry of the repo is, each issue's oldest first. Costs one listing
/// and reads no object.
pub async fn list_keys(backend: &dyn Backend, uid: &Uid) -> Result<Vec<TimeKey>> {
    issue_entries::list_keys(&collection(uid), backend).await
}

#[derive(Debug, Default)]
pub struct ReadTime {
    /// In the order of the keys asked for.
    pub entries: Vec<(TimeKey, TimeEntry)>,
    /// Those that were decrypted but can't be parsed.
    pub unreadable: Vec<TimeKey>,
}

/// The entries at `keys`; one deleted meanwhile is left out.
///
/// # Errors
///
/// The first one that can't be read or decrypted.
pub async fn read(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, keys: &[TimeKey]) -> Result<ReadTime> {
    let names = keys.iter().map(TimeKey::name).collect();
    let what = "issue time entry";
    let found = read_entries(&collection(uid), names, backend, cipher, uid, what, Undecodable::Skip).await?;
    Ok(ReadTime {
        entries: found
            .items
            .into_iter()
            .filter_map(|(name, entry, _etag)| Some((TimeKey::parse(&name)?, entry)))
            .collect(),
        unreadable: found
            .undecodable
            .iter()
            .filter_map(|name| TimeKey::parse(name))
            .collect(),
    })
}

/// The time logged on one issue.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TimeSpent {
    pub minutes: u64,
    /// Entries that can't be parsed, which `minutes` lacks.
    pub unreadable: usize,
}

/// Adds up what is logged on each of `issues`, every one of which is in the
/// answer. Costs one listing, and one read for each entry they have.
///
/// # Errors
///
/// As [`read`].
pub async fn spent(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    issues: &BTreeSet<u64>,
) -> Result<HashMap<u64, TimeSpent>> {
    let mut spent: HashMap<u64, TimeSpent> = issues.iter().map(|number| (*number, TimeSpent::default())).collect();
    let mut keys = list_keys(backend, uid).await?;
    keys.retain(|key| issues.contains(&key.issue));
    for step in keys.chunks(SUM_STEP) {
        let found = read(backend, cipher, uid, step).await?;
        for (key, entry) in &found.entries {
            let total = spent.entry(key.issue).or_default();
            total.minutes = total.minutes.saturating_add(u64::from(entry.minutes));
        }
        for key in &found.unreadable {
            spent.entry(key.issue).or_default().unreadable += 1;
        }
    }
    Ok(spent)
}

/// The entry at `key` and its etag; `None` if there is none.
pub async fn get(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    key: &TimeKey,
) -> Result<(Option<TimeEntry>, Option<String>)> {
    collection(uid).get(backend, cipher, &key.name()).await
}

/// Compare-and-swap write; `None` for `expected_etag` only creates.
///
/// # Errors
///
/// The bucket failed, or a release that knows nothing of logged time can still
/// open it. Nothing was written in the latter case.
pub async fn put(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    key: &TimeKey,
    entry: &TimeEntry,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    require_reader_floor(backend, cipher, TIME_READER_FLOOR, "time entry on an issue").await?;
    collection(uid)
        .put(backend, cipher, &key.name(), entry, expected_etag)
        .await
}

/// Stores a new entry on `issue` and gives where.
///
/// # Errors
///
/// As [`put`].
pub async fn add(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, issue: u64, entry: &TimeEntry) -> Result<TimeKey> {
    let key = EntryKey::generate(issue)?;
    match put(backend, cipher, uid, &key, entry, None).await? {
        Cas::Ok => Ok(key),
        Cas::Conflict => bail!("key collision writing a time entry (nanos+random collision, extremely unlikely)"),
    }
}

/// Soft-delete: s3db keeps an archived copy, as of a comment.
///
/// # Errors
///
/// The entry is still there, or whether it is couldn't be told.
pub async fn delete(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, key: &TimeKey) -> Result<()> {
    collection(uid).delete(backend, cipher, &key.name()).await?;
    Ok(())
}

/// Deletes an entry for good, for one that shouldn't have been stored.
///
/// # Errors
///
/// As [`delete`].
pub async fn remove(backend: &dyn Backend, uid: &Uid, key: &TimeKey) -> Result<()> {
    hard_delete(backend, &collection(uid).key(&key.name())?).await
}
