//! Keeps a restore from publishing an issue that is confidential now: an older
//! backup may hold it from when it was public, or hold another issue under its
//! number. Who may read it stays as it is, whatever else goes back. If the live
//! bucket has no such issue, as after a purge, the replica's copy counts as the live
//! one: a snapshot may be older than the mark that the replica still has.
//!
//! The issues of a repo go back before anything else that tells of them, all at
//! once: their comments, events, questions and logged time are as visible as the issue, so
//! one restored sooner, or whose issue then failed, could be read by anybody.
//! Nor can a milestone go back with totals that count an issue which is
//! confidential now, as they are answered to anybody.
//!
//! What another public issue says of it (a dependency, a mention, an event) goes
//! back as it was: `gitquarry-tracker` leaves that out of every answer to whoever
//! may not see the issue it names.
//!
//! `gitquarry-tracker` keeps an index of what the issues of a repo say of each other,
//! which no backup carries. It is marked as behind, and the tracker builds it again.
//!
//! Records are patched as the map they are stored as, so that a field this crate
//! knows nothing of survives.

use crate::backup::floored;
use crate::backup::never_back::Sealed;
use crate::backup::pager::KeyPages;
use crate::backup::replica::DEFAULT_CONCURRENCY;
use crate::backup::restore_repo::overwrite;
use crate::crypto::{Cipher, CompressionStrategy};
use crate::migrations::{self, CONFIDENTIAL_READER_FLOOR, ISSUE_READER_FLOOR};
use crate::storage::entities::{RepoConfig, WorkflowState};
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, REPOS_PREFIX, get_json, put_json};
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use gitquarry_wire::time::unix_millis;
use gitquarry_wire::tracker::{CLOSED_STATE_ID, OPEN_STATE_ID};
use gitquarry_wire::without_contents;
use s3db::Entity;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::OnceCell;

/// An issue that a restore didn't simply write back. What its outcome says of the
/// live one, or of now, is of the replica's copy if the live bucket has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredIssue {
    pub repo: Uid,
    pub number: u64,
    pub outcome: IssueOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueOutcome {
    /// Public in the backup and confidential now: restored as confidential, for
    /// those who may read it now.
    KeptConfidential,
    /// The backup has another issue under the number of one that is confidential
    /// now: restored as confidential, and only for those who see every one, as
    /// what is left of both is read together.
    OtherIssue,
    /// The live one can't be read and may be confidential: restored as
    /// confidential, and only for those who see every one.
    LiveUnreadable,
    /// The backup's one can't be parsed, and the live one is or may be
    /// confidential: not restored.
    BackupUnreadable,
    /// The backup has comments, events, questions or time of the issue but not the issue
    /// itself, so nothing says whether they were confidential. The live one is
    /// public, so they weren't restored.
    ThreadLeftOut,
}

/// The fields of an issue of `gitquarry-tracker` that this module goes by.
#[derive(Deserialize)]
struct Known {
    number: u64,
    #[serde(default)]
    state: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    author_uid: Option<Uid>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    milestone: Option<u64>,
    #[serde(default)]
    confidential: bool,
}

struct Issue {
    raw: Map<String, Value>,
    known: Known,
}

/// What decides who may read a confidential issue, besides its mark.
const READERS: [&str; 3] = ["readers", "assignees", "assignee_uids"];

impl Issue {
    /// `None` for anything but an intact issue with that `number`.
    fn decode(number: u64, plain: &[u8]) -> Option<Self> {
        let raw = decode_map(plain)?;
        let known = Known::deserialize(&Value::Object(raw.clone())).ok()?;
        let is_text = |field: &str| raw.get(field).is_none_or(Value::is_string);
        (known.number == number && is_text("title") && is_text("body")).then_some(Issue { raw, known })
    }

    /// Whether both are the same issue, and not two that got one number: a counter
    /// that an earlier release restored gave numbers out again.
    fn is(&self, other: &Issue) -> bool {
        let (one, other) = (&self.known, &other.known);
        let author = match (&one.author_uid, &other.author_uid) {
            (Some(one), Some(other)) => one == other,
            _ => one.author == other.author,
        };
        author && !one.created_at.is_empty() && one.created_at == other.created_at
    }

    /// This issue as confidential, for those who may read `live`, or for nobody
    /// but those who see every one.
    fn hidden_as(&self, live: Option<&Issue>) -> Result<Vec<u8>> {
        let mut raw = self.raw.clone();
        raw.insert("confidential".to_string(), Value::Bool(true));
        match live {
            Some(live) => {
                for field in READERS {
                    match live.raw.get(field) {
                        Some(value) => raw.insert(field.to_string(), value.clone()),
                        None => raw.remove(field),
                    };
                }
            }
            None => {
                raw.remove("readers");
            }
        }
        rmp_serde::to_vec_named(&raw).context("encoding the issue")
    }

    /// As `gitquarry-tracker` tells them apart, which counted it.
    fn is_open(&self, states: &[WorkflowState]) -> bool {
        let id = match (self.known.state.as_str(), self.known.status.as_str()) {
            ("", "Closed") => CLOSED_STATE_ID,
            ("", _) => OPEN_STATE_ID,
            (id, _) => id,
        };
        !states.iter().any(|state| state.id == id && state.terminal)
    }
}

/// `None` unless `plain` is one map and nothing else, as s3db takes it.
pub(super) fn decode_map(plain: &[u8]) -> Option<Map<String, Value>> {
    let mut rest = plain;
    let map = Map::deserialize(&mut rmp_serde::Deserializer::new(&mut rest)).ok()?;
    rest.is_empty().then_some(map)
}

/// The live version of an issue, or the replica's.
enum Live {
    Missing,
    Public,
    Confidential(Issue),
    /// It may be confidential.
    Unreadable,
}

/// What becomes of one issue of the backup.
struct Settled {
    /// `None` if the live one stays.
    written: Option<u64>,
    outcome: Option<IssueOutcome>,
}

/// The issues of one repo, from a backup that holds each object at `prefix`
/// followed by its live key.
pub(super) struct IssueRestore<'a> {
    pub(super) backup: &'a Arc<dyn Backend>,
    pub(super) cipher: &'a Cipher,
    pub(super) prefix: &'a str,
    pub(super) live: Sealed<'a>,
    pub(super) uid: &'a str,
    /// [`may_hold_confidential`] of the live bucket or the replica, before the
    /// restore wrote anything.
    pub(super) may_be_confidential: bool,
    pub(super) dry_run: bool,
}

/// What [`IssueRestore::restore`] did, or under a dry run would do, and what the
/// rest of the repo's restore has to go by.
#[derive(Default)]
pub(super) struct RestoredIssues {
    pub(super) objects: u64,
    pub(super) bytes: u64,
    /// `key: error` lines.
    pub(super) failures: Vec<String>,
    pub(super) issues: Vec<RestoredIssue>,
    /// The issues of which nothing else may be restored.
    withheld: BTreeSet<u64>,
    miscounted: Miscounted,
}

/// What the totals of the backup's milestones count of issues that are
/// confidential now.
#[derive(Default)]
struct Miscounted {
    /// `(open, closed)` by milestone.
    known: HashMap<u64, (u64, u64)>,
    /// Some of it can't be told.
    unknown: bool,
}

impl RestoredIssues {
    /// Whether the object at `repos/<uid>/<tail>` is settled already: the caller
    /// must not restore it.
    pub(super) fn settles(&self, tail: &str) -> bool {
        issue_number(tail).is_some() || thread_number(tail).is_some_and(|number| self.withheld.contains(&number))
    }

    /// Whether the object at `repos/<uid>/<tail>` is a milestone to be restored with
    /// [`IssueRestore::restore_milestone`].
    pub(super) fn miscounts(&self, tail: &str) -> bool {
        milestone_number(tail)
            .is_some_and(|number| self.miscounted.unknown || self.miscounted.known.contains_key(&number))
    }
}

/// Whether `bucket` may hold a confidential issue: none is stored before its
/// reader floor is raised for it, which is for good. If the floor can't be read,
/// it may.
pub(super) async fn may_hold_confidential(bucket: Sealed<'_>) -> bool {
    migrations::stored_version(bucket.backend, bucket.cipher)
        .await
        .map_or(true, |stored| stored.min_reader >= CONFIDENTIAL_READER_FLOOR)
}

/// Whether the object at `repos/<uid>/<tail>` may only be restored after the
/// repo's issues.
pub(super) fn waits_for_issues(tail: &str) -> bool {
    issue_number(tail).is_some() || thread_number(tail).is_some() || milestone_number(tail).is_some()
}

/// The number that names `tail` within `collection`, written as the tracker does.
fn numbered(tail: &str, collection: &str) -> Option<u64> {
    let name = tail.strip_prefix(collection)?.strip_suffix(".json")?;
    name.parse().ok().filter(|number: &u64| number.to_string() == name)
}

fn issue_number(tail: &str) -> Option<u64> {
    numbered(tail, "issues/")
}

fn milestone_number(tail: &str) -> Option<u64> {
    numbered(tail, "milestones/")
}

/// The issue that the comment, event, question or time entry at `tail` is on.
fn thread_number(tail: &str) -> Option<u64> {
    let (number, _) = match tail.strip_prefix("issues/") {
        Some(name) => name.split_once('/')?,
        None => ["issue-questions/", "issue-time/"]
            .iter()
            .find_map(|collection| tail.strip_prefix(collection))?
            .split_once('-')?,
    };
    number.parse().ok()
}

impl IssueRestore<'_> {
    /// Restores every issue that the backup has of the repo, unless this is a dry
    /// run. To be called before anything that [`waits_for_issues`] is restored.
    ///
    /// # Errors
    ///
    /// The backup can't be listed. A single issue's failure goes to
    /// [`RestoredIssues::failures`].
    pub(super) async fn restore(&self) -> Result<RestoredIssues> {
        let (held, threads) = self.list().await?;
        let mut done = RestoredIssues::default();
        let mut miscounted = Vec::new();
        let floor = OnceCell::new();
        let indexed = !self.dry_run && !held.is_empty();
        if indexed {
            self.distrust_index(&mut done).await;
        }
        {
            let floor = &floor;
            let mut settled = std::pin::pin!(
                stream::iter(held.iter().copied())
                    .map(|number| async move { (number, self.settle(number, floor).await) })
                    .buffer_unordered(DEFAULT_CONCURRENCY)
            );
            while let Some((number, settled)) = settled.next().await {
                match settled {
                    Ok((Settled { written, outcome }, issue)) => {
                        if let Some(bytes) = written {
                            done.objects += 1;
                            done.bytes += bytes;
                        }
                        done.tell(self.uid, number, outcome);
                        miscounted.extend(issue);
                        done.miscounted.unknown |= written.is_none();
                    }
                    Err(e) => {
                        done.fail(&self.issue_key(number), number, &e, threads.contains(&number));
                    }
                }
            }
        }
        if indexed {
            // Again, as a tracker takes the first one for abandoned some minutes after
            // it was made, builds the index and trusts it, maybe with issues to come.
            self.distrust_index(&mut done).await;
        }
        for &number in threads.difference(&held) {
            match self.stored(self.live, number).await {
                Ok((Live::Public, _etag)) => {
                    done.withheld.insert(number);
                    done.tell(self.uid, number, Some(IssueOutcome::ThreadLeftOut));
                }
                Ok((Live::Missing | Live::Confidential(_) | Live::Unreadable, _etag)) => {}
                Err(e) => done.fail(&self.issue_key(number), number, &e, true),
            }
        }
        done.issues.sort_unstable_by_key(|issue| issue.number);
        self.count(&miscounted, &mut done.miscounted).await;
        Ok(done)
    }

    /// The numbers of the issues that the backup has, and of those it has a comment,
    /// an event, a question or time on.
    async fn list(&self) -> Result<(BTreeSet<u64>, BTreeSet<u64>)> {
        let (mut issues, mut threads) = (BTreeSet::new(), BTreeSet::new());
        let repo = format!("{}{REPOS_PREFIX}/{}/", self.prefix, self.uid);
        for collection in ["issues/", "issue-questions/", "issue-time/"] {
            let mut keys = KeyPages::new(Arc::clone(self.backup), &format!("{repo}{collection}"));
            while let Some((key, _size)) = keys.next().await? {
                let Some(tail) = key.strip_prefix(&repo) else {
                    continue;
                };
                issues.extend(issue_number(tail));
                threads.extend(thread_number(tail));
            }
        }
        Ok((issues, threads))
    }

    fn issue_key(&self, number: u64) -> String {
        format!("{REPOS_PREFIX}/{}/issues/{number}.json", self.uid)
    }

    /// The live issue and its etag, or else the replica's, with no etag.
    ///
    /// # Errors
    ///
    /// As [`Self::stored`].
    async fn latest(&self, number: u64) -> Result<(Live, Option<String>)> {
        let (live, etag) = self.stored(self.live, number).await?;
        // Without a prefix the replica's is the one being restored.
        if !matches!(live, Live::Missing) || self.prefix.is_empty() {
            return Ok((live, etag));
        }
        // It holds the live bucket's own ciphertext.
        let replica = Sealed {
            backend: self.backup.as_ref(),
            cipher: self.live.cipher,
        };
        let (replicated, _etag) = self.stored(replica, number).await.context("looking at the replica")?;
        Ok((replicated, None))
    }

    /// The issue that `bucket` has at its live key, and its etag.
    ///
    /// # Errors
    ///
    /// The bucket failed. One that is there and doesn't open isn't an error, but
    /// [`Live::Unreadable`]: the restore is what mends it.
    async fn stored(&self, bucket: Sealed<'_>, number: u64) -> Result<(Live, Option<String>)> {
        let key = self.issue_key(number);
        let (sealed, etag) = bucket
            .backend
            .get(&key)
            .await
            .context("reading the issue as it is now")?;
        if etag.is_none() {
            return Ok((Live::Missing, None));
        }
        let opened = bucket.cipher.open(&key, &sealed).ok();
        let live = match opened.and_then(|plain| Issue::decode(number, &plain)) {
            Some(issue) if issue.known.confidential => Live::Confidential(issue),
            None if self.may_be_confidential => Live::Unreadable,
            Some(_) | None => Live::Public,
        };
        Ok((live, etag))
    }

    /// Restores issue `number`, and gives the backup's version back if it was public
    /// there and isn't any more.
    ///
    /// # Errors
    ///
    /// Either version can't be read, the backup's doesn't open, or the live one
    /// can't be written. Nothing was written then.
    async fn settle(&self, number: u64, floor: &OnceCell<()>) -> Result<(Settled, Option<Issue>)> {
        let live_key = self.issue_key(number);
        let key = format!("{}{live_key}", self.prefix);
        let (sealed, etag) = self.backup.get(&key).await.context("reading the backup object")?;
        if etag.is_none() {
            bail!("vanished from the backup mid-restore");
        }
        let plain = self.cipher.open(&key, &sealed).context("opening the backup object")?;
        let held = Issue::decode(number, &plain);
        for _ in 0..3 {
            // Judged again at each etag: it may be marked while this runs.
            let (live, etag) = self.latest(number).await?;
            let (hidden, outcome) = match (&held, &live) {
                (_, Live::Missing | Live::Public) => (None, None),
                (Some(held), Live::Confidential(live)) if held.is(live) => {
                    let outcome = (!held.known.confidential).then_some(IssueOutcome::KeptConfidential);
                    (Some(held.hidden_as(Some(live))?), outcome)
                }
                (Some(held), Live::Confidential(_)) => (Some(held.hidden_as(None)?), Some(IssueOutcome::OtherIssue)),
                (Some(held), Live::Unreadable) => (Some(held.hidden_as(None)?), Some(IssueOutcome::LiveUnreadable)),
                (None, Live::Confidential(_) | Live::Unreadable) => {
                    let settled = Settled {
                        written: None,
                        outcome: Some(IssueOutcome::BackupUnreadable),
                    };
                    return Ok((settled, None));
                }
            };
            let was_public = held.as_ref().is_some_and(|held| !held.known.confidential);
            let published = hidden.is_some() && was_public;
            let confidential = hidden.is_some() || held.as_ref().is_some_and(|held| held.known.confidential);
            let restored = hidden.as_ref().unwrap_or(&plain);
            let needs_floor = confidential || floored::issue_needs(restored).is_some();
            let resealed = self
                .live
                .cipher
                .seal(&live_key, restored, CompressionStrategy::None)
                .context("re-encrypting the issue")?;
            let settled = Settled {
                written: Some(resealed.len() as u64),
                outcome,
            };
            if !self.dry_run {
                if needs_floor {
                    // The backup may have taken its floor before the issue that raised it.
                    // Once for all of them, as raising it at the same time from
                    // each would have them fail each other's writes.
                    floor
                        .get_or_try_init(|| {
                            migrations::raise_reader_floor(self.live.backend, self.live.cipher, ISSUE_READER_FLOOR)
                        })
                        .await?;
                }
                if confidential {
                    self.announce(number).await?;
                }
                let written = self.live.backend.put_cas(&live_key, resealed, etag.as_deref()).await;
                if written.context("writing the live issue")? == Cas::Conflict {
                    continue;
                }
            }
            return Ok((settled, held.filter(|_| published)));
        }
        bail!("too many write conflicts restoring it (gave up after 3 attempts)")
    }

    /// A running tracker may keep a public version that the confidential one about
    /// to be written replaces. It reads again the issues that `gitquarry-tracker`'s
    /// `storage::issue_marks` names, which is where its own writes announce one.
    async fn announce(&self, number: u64) -> Result<()> {
        /// Only its name is ever read.
        #[derive(Serialize)]
        struct Announcement {}

        let key = format!("{REPOS_PREFIX}/{}/issue-index/marked/{number}.json", self.uid);
        // A conflict means that it was announced before.
        let _ = put_json(self.live.backend, &key, &Announcement {}, None, self.live.cipher)
            .await
            .context("announcing a confidential issue")?;
        Ok(())
    }

    /// Keeps a tracker from answering by the repo's issue index, as
    /// `gitquarry-tracker`'s `storage::issue_index::mark_pending` does for its own
    /// writes, under the same name. This one is never taken out here: a tracker may be
    /// building the index from the issues as they were, and only once the mark is old
    /// does one build it from those restored.
    ///
    /// A failure goes to [`RestoredIssues::failures`].
    async fn distrust_index(&self, done: &mut RestoredIssues) {
        /// Only its name is ever read.
        #[derive(Serialize)]
        struct Marker {}

        let state = format!("{REPOS_PREFIX}/{}/issue-index/state", self.uid);
        let key = format!(
            "{state}/pending-{:020}-{:08x}.json",
            unix_millis(),
            rand::random::<u32>()
        );
        // A conflict means that one just like it is there.
        if let Err(e) = put_json(self.live.backend, &key, &Marker {}, None, self.live.cipher).await {
            done.failures.push(format!(
                "{key}: {}; an issue may not list the others that name it",
                without_contents(&e)
            ));
        }
    }

    /// Adds what the backup's milestones count of `issues`, which were public there:
    /// open or closed by the workflow they were counted with, the backup's own.
    async fn count(&self, issues: &[Issue], into: &mut Miscounted) {
        let issues = issues
            .iter()
            .filter_map(|issue| Some((issue.known.milestone?, issue)))
            .collect::<Vec<_>>();
        if issues.is_empty() {
            return;
        }
        let config = match RepoConfig::COLLECTION.key(self.uid) {
            Ok(key) => {
                get_json::<RepoConfig>(self.backup.as_ref(), &format!("{}{key}", self.prefix), self.cipher).await
            }
            Err(e) => Err(e),
        };
        let Ok((config, Some(_etag))) = config else {
            into.unknown = true;
            return;
        };
        let states = config.effective_workflow_states();
        for (milestone, issue) in issues {
            let (open, closed) = into.known.entry(milestone).or_default();
            *(if issue.is_open(&states) { open } else { closed }) += 1;
        }
    }

    /// Restores the milestone at `repos/<uid>/<tail>` without what it counts of
    /// issues that are confidential now. Totals that fall short tell nothing, and the
    /// tracker counts again when it next shows them.
    ///
    /// # Errors
    ///
    /// The backup's one can't be read or doesn't open, or the live one can't be
    /// written.
    pub(super) async fn restore_milestone(&self, tail: &str, issues: &RestoredIssues) -> Result<u64> {
        let live_key = format!("{REPOS_PREFIX}/{}/{tail}", self.uid);
        let key = format!("{}{live_key}", self.prefix);
        let (sealed, etag) = self.backup.get(&key).await.context("reading the backup object")?;
        if etag.is_none() {
            bail!("vanished from the backup mid-restore");
        }
        let plain = self.cipher.open(&key, &sealed).context("opening the backup object")?;
        let counted = milestone_number(tail).and_then(|number| issues.miscounted.known.get(&number));
        let (open, closed) = counted.copied().unwrap_or_default();
        let corrected = match decode_map(&plain) {
            Some(mut milestone) => {
                for (field, counted) in [("open_issues", open), ("closed_issues", closed)] {
                    let total = milestone.get(field).and_then(Value::as_u64).unwrap_or(0);
                    let left = if issues.miscounted.unknown {
                        0
                    } else {
                        total.saturating_sub(counted)
                    };
                    milestone.insert(field.to_string(), Value::from(left));
                }
                rmp_serde::to_vec_named(&milestone).context("encoding the milestone")?
            }
            // Nobody is answered with the totals of one that can't be parsed.
            None => plain,
        };
        let resealed = self
            .live
            .cipher
            .seal(&live_key, &corrected, CompressionStrategy::None)
            .context("re-encrypting the milestone")?;
        overwrite(self.live.backend, &live_key, resealed).await
    }
}

impl RestoredIssues {
    fn tell(&mut self, repo: &str, number: u64, outcome: Option<IssueOutcome>) {
        self.issues.extend(outcome.map(|outcome| RestoredIssue {
            repo: Uid::from(repo.to_string()),
            number,
            outcome,
        }));
    }

    fn fail(&mut self, key: &str, number: u64, error: &anyhow::Error, has_thread: bool) {
        self.withheld.insert(number);
        let error = without_contents(error);
        self.failures.push(if has_thread {
            format!("{key}: {error}; its comments, history, questions and time weren't restored either")
        } else {
            format!("{key}: {error}")
        });
    }
}
