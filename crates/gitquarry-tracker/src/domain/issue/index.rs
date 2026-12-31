//! Keeps `storage::issue_index` in step with the issues and decides when it
//! may answer instead of a scan. Never authoritative: every reader checks
//! that the index is built with no write in flight, that the issue's own
//! entry matches the issue, and that every issue the entry names still says
//! what the entry claims; anything else falls back to the scan for that
//! view and starts a rebuild in the background.
//!
//! An issue that can't be parsed doesn't stop a rebuild: the index is then
//! marked partly built and names it, every view counts it as missing, and the
//! first one that finds it readable again asks for a new rebuild. Nothing that
//! writes takes an answer from a partly built index, except the check of a new
//! kind (`super::levels`), which an issue left out has no kind to bear on.
//!
//! An object of the index that decrypts but doesn't parse asks for a rebuild
//! too, which replaces it. One that doesn't decrypt is logged as an error and
//! never deleted nor written over; the views that need it scan.
//!
//! A write that may change what the index says runs between [`begin`] and
//! [`finish`]: a pending marker goes in before the issue write and comes out
//! once every changed issue is reconciled, so a crash in between leaves the
//! index untrusted rather than wrong.

use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_index::{self as index, IndexObject, IssueLinks, MergeRequestLinks, OwnLinks};
use crate::storage::issues::{self, IssueMeta};
use crate::storage::scan::is_undecodable;
use anyhow::Result;
use futures::stream::{self, StreamExt, TryStreamExt};
use gitquarry_wire::Uid;
use gitquarry_wire::mentions::{MentionKind, mentioned_numbers};
use gitquarry_wire::without_contents;
use s3db::Cas;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a pending marker may sit before a reader treats its write as
/// abandoned and asks for a rebuild, which then removes it. Far beyond any
/// issue write, so a slow write in flight is never taken for a dead one.
const ABANDONED_AFTER: Duration = Duration::from_secs(10 * 60);

/// One rebuild costs two scans of the repo, so one that is running, or
/// that failed (writes landing during it), isn't started again for a repo
/// before this has passed, per process. A rebuild that succeeds lifts it.
const REBUILD_COOLDOWN: Duration = Duration::from_secs(60);

/// Same bound as the other CAS loops in this crate.
const RECONCILE_ATTEMPTS: u32 = 8;

/// Entry writes a rebuild keeps in flight.
const REBUILD_CONCURRENCY: usize = 16;

/// Entry reads that one view keeps in flight.
const ENTRY_READ_CONCURRENCY: usize = 16;

/// When each repo's running or last failed rebuild started in this process.
/// The lock is held only to read, insert or remove one entry.
static LAST_REBUILD: LazyLock<Mutex<HashMap<Uid, Instant>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

const LOG_TARGET: &str = "gitquarry_tracker::domain::issue::index";

/// What `issue` says about other issues, as the index records it.
pub(super) fn own_links(issue: &IssueMeta) -> OwnLinks {
    let not_itself = |numbers: &[u64]| numbers.iter().copied().filter(|n| *n != issue.number).collect();
    let mut mentions = mentioned_numbers(&issue.body, MentionKind::Issue);
    mentions.remove(&issue.number);
    OwnLinks {
        parent: issue.parent.filter(|p| *p != issue.number),
        blocks: not_itself(&issue.blocks),
        blocked_by: not_itself(&issue.blocked_by),
        mentions,
        merge_request_mentions: mentioned_numbers(&issue.body, MentionKind::MergeRequest),
    }
}

/// Marks a write that may change what the index says as started. `None`
/// when the marker couldn't be written, which [`finish`] copes with.
pub(super) async fn begin(state: &TrackerState, target: &TrackerTarget) -> Option<String> {
    match index::mark_pending(state.backend.as_ref(), &state.cipher, &target.uid).await {
        Ok(name) => Some(name),
        Err(e) => {
            tracing::warn!(target: LOG_TARGET, repo = %target.uid, error = %without_contents(&e), "writing an issue index marker failed");
            None
        }
    }
}

/// Reconciles every issue in `numbers`, then takes out the marker [`begin`]
/// put in. If any of them didn't converge the index is un-built first, so
/// the next view rebuilds it rather than waiting for an abandoned marker;
/// if even that fails the marker stays, and readers keep scanning until it
/// counts as abandoned. Never fails the write it follows, and is called
/// whether or not that write landed, since the marker has to come out
/// either way.
pub(super) async fn finish(state: &TrackerState, target: &TrackerTarget, marker: Option<String>, numbers: &[u64]) {
    let mut converged = true;
    for &number in numbers {
        match reconcile(state, &target.uid, number).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(target: LOG_TARGET, repo = %target.uid, issue = number, "issue index kept changing under its update; left for a rebuild");
                converged = false;
            }
            Err(e) => {
                tracing::warn!(target: LOG_TARGET, repo = %target.uid, issue = number, error = %without_contents(&e), "updating the issue index failed; left for a rebuild");
                converged = false;
            }
        }
    }
    let backend = state.backend.as_ref();
    let mut done = Ok(());
    if !converged {
        done = index::set_built(backend, &state.cipher, &target.uid, false).await;
    }
    if done.is_ok()
        && let Some(name) = &marker
    {
        done = index::clear_pending(backend, &target.uid, name).await;
    }
    if let Err(e) = done {
        tracing::warn!(target: LOG_TARGET, repo = %target.uid, error = %without_contents(&e), "finishing an issue index update failed; left for a rebuild");
    }
}

/// Issue and merge request numbers whose entries may need `number` added
/// or removed.
#[derive(Default)]
struct Touched {
    issues: BTreeSet<u64>,
    merge_requests: BTreeSet<u64>,
}

impl Touched {
    fn add_difference(&mut self, old: &OwnLinks, new: &OwnLinks) {
        if old.parent != new.parent {
            self.issues.extend(old.parent.iter().chain(&new.parent));
        }
        for (old, new) in [
            (&old.blocks, &new.blocks),
            (&old.blocked_by, &new.blocked_by),
            (&old.mentions, &new.mentions),
        ] {
            self.issues.extend(old.symmetric_difference(new));
        }
        self.merge_requests.extend(
            old.merge_request_mentions
                .symmetric_difference(&new.merge_request_mentions),
        );
    }
}

fn set_member(set: &mut BTreeSet<u64>, member: u64, present: bool) -> bool {
    if present {
        set.insert(member)
    } else {
        set.remove(&member)
    }
}

/// Makes `links` (the entry of issue `target`) say about `number` exactly
/// what `own` (`number`'s facts) says; whether anything changed.
fn apply(links: &mut IssueLinks, target: u64, number: u64, own: &OwnLinks) -> bool {
    let mut changed = set_member(&mut links.children, number, own.parent == Some(target));
    changed |= set_member(&mut links.listed_in_blocks, number, own.blocks.contains(&target));
    changed |= set_member(
        &mut links.listed_in_blocked_by,
        number,
        own.blocked_by.contains(&target),
    );
    changed |= set_member(&mut links.mentioned_by, number, own.mentions.contains(&target));
    changed
}

/// Brings the index in line with what issue `number` says now: every entry
/// its old or new facts name gets `number` added or removed, then its own
/// entry records the new facts under a CAS on the etag read at the start.
/// Each attempt re-reads the issue and keeps every entry an earlier attempt
/// touched, so two writers reconciling the same issue from different reads
/// end with the facts of the last issue write, whichever finishes first.
/// `false` if it gave up after [`RECONCILE_ATTEMPTS`].
async fn reconcile(state: &TrackerState, uid: &Uid, number: u64) -> Result<bool> {
    let backend = state.backend.as_ref();
    let cipher = state.cipher.as_ref();
    let mut touched = Touched::default();
    for attempt in 1..=RECONCILE_ATTEMPTS {
        let (issue, _etag) = issues::get_issue_unfiltered(backend, cipher, uid, number).await?;
        let now = issue.as_ref().map(own_links).unwrap_or_default();
        let (mut entry, etag) = index::get_issue_links(backend, cipher, uid, number).await?;
        touched.add_difference(&entry.own, &now);
        touched.issues.remove(&number);
        for &other in &touched.issues {
            index::update_issue_links(backend, cipher, uid, other, |links| apply(links, other, number, &now)).await?;
        }
        for &other in &touched.merge_requests {
            let present = now.merge_request_mentions.contains(&other);
            index::update_merge_request_links(backend, cipher, uid, other, |links| {
                set_member(&mut links.mentioned_by, number, present)
            })
            .await?;
        }
        if entry.own != now {
            entry.own.clone_from(&now);
            if index::put_issue_links(backend, cipher, uid, number, &entry, etag.as_deref()).await? == Cas::Conflict {
                crate::storage::cas_retry_backoff(attempt).await;
                continue;
            }
        }
        let (after, _etag) = issues::get_issue_unfiltered(backend, cipher, uid, number).await?;
        if after.as_ref().map(own_links).unwrap_or_default() == now {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `None` unless the index can answer for the repo now, asking for a rebuild
/// when it can't and a scan alone won't fix that (never built, or a marker
/// abandoned by a write that died). Otherwise the damaged issues it says
/// nothing about, usually none; an answer that leaves them out must say so. A
/// read error counts as untrusted: the index never fails a view on its own.
pub(super) async fn trusted(state: &TrackerState, target: &TrackerTarget) -> Option<BTreeSet<u64>> {
    let index_state = match index::read_state(state.backend.as_ref(), &target.uid).await {
        Ok(index_state) => index_state,
        Err(e) => {
            tracing::warn!(target: LOG_TARGET, repo = %target.uid, error = %without_contents(&e), "reading the issue index state failed; scanning");
            return None;
        }
    };
    if index_state.trusted() {
        return if index_state.partly {
            still_unread(state, target).await
        } else {
            Some(BTreeSet::new())
        };
    }
    let abandoned = index::now_millis().saturating_sub(ABANDONED_AFTER.as_millis());
    if !index_state.built || index_state.pending.iter().any(|write| write.started_ms < abandoned) {
        rebuild_in_background(state, target);
    }
    None
}

/// The issues a partly built index leaves out, if none of them can be parsed
/// yet. One that can was repaired by something that doesn't keep the index, so
/// the entries of whatever it names are wrong.
async fn still_unread(state: &TrackerState, target: &TrackerTarget) -> Option<BTreeSet<u64>> {
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    let read = async {
        let Some(unread) = index::unread_issues(backend, cipher, &target.uid).await? else {
            return Ok(None);
        };
        let numbers: Vec<u64> = unread.iter().copied().collect();
        let now = issues::get_readable_issues_unfiltered(backend, cipher, &target.uid, &numbers).await?;
        anyhow::Ok(Some((unread, now.unreadable)))
    };
    match read.await {
        Ok(Some((unread, now))) if unread == now => Some(unread),
        Ok(Some(_)) => {
            stale(state, target);
            None
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(target: LOG_TARGET, repo = %target.uid, error = %without_contents(&e), "checking the issues left out of the issue index failed; scanning");
            unread_object(state, target, IndexObject::PartlyBuilt, &e).await;
            None
        }
    }
}

/// `issue`'s entry, if the index is trusted and the entry agrees with the
/// issue; otherwise `None`, with a rebuild requested when the entry is what
/// disagrees. The numbers beside it are [`trusted`]'s.
pub(super) async fn issue_links(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: &IssueMeta,
) -> Option<(IssueLinks, BTreeSet<u64>)> {
    let unread = trusted(state, target).await?;
    Some((entry(state, target, issue.number, own_links(issue)).await?, unread))
}

/// The entries of `issues`, in their order, for a caller that [`issue_links`]
/// has just answered; `None` as it does, if any of them can't be used.
pub(super) async fn entries(
    state: &TrackerState,
    target: &TrackerTarget,
    issues: &[&IssueMeta],
) -> Option<Vec<IssueLinks>> {
    let facts: Vec<(u64, OwnLinks)> = issues.iter().map(|issue| (issue.number, own_links(issue))).collect();
    let found: Vec<Option<IssueLinks>> = stream::iter(facts)
        .map(|(number, own)| entry(state, target, number, own))
        .buffered(ENTRY_READ_CONCURRENCY)
        .collect()
        .await;
    found.into_iter().collect()
}

/// `number`'s entry, if it was built from `own`, what the issue says now.
async fn entry(state: &TrackerState, target: &TrackerTarget, number: u64, own: OwnLinks) -> Option<IssueLinks> {
    match index::get_issue_links(state.backend.as_ref(), &state.cipher, &target.uid, number).await {
        Ok((links, _etag)) if links.own == own => Some(links),
        Ok(_) => {
            stale(state, target);
            None
        }
        Err(e) => {
            tracing::warn!(target: LOG_TARGET, repo = %target.uid, issue = number, error = %without_contents(&e), "reading the issue index failed; scanning");
            unread_object(state, target, IndexObject::IssueLinks(number), &e).await;
            None
        }
    }
}

/// Merge request `number`'s entry, if the index is trusted, and
/// [`trusted`]'s numbers.
pub(super) async fn merge_request_links(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Option<(MergeRequestLinks, BTreeSet<u64>)> {
    let unread = trusted(state, target).await?;
    match index::get_merge_request_links(state.backend.as_ref(), &state.cipher, &target.uid, number).await {
        Ok(links) => Some((links, unread)),
        Err(e) => {
            tracing::warn!(target: LOG_TARGET, repo = %target.uid, merge_request = number, error = %without_contents(&e), "reading the issue index failed; scanning");
            unread_object(state, target, IndexObject::MergeRequestLinks(number), &e).await;
            None
        }
    }
}

/// Called by a reader that `e` kept from reading `object`. One that doesn't
/// parse asks for a rebuild, without which every view that needs it would scan
/// for good. Nothing else does: a rebuild takes the whole index down while it
/// runs, and mends neither a failing bucket nor what doesn't decrypt.
async fn unread_object(state: &TrackerState, target: &TrackerTarget, object: IndexObject, e: &anyhow::Error) {
    if is_undecodable(e) {
        rebuild_in_background(state, target);
    } else if let Err(e) = may_replace(state, &target.uid, object).await {
        tracing::warn!(target: LOG_TARGET, repo = %target.uid, ?object, error = %without_contents(&e), "checking an object of the issue index failed");
    }
}

/// Called by a reader that found the index saying something the issues
/// don't: the view falls back to the scan, and the index is rebuilt.
pub(super) fn stale(state: &TrackerState, target: &TrackerTarget) {
    tracing::info!(target: LOG_TARGET, repo = %target.uid, "issue index disagrees with the issues; rebuilding it");
    rebuild_in_background(state, target);
}

fn rebuild_in_background(state: &TrackerState, target: &TrackerTarget) {
    {
        let mut last = LAST_REBUILD.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if last
            .get(&target.uid)
            .is_some_and(|started| now.duration_since(*started) < REBUILD_COOLDOWN)
        {
            return;
        }
        last.insert(target.uid.clone(), now);
    }
    let state = state.clone();
    let target = target.clone();
    tokio::spawn(async move {
        match rebuild(&state, &target.uid).await {
            Ok(true) => {
                LAST_REBUILD
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&target.uid);
                tracing::info!(target: LOG_TARGET, repo = %target.uid, "issue index rebuilt");
            }
            Ok(false) => {
                tracing::info!(target: LOG_TARGET, repo = %target.uid, "issues changed during the issue index rebuild; it stays unbuilt until the next one");
            }
            Err(e) => {
                tracing::warn!(target: LOG_TARGET, repo = %target.uid, error = %without_contents(&e), "rebuilding the issue index failed");
            }
        }
    });
}

/// Every entry as the issues in `all` imply them.
fn derive(all: &BTreeMap<u64, OwnLinks>) -> (BTreeMap<u64, IssueLinks>, BTreeMap<u64, MergeRequestLinks>) {
    let mut issues: BTreeMap<u64, IssueLinks> = BTreeMap::new();
    let mut merge_requests: BTreeMap<u64, MergeRequestLinks> = BTreeMap::new();
    for (&number, own) in all {
        if !own.is_empty() {
            issues.entry(number).or_default().own = own.clone();
        }
        if let Some(parent) = own.parent {
            issues.entry(parent).or_default().children.insert(number);
        }
        for &other in &own.blocks {
            issues.entry(other).or_default().listed_in_blocks.insert(number);
        }
        for &other in &own.blocked_by {
            issues.entry(other).or_default().listed_in_blocked_by.insert(number);
        }
        for &other in &own.mentions {
            issues.entry(other).or_default().mentioned_by.insert(number);
        }
        for &other in &own.merge_request_mentions {
            merge_requests.entry(other).or_default().mentioned_by.insert(number);
        }
    }
    (issues, merge_requests)
}

/// What every issue says, and the ones that can't be parsed to say it.
#[derive(PartialEq)]
struct Facts {
    by_issue: BTreeMap<u64, OwnLinks>,
    unread: BTreeSet<u64>,
}

async fn scan_facts(state: &TrackerState, uid: &Uid) -> Result<Facts> {
    let found = issues::scan_readable_issues_unfiltered(&state.backend, &state.cipher, uid).await?;
    Ok(Facts {
        by_issue: found
            .issues
            .iter()
            .map(|issue| (issue.number, own_links(issue)))
            .collect(),
        unread: found.unreadable,
    })
}

/// What a rebuild does about `object`, which `e` kept it from writing: `true`
/// to write again, now that one that didn't parse is gone, `false` to go on
/// without it. One that doesn't decrypt is left as it is, and the index can
/// still be trusted, since whoever needs that entry fails to read it and scans.
///
/// # Errors
///
/// `e`, when the object isn't what is wrong.
async fn make_way(state: &TrackerState, uid: &Uid, object: IndexObject, e: anyhow::Error) -> Result<bool> {
    if is_undecodable(&e) {
        index::delete(state.backend.as_ref(), uid, object).await?;
        return Ok(true);
    }
    if may_replace(state, uid, object).await? {
        return Err(e);
    }
    Ok(false)
}

/// Whether `object` decrypts, logging that it stays when it doesn't.
async fn may_replace(state: &TrackerState, uid: &Uid, object: IndexObject) -> Result<bool> {
    let decrypts = index::decrypts(state.backend.as_ref(), &state.cipher, uid, object).await?;
    if !decrypts {
        tracing::error!(target: LOG_TARGET, repo = %uid, ?object, "an object of the issue index doesn't decrypt; left in place");
    }
    Ok(decrypts)
}

async fn rewrite_issue_links(state: &TrackerState, uid: &Uid, number: u64, wanted: IssueLinks) -> Result<()> {
    let write = || {
        index::update_issue_links(state.backend.as_ref(), &state.cipher, uid, number, |links| {
            let changed = *links != wanted;
            links.clone_from(&wanted);
            changed
        })
    };
    if let Err(e) = write().await
        && make_way(state, uid, IndexObject::IssueLinks(number), e).await?
    {
        write().await?;
    }
    Ok(())
}

async fn rewrite_merge_request_links(
    state: &TrackerState,
    uid: &Uid,
    number: u64,
    wanted: MergeRequestLinks,
) -> Result<()> {
    let write = || {
        index::update_merge_request_links(state.backend.as_ref(), &state.cipher, uid, number, |links| {
            let changed = *links != wanted;
            links.clone_from(&wanted);
            changed
        })
    };
    if let Err(e) = write().await
        && make_way(state, uid, IndexObject::MergeRequestLinks(number), e).await?
    {
        write().await?;
    }
    Ok(())
}

/// Rewrites every entry from a scan and marks the index built, unless an
/// issue's facts changed between that scan and a second one taken after
/// every entry was written: a write landing in that window may have been
/// overwritten by the rebuild, so the index is left unbuilt for the next
/// attempt rather than trusted. Removes pending markers abandoned since
/// before it started, since its scan has seen whatever their writes did.
/// `Ok(false)` when it left the index unbuilt.
async fn rebuild(state: &TrackerState, uid: &Uid) -> Result<bool> {
    let backend = state.backend.as_ref();
    let cipher = state.cipher.as_ref();
    let started = index::now_millis();
    index::set_built(backend, cipher, uid, false).await?;
    let facts = scan_facts(state, uid).await?;
    let (issue_entries, merge_request_entries) = derive(&facts.by_issue);

    let keep_issues: BTreeSet<u64> = issue_entries.keys().copied().collect();
    let keep_merge_requests: BTreeSet<u64> = merge_request_entries.keys().copied().collect();
    stream::iter(issue_entries)
        .map(|(number, wanted)| rewrite_issue_links(state, uid, number, wanted))
        .buffer_unordered(REBUILD_CONCURRENCY)
        .try_collect::<()>()
        .await?;
    stream::iter(merge_request_entries)
        .map(|(number, wanted)| rewrite_merge_request_links(state, uid, number, wanted))
        .buffer_unordered(REBUILD_CONCURRENCY)
        .try_collect::<()>()
        .await?;
    for number in index::issue_link_numbers(backend, uid).await? {
        let object = IndexObject::IssueLinks(number);
        if !keep_issues.contains(&number) && may_replace(state, uid, object).await? {
            index::delete(backend, uid, object).await?;
        }
    }
    for number in index::merge_request_link_numbers(backend, uid).await? {
        let object = IndexObject::MergeRequestLinks(number);
        if !keep_merge_requests.contains(&number) && may_replace(state, uid, object).await? {
            index::delete(backend, uid, object).await?;
        }
    }

    if scan_facts(state, uid).await? != facts {
        return Ok(false);
    }
    let abandoned = started.saturating_sub(ABANDONED_AFTER.as_millis());
    for write in index::read_state(backend, uid).await?.pending {
        if write.started_ms < abandoned {
            index::clear_pending(backend, uid, &write.name).await?;
        }
    }
    if facts.unread.is_empty() {
        index::set_built(backend, cipher, uid, true).await?;
    } else if index::set_partly_built(backend, cipher, uid, &facts.unread).await? == Cas::Conflict {
        index::set_built(backend, cipher, uid, false).await?;
        return Ok(false);
    }
    Ok(true)
}
