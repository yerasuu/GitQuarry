//! Issue/board/milestone storage — same `s3db::Collection` convention
//! `gitquarry_core::storage::pull_requests` uses (per-repo-uid-scoped
//! metadata, `Collection::new_owned` rather than `#[derive(Entity)]`, which
//! needs a compile-time-literal collection name).

pub mod board;
pub mod issue_entries;
pub mod issue_events;
pub mod issue_index;
pub mod issue_links;
pub mod issue_marks;
pub mod issue_questions;
pub mod issue_subscribers;
pub mod issue_time;
pub mod issues;
pub mod milestones;
pub(crate) mod scan;
pub mod thread;

use anyhow::{Result, ensure};
use gitquarry_wire::Uid;
use s3db::{Backend, Collection};
use s3db_crypto::Cipher;

/// Byte-identical to `gitquarry_core::storage::REPOS_PREFIX` — a fixed
/// literal, never going to drift, not worth a shared crate for one string
/// (`docs/tracker-binary-split-concept.md`'s own reasoning).
pub const REPOS_PREFIX: &str = "repos";

/// The highest issue number that something kept apart from its issue is on,
/// whether or not the issue is still there; `0` for none.
async fn highest_with_entries(backend: &dyn Backend, uid: &Uid) -> Result<u64> {
    let asked = issue_questions::list_keys(backend, uid).await?;
    let logged = issue_time::list_keys(backend, uid).await?;
    let numbers = asked.iter().chain(&logged).map(|key| key.issue);
    Ok(numbers.max().unwrap_or(0))
}

/// Gets in flight at once when a listing reads one object per name. A repo
/// with thousands of issues would otherwise open thousands of requests to
/// the bucket from a single page view.
const READ_CONCURRENCY: usize = 32;

/// How many numbers a create tries. The second is past every one taken when it
/// was minted, so more than that needs a restore writing entries meanwhile.
const CREATE_ATTEMPTS: u32 = 3;

/// The highest number an entry of `collection` has, or had if only its thread
/// is left; `0` for none.
async fn highest_number(collection: &Collection, backend: &dyn Backend) -> Result<u64> {
    let names = collection.list_names(backend).await?;
    let taken = names.iter().filter_map(|name| name.split('/').next()?.parse().ok());
    Ok(taken.max().unwrap_or(0))
}

/// Refuses to store `what` while a release that knows nothing of it can still
/// open the bucket. Core has to raise the floor before asking for it.
async fn require_reader_floor(backend: &dyn Backend, cipher: &Cipher, needed: u32, what: &str) -> Result<()> {
    let floor = gitquarry_config::reader_floor(backend, cipher).await?;
    ensure!(
        floor >= needed,
        "refusing to store a {what}: the bucket's reader floor is {floor} and has to be {needed} first"
    );
    Ok(())
}

/// Deletes `key` without the archive and tombstone `Collection::delete` leaves.
async fn hard_delete(backend: &dyn Backend, key: &str) -> Result<()> {
    ensure!(
        backend.delete(key).await?.confirmed == 1,
        "the bucket still has {key} after a delete it accepted"
    );
    Ok(())
}

/// Duplicated from `gitquarry_core::storage::cas_retry_backoff` — same
/// "cheap to duplicate a few lines" reasoning as [`thread`].
pub async fn cas_retry_backoff(attempt: u32) {
    use std::time::Duration;
    const BASE: Duration = Duration::from_millis(15);
    const MAX: Duration = Duration::from_millis(400);
    let backoff = BASE.saturating_mul(1u32 << attempt.min(6)).min(MAX);
    let jitter = Duration::from_millis(rand::random::<u64>() % 15);
    tokio::time::sleep(backoff + jitter).await;
}
