//! Milestone metadata — same `s3db` [`Collection`] convention as
//! [`super::issues`] (see that module's own doc comment for why:
//! per-repo-uid-scoped metadata built with `Collection::new_owned` rather
//! than `#[derive(Entity)]`, which needs a compile-time-literal collection
//! name).
//!
//! Like issues, milestones never cross the core/federation IPC boundary in
//! this version — no `gitquarry-wire` detour, the types just live here.

use crate::storage::scan::{Undecodable, read_all};
use crate::storage::{CREATE_ATTEMPTS, REPOS_PREFIX, highest_number};
use anyhow::{Result, bail};
use gitquarry_wire::{PartialListing, Uid};
use s3db::Collection;
use s3db::{Backend, Cas};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MilestoneStatus {
    #[default]
    Open,
    Closed,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MilestoneMeta {
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    /// Markdown, same rendering path as an issue's body.
    #[serde(default)]
    pub description: String,
    /// `YYYY-MM-DD` since `domain::milestone` validates it on write. A value
    /// stored before that may be free text and still loads as typed. Empty
    /// means no due date set.
    #[serde(default)]
    pub due_date: String,
    /// `YYYY-MM-DD` and never after `due_date` (validated on write); empty
    /// means no start date, and then nothing is stored.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_date: String,
    #[serde(default)]
    pub status: MilestoneStatus,
    /// How many currently-open public issues have this milestone set, maintained
    /// incrementally (`domain::milestone::move_counts`) rather than computed by
    /// scanning every issue in the repo for every reader. A confidential one is
    /// never in it, as anybody may be answered with it. Same
    /// "doesn't need to stay in sync with reality" tolerance as
    /// `RepoConfig::fork_count`: a lost race under concurrent issue edits
    /// just drifts the count by one, self-heals on the next successful
    /// milestone (re)assignment or status change.
    #[serde(default)]
    pub open_issues: u32,
    /// Same tolerance as [`Self::open_issues`], for closed ones.
    #[serde(default)]
    pub closed_issues: u32,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct MilestoneCounter {
    #[serde(default)]
    next: u64,
}

/// Reserved key in every repo's milestones collection, never a valid
/// milestone number (numbers start at 1) — same convention as
/// `issues::COUNTER_KEY`.
const COUNTER_KEY: &str = "_counter";

/// Same retry bound as `issues::COUNTER_MAX_RETRIES`.
const COUNTER_MAX_RETRIES: u32 = 8;

pub fn milestones_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/milestones")).without_history()
}

/// Mints the next sequential milestone number for this repo — same CAS
/// get/increment/put retry loop as `issues::next_issue_number`, against its
/// own counter (milestone numbers, issue numbers, and PR numbers are all
/// independent sequences).
pub async fn next_milestone_number(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<u64> {
    mint(backend, cipher, uid, 1).await
}

/// [`next_milestone_number`], but not below `at_least`.
async fn mint(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, at_least: u64) -> Result<u64> {
    let collection = milestones_collection(uid);
    for attempt in 1..=COUNTER_MAX_RETRIES {
        let (counter, etag) = collection.get::<MilestoneCounter>(backend, cipher, COUNTER_KEY).await?;
        let number = counter.map_or(at_least, |c| c.next.max(at_least));
        let updated = MilestoneCounter { next: number + 1 };
        match collection
            .put(backend, cipher, COUNTER_KEY, &updated, etag.as_deref())
            .await?
        {
            Cas::Ok => return Ok(number),
            Cas::Conflict if attempt < COUNTER_MAX_RETRIES => {
                crate::storage::cas_retry_backoff(attempt).await;
                continue;
            }
            Cas::Conflict => break,
        }
    }
    bail!("too many CAS conflicts minting a milestone number (giving up after {COUNTER_MAX_RETRIES} attempts)")
}

/// Stores `milestone` as a new milestone and gives it its number, whatever it came
/// with.
///
/// A counter behind the numbers taken, as a restore of an earlier release left
/// it, is moved past them all: no milestone is replaced and no number given twice.
///
/// # Errors
///
/// The bucket failed, or every number tried was taken; no milestone was created
/// in the latter case.
pub async fn create_milestone(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    milestone: &mut MilestoneMeta,
) -> Result<()> {
    milestone.number = next_milestone_number(backend, cipher, uid).await?;
    for _ in 0..CREATE_ATTEMPTS {
        if put_milestone(backend, cipher, uid, milestone, None).await? == Cas::Ok {
            return Ok(());
        }
        tracing::warn!(repo = %uid, number = milestone.number, "milestone number already taken; moving the counter past them all");
        let highest = highest_number(&milestones_collection(uid), backend).await?;
        milestone.number = mint(backend, cipher, uid, highest + 1).await?;
    }
    bail!("milestone number collision: {CREATE_ATTEMPTS} numbers in a row were already taken")
}

/// Current metadata for `number` and its etag; `None` if no such milestone
/// exists.
pub async fn get_milestone(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
) -> Result<(Option<MilestoneMeta>, Option<String>)> {
    milestones_collection(uid)
        .get(backend, cipher, &number.to_string())
        .await
}

/// Compare-and-swap write, keyed by `milestone.number` — same
/// create-or-edit dual role as `issues::put_issue`.
pub async fn put_milestone(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    milestone: &MilestoneMeta,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    milestones_collection(uid)
        .put(backend, cipher, &milestone.number.to_string(), milestone, expected_etag)
        .await
}

/// Every milestone currently stored for this repo, newest-number-first.
/// Skips [`COUNTER_KEY`], same reasoning as `issues::list_issues_unfiltered`.
///
/// # Errors
///
/// The listing, or the first milestone that can't be read or decrypted: left
/// out, it would look like it never existed. One deleted since the listing is
/// skipped.
pub async fn list_milestones(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
) -> Result<Vec<MilestoneMeta>> {
    Ok(scan_milestones(backend, cipher, uid, Undecodable::Fail).await?.items)
}

/// [`list_milestones`] for a page or an answer that shows them: a milestone that
/// was decrypted but can't be parsed is logged and counted instead of failing
/// the rest. The caller must show the count, and anything that writes from the
/// listing must use [`list_milestones`].
///
/// # Errors
///
/// As [`list_milestones`] for anything else, a failed decrypt included: that is
/// the wrong key or tampering, not one damaged record.
pub async fn list_readable_milestones(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
) -> Result<PartialListing<MilestoneMeta>> {
    scan_milestones(backend, cipher, uid, Undecodable::Skip).await
}

async fn scan_milestones(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    undecodable: Undecodable,
) -> Result<PartialListing<MilestoneMeta>> {
    let collection = milestones_collection(uid);
    let mut names = collection.list_names(backend.as_ref()).await?;
    names.retain(|name| name != COUNTER_KEY);
    let mut milestones: PartialListing<MilestoneMeta> = read_all(
        &collection,
        names,
        backend.as_ref(),
        cipher,
        uid,
        "milestone",
        undecodable,
    )
    .await?;
    milestones
        .items
        .sort_unstable_by_key(|milestone| std::cmp::Reverse(milestone.number));
    Ok(milestones)
}
