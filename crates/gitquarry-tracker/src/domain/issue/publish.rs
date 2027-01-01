//! Taking the mark off a confidential issue publishes its comments, questions and
//! events with it, each an object of its own, and no write covers several. So
//! that nothing is published but what was confirmed:
//!
//! - The version of a confidential issue also covers its thread, for whoever may
//!   take the mark off: [`check_confirmed`] compares it after the issue was read
//!   and before its compare-and-swap.
//! - Whoever writes in the thread of a confidential issue stores the entry as
//!   unsettled, rewrites the issue and only then settles it ([`settle`]). Either
//!   the rewrite comes first and the publication that hadn't seen the entry fails,
//!   or the writer finds the issue public and takes the entry back. Readers of a
//!   public issue aren't told of an unsettled entry meanwhile.

use crate::domain::{DomainError, check_version};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_events;
use crate::storage::issue_questions::{self, IssueQuestion, QuestionKey};
use crate::storage::issues::{self, IssueComment, IssueMeta};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::{Viewer, version_with_thread};
use gitquarry_wire::without_contents;
use s3db::Cas;
use sha2::{Digest, Sha256};

/// An entry of an issue's thread that is written over more than once.
pub(super) trait Entry: Clone + PartialEq {
    type Key: std::fmt::Debug;

    fn unsettled(&self) -> bool;

    fn settled(&self) -> Self;

    async fn get(
        state: &TrackerState,
        target: &TrackerTarget,
        key: &Self::Key,
    ) -> Result<(Option<Self>, Option<String>)>;

    async fn put(
        &self,
        state: &TrackerState,
        target: &TrackerTarget,
        key: &Self::Key,
        etag: Option<&str>,
    ) -> Result<Cas>;

    async fn remove(state: &TrackerState, target: &TrackerTarget, key: &Self::Key) -> Result<()>;
}

/// The issue's number and the comment's id.
pub(super) type CommentKey = (u64, String);

impl Entry for IssueComment {
    type Key = CommentKey;

    fn unsettled(&self) -> bool {
        self.unsettled
    }

    fn settled(&self) -> Self {
        IssueComment {
            unsettled: false,
            ..self.clone()
        }
    }

    async fn get(
        state: &TrackerState,
        target: &TrackerTarget,
        (number, id): &CommentKey,
    ) -> Result<(Option<Self>, Option<String>)> {
        issues::get_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, *number, id).await
    }

    async fn put(
        &self,
        state: &TrackerState,
        target: &TrackerTarget,
        (number, id): &CommentKey,
        etag: Option<&str>,
    ) -> Result<Cas> {
        let backend = state.backend.as_ref();
        issues::put_issue_comment(backend, &state.cipher, &target.uid, *number, id, self, etag).await
    }

    async fn remove(state: &TrackerState, target: &TrackerTarget, (number, id): &CommentKey) -> Result<()> {
        issues::delete_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, *number, id).await
    }
}

impl Entry for IssueQuestion {
    type Key = QuestionKey;

    fn unsettled(&self) -> bool {
        self.unsettled
    }

    fn settled(&self) -> Self {
        IssueQuestion {
            unsettled: false,
            ..self.clone()
        }
    }

    async fn get(
        state: &TrackerState,
        target: &TrackerTarget,
        key: &QuestionKey,
    ) -> Result<(Option<Self>, Option<String>)> {
        issue_questions::get(state.backend.as_ref(), &state.cipher, &target.uid, key).await
    }

    async fn put(
        &self,
        state: &TrackerState,
        target: &TrackerTarget,
        key: &QuestionKey,
        etag: Option<&str>,
    ) -> Result<Cas> {
        issue_questions::put(state.backend.as_ref(), &state.cipher, &target.uid, key, self, etag).await
    }

    async fn remove(state: &TrackerState, target: &TrackerTarget, key: &QuestionKey) -> Result<()> {
        issue_questions::remove(state.backend.as_ref(), &target.uid, key).await
    }
}

/// Whether an answer to `viewer` must leave `entry` of `issue` out: it was written
/// while the issue was confidential, and whoever made it public didn't see it.
pub(super) fn withholds(issue: &IssueMeta, entry: &impl Entry, viewer: &Viewer) -> bool {
    entry.unsettled() && !issue.confidential && !viewer.sees_confidential()
}

/// Ends the write of `written`, just stored unsettled at `key` over `before`.
/// Does nothing for one stored as settled, on an issue that was public.
///
/// # Errors
///
/// [`DomainError::Conflict`] if the issue was made public meanwhile without it, or
/// the storage failure that kept this from being told. The entry is as it was
/// before, or else still unsettled.
pub(super) async fn settle<T: Entry>(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    key: &T::Key,
    (written, before): (&T, Option<&T>),
    locale: Locale,
) -> Result<()> {
    if !written.unsettled() {
        return Ok(());
    }
    let backend = state.backend.as_ref();
    let still_confidential = issues::rewrite_if_confidential(backend, &state.cipher, &target.uid, number).await;
    let stored = T::get(state, target, key).await;
    if let Ok((Some(stored), _etag)) = &stored
        && *stored == written.settled()
    {
        // Whoever published the issue had seen it.
        return Ok(());
    }
    let keeps = matches!(still_confidential, Ok(true));
    let finished = match stored {
        // Somebody else wrote over it since, and sees to their own write.
        Ok((Some(stored), _etag)) if stored != *written => Ok(()),
        Ok((None, _etag)) => Ok(()),
        Ok((Some(_), etag)) if keeps => written
            .settled()
            .put(state, target, key, etag.as_deref())
            .await
            .map(drop),
        Ok((Some(_), etag)) => match before {
            Some(before) => before.put(state, target, key, etag.as_deref()).await.map(drop),
            None => T::remove(state, target, key).await,
        },
        Err(e) => Err(e),
    };
    if let Err(e) = finished {
        tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, entry = ?key,
            error = %without_contents(&e), "an entry of a confidential issue was left unsettled");
    }
    if !still_confidential? {
        bail!(DomainError::Conflict(i18n::issue_published_meanwhile(locale)));
    }
    Ok(())
}

/// What an issue's thread holds.
struct Thread {
    comments: Vec<(CommentKey, IssueComment)>,
    questions: Vec<(QuestionKey, IssueQuestion)>,
    version: String,
}

impl Thread {
    /// # Errors
    ///
    /// The bucket failed, or an entry can't be decrypted.
    async fn read(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Self> {
        let (backend, cipher, uid) = (state.backend.as_ref(), &state.cipher, &target.uid);
        let (comments, questions, events) = futures::try_join!(
            issues::list_readable_issue_comments(&state.backend, cipher, uid, number),
            async {
                let keys = super::questions::keys_of_issue(state, target, number).await?;
                issue_questions::read(backend, cipher, uid, &keys).await
            },
            issue_events::list_issue_event_ids(backend, uid, number),
        )?;
        let unreadable = (comments.unreadable, questions.unreadable);
        let comments: Vec<(CommentKey, IssueComment)> = comments
            .items
            .into_iter()
            .map(|(id, comment, _etag)| ((number, id), comment))
            .collect();
        // Not the etags: settling an entry changes its own, and nothing it says.
        let said = (
            comments
                .iter()
                .map(|(key, entry)| (&key.1, entry.settled()))
                .collect::<Vec<_>>(),
            questions
                .questions
                .iter()
                .map(|(key, entry)| (key.id(), entry.settled()))
                .collect::<Vec<_>>(),
            // One is never written over.
            events,
            unreadable,
        );
        let version = super::seen::hex(&Sha256::digest(serde_json::to_vec(&said)?));
        Ok(Thread {
            comments,
            questions: questions.questions,
            version,
        })
    }
}

/// `version`, which covers `issue` alone, with that of its thread after it if
/// `viewer` may publish it.
pub(super) async fn with_thread(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    issue: &IssueMeta,
    version: String,
) -> Result<String> {
    if !issue.confidential || !viewer.sees_confidential() {
        return Ok(version);
    }
    let thread = Thread::read(state, target, issue.number).await?;
    Ok(version_with_thread(&version, &thread.version))
}

/// Refuses to publish `issue`, as stored, unless `confirmed` is the version that
/// [`super::get_versioned`] gives `viewer` of it now. Call it between the read
/// that `issue` comes from and the write held to that read's etag: what is added to
/// the thread after this makes that write fail.
///
/// # Errors
///
/// [`DomainError::Invalid`] without a version, [`DomainError::Conflict`] for
/// another one, or the bucket failed.
pub(super) async fn check_confirmed(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    issue: &IssueMeta,
    confirmed: Option<&str>,
    locale: Locale,
) -> Result<()> {
    let Some(confirmed) = confirmed else {
        bail!(DomainError::Invalid(i18n::issue_publish_unconfirmed(locale)));
    };
    let (_issue, version) = super::versioned(state, target, viewer, issue.clone()).await?;
    let thread = Thread::read(state, target, issue.number).await?;
    let current = version_with_thread(&version, &thread.version);
    check_version(Some(confirmed), Some(&current), locale)?;
    settle_left(state, target, &thread.comments, locale).await?;
    settle_left(state, target, &thread.questions, locale).await
}

/// Settles those of `entries` whose writer never did, now that they are confirmed.
async fn settle_left<T: Entry>(
    state: &TrackerState,
    target: &TrackerTarget,
    entries: &[(T::Key, T)],
    locale: Locale,
) -> Result<()> {
    for (key, entry) in entries.iter().filter(|(_key, entry)| entry.unsettled()) {
        let (stored, etag) = T::get(state, target, key).await?;
        if stored.as_ref() == Some(&entry.settled()) {
            continue;
        }
        if stored.as_ref() != Some(entry)
            || entry.settled().put(state, target, key, etag.as_deref()).await? == Cas::Conflict
        {
            bail!(DomainError::Conflict(i18n::edit_conflict(locale)));
        }
    }
    Ok(())
}
