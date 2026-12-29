//! Merge request metadata — an `s3db` [`Collection`] scoped per repo uid, not
//! [`super::remote::Remote`]: `CLAUDE.md`'s storage convention reserves
//! `Remote` for git repo data (packs/manifest), LFS objects, and release
//! files; a merge request is metadata like `RepoConfig`, so it follows the
//! `s3db` convention instead. It can't use `#[derive(Entity)]` though —
//! that macro's `#[entity(collection = "...")]` needs a compile-time string
//! literal, and this collection's prefix has to include the *target* repo's
//! uid at runtime (see `RepoConfig`'s own doc comment on this exact
//! limitation) — so it's built directly with `Collection::new_owned`,
//! the same escape hatch `storage::settings::owner_index`/`visible_index`
//! and `auth::access::repo_permission_index` already use for other
//! runtime-prefixed, per-repo-uid collections.
//!
//! A cross-fork MR still lives on the *target* repo, never the fork it
//! proposes merging from — same as a GitHub MR belongs to the upstream repo.

use super::thread::{TailLimit, ThreadTail};
use super::uid::Uid;
use super::undecodable::Undecodable;
use super::{Backend, Cas, REPOS_PREFIX};
use crate::crypto::Cipher;
use anyhow::{Result, bail};
use gitquarry_wire::{MrList, PartialListing};
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::warn;

/// [`MrStatus`], [`MergeRequestMeta`], [`MrComment`] and friends live in
/// `gitquarry-wire`, the crate for types more than one crate needs to
/// agree on byte-for-byte. Re-exported here so existing call sites
/// (`storage::merge_requests::MergeRequestMeta`, ...) don't need to change.
pub use gitquarry_wire::{
    CommentAnchor, DiffSide, MergeRequestMeta, MergeStrategy, MrComment, MrReview, MrStatus, ReviewVerdict,
};

#[derive(Debug, Default, Serialize, Deserialize)]
struct MrCounter {
    #[serde(default)]
    next: u64,
}

/// Reserved key in every repo's merges collection, never a valid MR number
/// (numbers start at 1) — holds the [`MrCounter`] that mints them.
const COUNTER_KEY: &str = "_counter";

/// How many CAS-conflict retries [`next_mr_number`] attempts before giving
/// up — same bound `Collection::write_object_for_restore` uses internally
/// for its own CAS-with-reread loop.
const COUNTER_MAX_RETRIES: u32 = 8;

/// How many numbers [`create_merge_request`] tries. The second is past every
/// one taken when it was minted, so more than that needs a restore writing
/// merge requests meanwhile.
const CREATE_ATTEMPTS: u32 = 3;

pub fn merges_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/merges")).without_history()
}

/// Mints the next sequential MR number for this repo: a CAS get/increment/
/// put retry loop against [`COUNTER_KEY`]. `s3db` has no counter/sequence
/// primitive of its own — nothing in this codebase needed one before (the
/// audit log's keys are timestamp+random specifically to avoid needing a
/// counter, see `storage::audit`'s own doc comment).
pub async fn next_mr_number(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<u64> {
    mint(backend, cipher, uid, 1).await
}

/// [`next_mr_number`], but not below `at_least`.
async fn mint(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, at_least: u64) -> Result<u64> {
    let collection = merges_collection(uid);
    for attempt in 1..=COUNTER_MAX_RETRIES {
        let (counter, etag) = collection.get::<MrCounter>(backend, cipher, COUNTER_KEY).await?;
        let number = counter.map_or(at_least, |c| c.next.max(at_least));
        let updated = MrCounter { next: number + 1 };
        match collection
            .put(backend, cipher, COUNTER_KEY, &updated, etag.as_deref())
            .await?
        {
            Cas::Ok => return Ok(number),
            Cas::Conflict if attempt < COUNTER_MAX_RETRIES => {
                super::cas_retry_backoff(attempt).await;
                continue;
            }
            Cas::Conflict => break,
        }
    }
    bail!("too many CAS conflicts minting an MR number (giving up after {COUNTER_MAX_RETRIES} attempts)")
}

/// The highest number an MR of this repo has, or had if only its thread is
/// left; `0` for none.
async fn highest_mr_number(backend: &dyn Backend, uid: &Uid) -> Result<u64> {
    let names = merges_collection(uid).list_names(backend).await?;
    let taken = names.iter().filter_map(|name| name.split('/').next()?.parse().ok());
    Ok(taken.max().unwrap_or(0))
}

/// Stores `mr` as a new MR and gives it its number, whatever it came with.
///
/// A counter behind the numbers taken, as a restore of an earlier release left
/// it, is moved past them all: no MR is replaced and no number given twice.
///
/// # Errors
///
/// The bucket failed, or every number tried was taken; no MR was created in
/// the latter case.
pub async fn create_merge_request(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mr: &mut MergeRequestMeta,
) -> Result<()> {
    mr.number = next_mr_number(backend, cipher, uid).await?;
    for _ in 0..CREATE_ATTEMPTS {
        if put_merge_request(backend, cipher, uid, mr, None).await? == Cas::Ok {
            return Ok(());
        }
        warn!(repo = %uid, number = mr.number, "merge request number already taken; moving the counter past them all");
        let highest = highest_mr_number(backend, uid).await?;
        mr.number = mint(backend, cipher, uid, highest + 1).await?;
    }
    bail!("MR number collision: {CREATE_ATTEMPTS} numbers in a row were already taken")
}

/// Current metadata for `number` and its etag; `None` if no such MR exists.
pub async fn get_merge_request(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
) -> Result<(Option<MergeRequestMeta>, Option<String>)> {
    merges_collection(uid).get(backend, cipher, &number.to_string()).await
}

/// Compare-and-swap write, keyed by `mr.number`. `expected_etag = None`
/// both creates (a [`Cas::Conflict`] then means the number is taken, see
/// [`create_merge_request`]) and lets a caller CAS an edit of an existing MR (status transitions).
pub async fn put_merge_request(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mr: &MergeRequestMeta,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    merges_collection(uid)
        .put(backend, cipher, &mr.number.to_string(), mr, expected_etag)
        .await
}

/// Every MR currently stored for this repo, newest-number-first. Skips
/// [`COUNTER_KEY`] and every nested name (an MR's own `<n>/comments/…` and
/// `<n>/reviews/…` threads, which `list_names` walks into) explicitly rather
/// than relying on them failing to parse as a [`MergeRequestMeta`]: every
/// field here defaults, so each would parse — to a bogus all-defaults MR #0.
///
/// # Errors
///
/// The listing, or the first MR that can't be read or decrypted: left
/// out, it would look like it never existed. One deleted since the listing is
/// skipped.
pub async fn list_merge_requests(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
) -> Result<Vec<MergeRequestMeta>> {
    Ok(scan_merge_requests(backend, cipher, uid, Undecodable::Fail)
        .await?
        .items)
}

/// [`list_merge_requests`] for a page or an answer that shows them: an MR
/// that was decrypted but can't be parsed is logged and counted instead of
/// failing the rest. The caller must show the count, and anything that writes
/// from the listing must use [`list_merge_requests`].
///
/// # Errors
///
/// As [`list_merge_requests`] for anything else, a failed decrypt included:
/// that is the wrong key or tampering, not one damaged MR.
pub async fn list_readable_merge_requests(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
) -> Result<PartialListing<MergeRequestMeta>> {
    scan_merge_requests(backend, cipher, uid, Undecodable::Skip).await
}

/// The newest MRs, of those numbered below `before` when given, that fit in
/// [`MrList::MAX_ENTRIES`] and [`MrList::MAX_BYTES`]. The rest isn't read.
///
/// Following [`MrList::next_before`] goes through all of them once.
///
/// # Errors
///
/// As [`list_readable_merge_requests`].
pub async fn list_newest_merge_requests(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    before: Option<u64>,
) -> Result<MrList> {
    let collection = merges_collection(uid);
    let mut names = merge_request_names(&collection, backend).await?;
    let number = |name: &str| name.parse::<u64>().ok();
    if let Some(before) = before {
        names.retain(|name| number(name).is_some_and(|number| number < before));
    }
    // The bucket sorts them as text, 1000 before 999.
    names.sort_by_cached_key(|name| std::cmp::Reverse(number(name)));
    let numbers: Vec<Option<u64>> = names.iter().map(|name| number(name)).collect();
    let limit = TailLimit {
        entries: MrList::MAX_ENTRIES,
        bytes: MrList::MAX_BYTES,
    };
    let ThreadTail {
        items,
        unreadable,
        omitted,
    } = super::thread::read_within(&collection, names, backend, cipher, limit).await?;
    // Not the last of `items`, after which there may be damaged ones.
    let next_before = match omitted {
        0 => None,
        _ => numbers[..numbers.len() - omitted].last().copied().flatten(),
    };
    Ok(MrList {
        items,
        unreadable,
        omitted,
        next_before,
    })
}

/// The names in `collection` that are an MR's.
async fn merge_request_names(collection: &Collection, backend: &dyn Backend) -> Result<Vec<String>> {
    let mut names = collection.list_names(backend).await?;
    names.retain(|name| name != COUNTER_KEY && !name.contains('/'));
    Ok(names)
}

async fn scan_merge_requests(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    undecodable: Undecodable,
) -> Result<PartialListing<MergeRequestMeta>> {
    let collection = merges_collection(uid);
    let names = merge_request_names(&collection, backend.as_ref()).await?;
    read_merge_requests(&collection, names, backend.as_ref(), cipher, undecodable).await
}

/// The MRs of `numbers`, newest first, as [`list_readable_merge_requests`]
/// answers them; one that doesn't exist is left out.
///
/// # Errors
///
/// As [`list_readable_merge_requests`].
pub async fn get_readable_merge_requests(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    numbers: impl Iterator<Item = u64>,
) -> Result<PartialListing<MergeRequestMeta>> {
    let names = numbers.map(|number| number.to_string()).collect();
    read_merge_requests(&merges_collection(uid), names, backend, cipher, Undecodable::Skip).await
}

async fn read_merge_requests(
    collection: &Collection,
    names: Vec<String>,
    backend: &dyn Backend,
    cipher: &Cipher,
    undecodable: Undecodable,
) -> Result<PartialListing<MergeRequestMeta>> {
    let found = super::thread::scan(collection, names, "merge request", backend, cipher, undecodable).await?;
    let mut items: Vec<MergeRequestMeta> = found.items.into_iter().map(|(_name, mr)| mr).collect();
    items.sort_unstable_by_key(|mr| std::cmp::Reverse(mr.number));
    Ok(PartialListing {
        items,
        unreadable: found.unreadable,
    })
}

fn mr_comments_collection(uid: &Uid, number: u64) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/merges/{number}/comments")).without_history()
}

fn mr_reviews_collection(uid: &Uid, number: u64) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/merges/{number}/reviews")).without_history()
}

/// Appends one review to `number`'s review thread. Reviews are never
/// edited in place — a reviewer changing their mind submits another one,
/// and only their latest counts (`domain::merge_request::review_summary`).
pub async fn add_mr_review(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    review: &MrReview,
) -> Result<()> {
    let collection = mr_reviews_collection(uid, number);
    super::thread::append_to_thread(&collection, backend, cipher, review, "review").await?;
    Ok(())
}

/// Every review on `number`, oldest first.
pub async fn list_mr_reviews(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<Vec<MrReview>> {
    Ok(
        super::thread::list_thread(mr_reviews_collection(uid, number), backend.as_ref(), cipher)
            .await?
            .into_iter()
            .map(|(_key, review)| review)
            .collect(),
    )
}

/// [`list_mr_reviews`] to show them, see [`super::thread::list_readable_thread`].
///
/// # Errors
///
/// As [`super::thread::list_readable_thread`].
pub async fn list_readable_mr_reviews(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<PartialListing<(String, MrReview)>> {
    super::thread::list_readable_thread(mr_reviews_collection(uid, number), backend.as_ref(), cipher).await
}

/// Goes through the reviews on `number` without holding them, see
/// [`super::thread::visit_readable_thread`].
///
/// # Errors
///
/// As [`super::thread::visit_readable_thread`].
pub async fn visit_readable_mr_reviews(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    visit: impl FnMut(String, MrReview),
) -> Result<usize> {
    super::thread::visit_readable_thread(mr_reviews_collection(uid, number), backend, cipher, visit).await
}

/// The newest reviews on `number` that fit in `limit`, see
/// [`super::thread::list_newest_readable`].
///
/// # Errors
///
/// As [`super::thread::list_newest_readable`].
pub async fn list_newest_mr_reviews(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    limit: TailLimit,
) -> Result<ThreadTail<MrReview>> {
    super::thread::list_newest_readable(mr_reviews_collection(uid, number), backend, cipher, limit).await
}

/// Appends one comment to `number`'s thread. `Err` only on a genuine
/// backend/serialization failure or the astronomically unlikely nanos+random
/// key collision — never a routine [`Cas::Conflict`], since every key is
/// unique by construction. Gives the comment's key back.
pub async fn add_mr_comment(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    comment: &MrComment,
) -> Result<String> {
    let collection = mr_comments_collection(uid, number);
    super::thread::append_to_thread(&collection, backend, cipher, comment, "comment").await
}

/// Every comment on `number`, oldest first (chronological — see
/// `storage::thread::list_thread`'s own doc comment on why sorted names
/// already are).
pub async fn list_mr_comments(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<Vec<MrComment>> {
    Ok(list_mr_comments_with_keys(backend, cipher, uid, number)
        .await?
        .into_iter()
        .map(|(_key, comment)| comment)
        .collect())
}

/// Same as [`list_mr_comments`], but keeps each comment's own storage key —
/// see `storage::thread::list_thread`'s own doc comment on why Track B's
/// MR sync needs one.
pub async fn list_mr_comments_with_keys(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<Vec<(String, MrComment)>> {
    super::thread::list_thread(mr_comments_collection(uid, number), backend.as_ref(), cipher).await
}

/// [`list_mr_comments_with_keys`] to show them, see
/// [`super::thread::list_readable_thread`].
///
/// # Errors
///
/// As [`super::thread::list_readable_thread`].
pub async fn list_readable_mr_comments_with_keys(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<PartialListing<(String, MrComment)>> {
    super::thread::list_readable_thread(mr_comments_collection(uid, number), backend.as_ref(), cipher).await
}

/// [`visit_readable_mr_reviews`] for the comments.
///
/// # Errors
///
/// As [`super::thread::visit_readable_thread`].
pub async fn visit_readable_mr_comments(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    visit: impl FnMut(String, MrComment),
) -> Result<usize> {
    super::thread::visit_readable_thread(mr_comments_collection(uid, number), backend, cipher, visit).await
}

/// [`list_newest_mr_reviews`] for the comments.
///
/// # Errors
///
/// As [`super::thread::list_newest_readable`].
pub async fn list_newest_mr_comments(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    limit: TailLimit,
) -> Result<ThreadTail<MrComment>> {
    super::thread::list_newest_readable(mr_comments_collection(uid, number), backend, cipher, limit).await
}

pub async fn get_mr_comment(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    comment_id: &str,
) -> Result<(Option<MrComment>, Option<String>)> {
    mr_comments_collection(uid, number)
        .get(backend, cipher, comment_id)
        .await
}

pub async fn put_mr_comment(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    comment_id: &str,
    comment: &MrComment,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    mr_comments_collection(uid, number)
        .put(backend, cipher, comment_id, comment, expected_etag)
        .await
}

/// Soft-delete: s3db keeps an archived copy.
///
/// # Errors
///
/// The comment is still there, or whether it is couldn't be told.
pub async fn delete_mr_comment(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    comment_id: &str,
) -> Result<()> {
    mr_comments_collection(uid, number)
        .delete(backend, cipher, comment_id)
        .await?;
    Ok(())
}
