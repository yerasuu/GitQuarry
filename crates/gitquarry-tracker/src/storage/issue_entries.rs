//! Where the records are that belong to an issue and are kept apart from it, one
//! object each, all of a repo's in one collection: `<issue>-<id>`.

use crate::storage::thread::thread_key;
use anyhow::{Context, Result};
use gitquarry_wire::time::unix_nanos;
use s3db::{Backend, Collection};

/// The id is only unique within the issue.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntryKey {
    pub issue: u64,
    id: String,
}

impl EntryKey {
    /// `None` for an `id` that no record gets: it comes from a URL and ends up in
    /// an object's key.
    pub fn new(issue: u64, id: &str) -> Option<Self> {
        let (nanos, random) = id.split_once('-')?;
        let is_id = nanos.len() == 32
            && nanos.bytes().all(|b| b.is_ascii_digit())
            && random.len() == 8
            && random.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        is_id.then(|| EntryKey {
            issue,
            id: id.to_string(),
        })
    }

    /// One for a record of `issue` made now.
    pub(super) fn generate(issue: u64) -> Result<Self> {
        EntryKey::new(issue, &thread_key(unix_nanos())).context("a new record of an issue got an invalid id")
    }

    /// Sorts by when the record was made.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Names it within the repo, as [`Self::parse`] takes it.
    pub fn name(&self) -> String {
        format!("{}-{}", self.issue, self.id)
    }

    /// `None` for a name [`Self::name`] never gives.
    pub fn parse(name: &str) -> Option<Self> {
        let (issue, id) = name.split_once('-')?;
        EntryKey::new(issue.parse().ok()?, id).filter(|key| key.name() == name)
    }
}

/// Where every record of `collection` is, each issue's oldest first. Costs one
/// listing and reads no object.
pub(super) async fn list_keys(collection: &Collection, backend: &dyn Backend) -> Result<Vec<EntryKey>> {
    let names = collection.list_names(backend).await?;
    Ok(names.iter().filter_map(|name| EntryKey::parse(name)).collect())
}
