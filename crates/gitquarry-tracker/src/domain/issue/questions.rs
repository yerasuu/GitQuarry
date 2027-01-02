//! Questions on an issue, each put to one person who has to answer it. They are
//! as visible as their issue: every function here finds the issue for its
//! viewer first, so one they may not see answers as one that was never filed,
//! whatever is asked of its questions.
//!
//! An open question doesn't keep the issue from being closed, and asking gives
//! nobody access to anything.

use super::notices::{self, News};
use super::publish::{settle, withholds};
use super::{authors, write};
use crate::domain::{DomainError, validate_text};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_questions::{self, IssueQuestion, Person, QuestionKey, QuestionState};
use crate::storage::issues::{self, IssueMeta};
use anyhow::{Result, bail};
use futures::stream::{self, StreamExt, TryStreamExt};
use gitquarry_config::QUESTION_READER_FLOOR;
use gitquarry_i18n::Locale;
use gitquarry_wire::PartialListing;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{
    MAX_ISSUE_QUESTIONS, MAX_OPEN_QUESTIONS, MAX_QUESTION_BYTES, MAX_QUESTIONS_PAGE, QuestionStateFilter,
    QuestionsQuery, RepoReader, Viewer,
};
use gitquarry_wire::without_contents;
use s3db::Cas;
use std::collections::{BTreeSet, HashMap};

/// Calls to core in flight at once to tell which people still have access.
const LOOKUPS_AT_ONCE: usize = 8;

/// Questions read at once to fill a page of a repo's.
const SCAN_STEP: usize = 100;

/// Questions read for one page of a repo's before it is given as it is, so that a
/// narrow query costs no more than this whatever the repo holds.
const MAX_SCANNED: usize = 1000;

/// Who asks, answers, withdraws or reassigns, or logs time, as the caller resolved
/// them.
#[derive(Debug, Clone)]
pub struct Actor {
    /// By its uid, which a [`Viewer`] can't be asked for: that of a token without
    /// the permission for confidential issues names nobody.
    pub person: Person,
    /// `Developer` or above on the repo.
    pub is_moderator: bool,
}

impl Actor {
    /// Never by an empty uid, which an incomplete record holds too.
    pub(super) fn is(&self, person: &Person) -> bool {
        !person.uid.is_empty() && self.person.uid == person.uid
    }
}

/// One question of one issue, by the id a listing gives it.
#[derive(Debug, Clone, Copy)]
pub struct QuestionRef<'a> {
    pub issue: u64,
    pub id: &'a str,
}

#[derive(Debug)]
pub struct Question {
    pub key: QuestionKey,
    pub question: IssueQuestion,
    /// Whether the person asked can still see the issue; `None` unless the
    /// question is open and whoever reads it may be told.
    pub recipient_has_access: Option<bool>,
    /// Who was asked before, only from the [`reassign`] that changed it.
    pub reassigned_from: Option<Person>,
}

/// What can be done to an open question.
#[derive(Debug, Clone, Copy)]
pub enum Change<'a> {
    /// See [`answer`].
    Answer(&'a str),
    /// See [`withdraw`].
    Withdraw,
    /// See [`reassign`].
    Reassign(&'a str),
}

/// One page of a repo's questions.
#[derive(Debug)]
pub struct QuestionPage {
    pub items: Vec<Question>,
    /// What [`QuestionsQuery::after`] takes for the next one, `None` on the last.
    pub next: Option<String>,
    /// Those among the ones read for this page that can't be parsed.
    pub unreadable: usize,
}

fn validate_body(what: &str, body: &str) -> Result<()> {
    if body.trim().is_empty() {
        bail!(DomainError::Invalid(format!("empty {what}")));
    }
    validate_text(what, body, MAX_QUESTION_BYTES)
}

pub(super) async fn find_issue(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    locale: Locale,
) -> Result<IssueMeta> {
    let (issue, _etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    match issue {
        Some(issue) => Ok(issue),
        None => bail!(DomainError::NotFound(i18n::issue_not_found(locale, number))),
    }
}

/// A question read to be changed.
struct Found {
    issue: IssueMeta,
    key: QuestionKey,
    /// As stored.
    before: IssueQuestion,
    question: IssueQuestion,
    etag: Option<String>,
    reassigned_from: Option<Person>,
}

impl Found {
    /// # Errors
    ///
    /// [`DomainError::NotFound`] for the issue before anything of the question.
    async fn read(
        state: &TrackerState,
        target: &TrackerTarget,
        viewer: &Viewer,
        at: QuestionRef<'_>,
        locale: Locale,
    ) -> Result<Self> {
        let issue = find_issue(state, target, viewer, at.issue, locale).await?;
        if let Some(key) = QuestionKey::new(at.issue, at.id) {
            let (question, etag) =
                issue_questions::get(state.backend.as_ref(), &state.cipher, &target.uid, &key).await?;
            if let Some(question) = question.filter(|question| !withholds(&issue, question, viewer)) {
                return Ok(Found {
                    issue,
                    key,
                    before: question.clone(),
                    question,
                    etag,
                    reassigned_from: None,
                });
            }
        }
        bail!(DomainError::NotFound(i18n::question_not_found(locale, at.issue)))
    }

    fn require_open(&self, locale: Locale) -> Result<()> {
        if self.question.state != QuestionState::Open {
            bail!(DomainError::Conflict(i18n::question_not_open(locale)));
        }
        Ok(())
    }

    async fn save(mut self, state: &TrackerState, target: &TrackerTarget, locale: Locale) -> Result<Question> {
        let (backend, etag) = (state.backend.as_ref(), self.etag.as_deref());
        self.question.unsettled = self.issue.confidential;
        match issue_questions::put(backend, &state.cipher, &target.uid, &self.key, &self.question, etag).await? {
            Cas::Ok => {
                let written = (&self.question, Some(&self.before));
                settle(state, target, self.key.issue, &self.key, written, locale).await?;
                Ok(self.into())
            }
            Cas::Conflict => bail!(DomainError::Conflict(i18n::question_changed(locale))),
        }
    }
}

impl From<Found> for Question {
    fn from(found: Found) -> Self {
        Question {
            key: found.key,
            question: found.question,
            recipient_has_access: None,
            reassigned_from: found.reassigned_from,
        }
    }
}

/// The account `username` if it can be asked on `issue`: it already sees it, and
/// either holds a role on the repo or filed the issue.
///
/// # Errors
///
/// [`DomainError::Invalid`], the same whatever it falls short of, so that
/// asking can't be used to find out who has an account or what they may see.
async fn recipient(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: &IssueMeta,
    username: &str,
    locale: Locale,
) -> Result<Person> {
    let reader = state.core.repo_reader(target.uid.as_str(), username).await?;
    let reader = reader.filter(|reader| issue.visible_to(&reader.viewer));
    let holds_role = reader.as_ref().is_some_and(|reader| reader.holds_role);
    let uid = reader.and_then(|reader| reader.viewer.uid().cloned());
    let can_be_asked = holds_role || authors::is_of(state, issue.signature(), username, uid.as_ref()).await?;
    match uid.filter(|_| can_be_asked) {
        Some(uid) => Ok(Person {
            username: username.to_string(),
            uid,
        }),
        None => bail!(DomainError::Invalid(i18n::question_invalid_recipient(locale, username))),
    }
}

/// Whether `person` is the issue's author or one of its assignees.
async fn takes_part(state: &TrackerState, issue: &IssueMeta, person: &Person) -> Result<bool> {
    for signature in issue.participants() {
        if authors::is_of(state, signature, &person.username, Some(&person.uid)).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) async fn keys_of_issue(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Result<Vec<QuestionKey>> {
    let mut keys = issue_questions::list_keys(state.backend.as_ref(), &target.uid).await?;
    keys.retain(|key| key.issue == number);
    Ok(keys)
}

/// Whether an issue that has `open` questions open, `total` in all, has more than
/// it may.
fn check_limits(open: usize, total: usize, locale: Locale) -> Result<()> {
    if open > MAX_OPEN_QUESTIONS {
        bail!(DomainError::LimitReached(i18n::question_too_many_open(
            locale,
            MAX_OPEN_QUESTIONS
        )));
    }
    if total > MAX_ISSUE_QUESTIONS {
        bail!(DomainError::LimitReached(i18n::question_too_many(
            locale,
            MAX_ISSUE_QUESTIONS
        )));
    }
    Ok(())
}

/// A question that may be stored, and how many there were when that was found out.
struct Asked {
    question: IssueQuestion,
    before: Vec<QuestionKey>,
    open: usize,
}

async fn asked(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    actor: &Actor,
    (to, body): (&str, &str),
    locale: Locale,
) -> Result<Asked> {
    validate_body("question", body)?;
    let issue = find_issue(state, target, viewer, number, locale).await?;
    if !actor.is_moderator && !takes_part(state, &issue, &actor.person).await? {
        bail!(DomainError::Forbidden(i18n::question_ask_forbidden(locale)));
    }
    if issue.locked && !actor.is_moderator {
        bail!(DomainError::Forbidden(i18n::issue_locked(locale)));
    }
    let before = keys_of_issue(state, target, number).await?;
    let read = issue_questions::read(state.backend.as_ref(), &state.cipher, &target.uid, &before).await?;
    // Whether a damaged one is open can't be told.
    let open = read.unreadable
        + read
            .questions
            .iter()
            .filter(|(_key, question)| question.state == QuestionState::Open)
            .count();
    check_limits(open + 1, before.len() + 1, locale)?;
    let question = IssueQuestion {
        asked_by: actor.person.clone(),
        to: recipient(state, target, &issue, to, locale).await?,
        body: body.to_string(),
        created_at: now_stamp(),
        state: QuestionState::Open,
        unsettled: issue.confidential,
    };
    Ok(Asked { question, before, open })
}

/// What [`ask`] would store, which it isn't.
///
/// # Errors
///
/// As [`ask`], but for the floor, which doesn't matter to what isn't stored.
pub async fn preview_ask(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    actor: &Actor,
    (to, body): (&str, &str),
    locale: Locale,
) -> Result<IssueQuestion> {
    let asked = asked(state, target, viewer, number, actor, (to, body), locale).await?;
    Ok(asked.question)
}

/// Puts a question to `to`, a username, on issue `number`.
///
/// The limits hold with others asking at the same time too: whoever finds them
/// passed after writing takes their own question back, which may refuse more
/// than one of those that raced for the last place.
///
/// # Errors
///
/// [`DomainError::NotFound`] for an issue that is missing or that `viewer` may
/// not see, [`DomainError::Forbidden`] unless `actor` is a moderator, the
/// issue's author or an assignee, and on a locked issue unless they are a
/// moderator, [`DomainError::Invalid`] for an empty or too long text or somebody
/// who can't be asked, [`DomainError::LimitReached`] past
/// [`MAX_OPEN_QUESTIONS`] or [`MAX_ISSUE_QUESTIONS`], and
/// [`DomainError::ReaderFloor`] if nothing but the bucket's floor is in the way.
/// [`DomainError::Conflict`] if a confidential issue was made public meanwhile, and
/// the question isn't kept.
pub async fn ask(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    actor: &Actor,
    (to, body): (&str, &str),
    locale: Locale,
) -> Result<Question> {
    let Asked { question, before, open } = asked(state, target, viewer, number, actor, (to, body), locale).await?;
    write::require_reader_floor(state, QUESTION_READER_FLOOR, "question on an issue").await?;
    let backend = state.backend.as_ref();
    let key = issue_questions::add(backend, &state.cipher, &target.uid, number, &question).await?;
    // The question is stored: an error from here on would have it asked twice.
    let raced = match keys_of_issue(state, target, number).await {
        Ok(now) => {
            let known: BTreeSet<&QuestionKey> = before.iter().collect();
            let new = now.iter().filter(|key| !known.contains(key)).count();
            check_limits(open + new, before.len() + new, locale)
        }
        Err(e) => {
            tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, error = %without_contents(&e), "couldn't count the questions again after adding one");
            Ok(())
        }
    };
    if let Err(refusal) = raced {
        issue_questions::remove(backend, &target.uid, &key).await?;
        return Err(refusal);
    }
    settle(state, target, number, &key, (&question, None), locale).await?;
    announce(state, target, number, actor, News::of_question(&question.to));
    Ok(Question {
        key,
        question,
        recipient_has_access: None,
        reassigned_from: None,
    })
}

fn announce(state: &TrackerState, target: &TrackerTarget, number: u64, actor: &Actor, news: News) {
    let Person { username, uid } = &actor.person;
    notices::announce(state, target, number, (username, Some(uid)), news);
}

/// The question at `at` as `change` leaves it, still to be stored.
async fn changed(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: QuestionRef<'_>,
    actor: &Actor,
    change: Change<'_>,
    locale: Locale,
) -> Result<Found> {
    if let Change::Answer(body) = change {
        validate_body("answer", body)?;
    }
    let mut found = Found::read(state, target, viewer, at, locale).await?;
    match change {
        Change::Answer(body) => {
            if !actor.is(&found.question.to) {
                bail!(DomainError::Forbidden(i18n::question_answer_forbidden(locale)));
            }
            found.require_open(locale)?;
            if found.issue.locked && !actor.is_moderator {
                bail!(DomainError::Forbidden(i18n::issue_locked(locale)));
            }
            found.question.state = QuestionState::Answered {
                body: body.to_string(),
                at: now_stamp(),
            };
        }
        Change::Withdraw => {
            if !actor.is_moderator && !actor.is(&found.question.asked_by) {
                bail!(DomainError::Forbidden(i18n::question_withdraw_forbidden(locale)));
            }
            found.require_open(locale)?;
            found.question.state = QuestionState::Withdrawn {
                by: actor.person.clone(),
                at: now_stamp(),
            };
        }
        Change::Reassign(to) => {
            if !actor.is_moderator {
                bail!(DomainError::Forbidden(i18n::question_reassign_forbidden(locale)));
            }
            found.require_open(locale)?;
            let to = recipient(state, target, &found.issue, to, locale).await?;
            if found.question.to != to {
                found.reassigned_from = Some(std::mem::replace(&mut found.question.to, to));
            }
        }
    }
    Ok(found)
}

/// The question at `at` as `change` would leave it, which isn't stored.
///
/// # Errors
///
/// As the function that makes the change, save that another write may still
/// win over it.
pub async fn preview(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: QuestionRef<'_>,
    actor: &Actor,
    change: Change<'_>,
    locale: Locale,
) -> Result<Question> {
    let found = changed(state, target, viewer, at, actor, change, locale).await?;
    Ok(found.into())
}

/// Answers a question. Of two answers at once, one is stored and the other
/// refused.
///
/// # Errors
///
/// [`DomainError::NotFound`] as [`ask`] or for no such question,
/// [`DomainError::Forbidden`] for anybody but the person asked, a moderator
/// included, and on a locked issue unless they are a moderator,
/// [`DomainError::Conflict`] for a question that isn't open or changed
/// meanwhile, or a confidential issue made public meanwhile, [`DomainError::Invalid`] for an empty or too long text.
pub async fn answer(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: QuestionRef<'_>,
    actor: &Actor,
    body: &str,
    locale: Locale,
) -> Result<Question> {
    let found = changed(state, target, viewer, at, actor, Change::Answer(body), locale).await?;
    let answered = found.save(state, target, locale).await?;
    let news = News::of_answer(&answered.question.asked_by);
    announce(state, target, at.issue, actor, news);
    Ok(answered)
}

/// Takes an open question back, keeping it with who did it.
///
/// # Errors
///
/// As [`answer`], [`DomainError::Forbidden`] being for whoever neither asked nor
/// is a moderator. A lock doesn't matter: nothing is said.
pub async fn withdraw(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: QuestionRef<'_>,
    actor: &Actor,
    locale: Locale,
) -> Result<Question> {
    let found = changed(state, target, viewer, at, actor, Change::Withdraw, locale).await?;
    found.save(state, target, locale).await
}

/// Passes an open question to `to`, a username, who has to be somebody that
/// could be asked.
///
/// # Errors
///
/// As [`answer`], [`DomainError::Forbidden`] being for whoever isn't a
/// moderator and [`DomainError::Invalid`] for somebody who can't be asked.
pub async fn reassign(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: QuestionRef<'_>,
    actor: &Actor,
    to: &str,
    locale: Locale,
) -> Result<Question> {
    let found = changed(state, target, viewer, at, actor, Change::Reassign(to), locale).await?;
    if found.reassigned_from.is_none() {
        return Ok(found.into());
    }
    let passed = found.save(state, target, locale).await?;
    announce(state, target, at.issue, actor, News::of_question(&passed.question.to));
    Ok(passed)
}

/// The questions on issue `number` that `query` asks for, oldest first; `None`
/// if the issue doesn't exist or `viewer` may not see it. One that can't be
/// parsed is counted whatever `query` says: nobody can tell what it was.
///
/// # Errors
///
/// A storage failure or, to tell who has access, a failed call to core.
pub async fn list(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    query: &QuestionsQuery,
) -> Result<Option<PartialListing<Question>>> {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let found = issues::get_readable_issues(backend, cipher, &target.uid, viewer, &[number]).await?;
    if found.is_empty() {
        return Ok(None);
    }
    let keys = keys_of_issue(state, target, number).await?;
    let read = issue_questions::read(backend, cipher, &target.uid, &keys).await?;
    let issue = found.issues.first();
    let mut questions: Vec<Question> = read
        .questions
        .into_iter()
        .filter(|(_key, question)| asked_for(question, query))
        .filter(|(_key, question)| !issue.is_some_and(|issue| withholds(issue, question, viewer)))
        .map(|(key, question)| Question {
            key,
            question,
            recipient_has_access: None,
            reassigned_from: None,
        })
        .collect();
    if query.is_moderator {
        tell_access(state, target, &found.issues, &mut questions).await?;
    }
    Ok(Some(PartialListing {
        items: questions,
        unreadable: read.unreadable,
    }))
}

/// One page of the questions on every issue of the repo that `query` asks for,
/// newest first. A question on an issue that `viewer` may not see is neither given
/// nor counted, nor does it end a page or start another.
///
/// # Errors
///
/// As [`list`], and [`DomainError::Invalid`] for a [`QuestionsQuery::after`] that no
/// page gave.
pub async fn list_in_repo(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    query: &QuestionsQuery,
) -> Result<QuestionPage> {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let limit = query.limit.unwrap_or(MAX_QUESTIONS_PAGE).clamp(1, MAX_QUESTIONS_PAGE);
    let mut keys = issue_questions::list_keys(backend, &target.uid).await?;
    if let Some(after) = &query.after {
        let Some(after) = QuestionKey::parse(after) else {
            bail!(DomainError::Invalid("invalid place in the questions".to_string()));
        };
        keys.retain(|key| by_age(key) < by_age(&after));
    }
    keys.sort_unstable_by(|one, other| by_age(other).cmp(&by_age(one)));

    let mut looked_up: BTreeSet<u64> = BTreeSet::new();
    // Those the viewer sees, `None` for one that can't be parsed.
    let mut issues: HashMap<u64, Option<IssueMeta>> = HashMap::new();
    let mut items: Vec<Question> = Vec::with_capacity(limit);
    let (mut next, mut unreadable, mut scanned) = (None, 0, 0);
    let mut last: Option<QuestionKey> = None;
    'pages: for step in keys.chunks(SCAN_STEP) {
        let unknown: Vec<u64> = step
            .iter()
            .map(|key| key.issue)
            .filter(|number| looked_up.insert(*number))
            .collect();
        let found = issues::get_readable_issues(backend, cipher, &target.uid, viewer, &unknown).await?;
        issues.extend(found.unreadable.into_iter().map(|number| (number, None)));
        issues.extend(found.issues.into_iter().map(|issue| (issue.number, Some(issue))));
        let seen: Vec<QuestionKey> = step
            .iter()
            .filter(|key| issues.contains_key(&key.issue))
            .cloned()
            .collect();
        if seen.is_empty() {
            continue;
        }
        // Only now: that there is more must not be said for questions the viewer
        // may not see.
        if scanned >= MAX_SCANNED {
            next = last.as_ref().map(QuestionKey::name);
            break;
        }
        scanned += seen.len();
        let read = issue_questions::read(backend, cipher, &target.uid, &seen).await?;
        unreadable += read.unreadable;
        for (key, question) in read.questions {
            let issue = issues.get(&key.issue).and_then(Option::as_ref);
            if !asked_for(&question, query) || issue.is_some_and(|issue| withholds(issue, &question, viewer)) {
                continue;
            }
            if items.len() == limit {
                next = items.last().map(|item| item.key.name());
                break 'pages;
            }
            items.push(Question {
                key,
                question,
                recipient_has_access: None,
                reassigned_from: None,
            });
        }
        last = seen.into_iter().last();
    }
    if query.is_moderator {
        let issues: Vec<IssueMeta> = issues.into_values().flatten().collect();
        tell_access(state, target, &issues, &mut items).await?;
    }
    Ok(QuestionPage {
        items,
        next,
        unreadable,
    })
}

/// What a repo's questions are ordered by: an id alone is only unique within its
/// issue.
fn by_age(key: &QuestionKey) -> (&str, u64) {
    (key.id(), key.issue)
}

fn asked_for(question: &IssueQuestion, query: &QuestionsQuery) -> bool {
    let state = match question.state {
        QuestionState::Open => Some(QuestionStateFilter::Open),
        QuestionState::Answered { .. } => Some(QuestionStateFilter::Answered),
        QuestionState::Withdrawn { .. } => Some(QuestionStateFilter::Withdrawn),
        QuestionState::Unknown => None,
    };
    query.to.as_ref().is_none_or(|uid| *uid == question.to.uid) && (query.state.is_none() || query.state == state)
}

/// Sets [`Question::recipient_has_access`] on the open ones; not on those of an
/// issue missing from `issues`, which doesn't say who sees it.
async fn tell_access(
    state: &TrackerState,
    target: &TrackerTarget,
    issues: &[IssueMeta],
    questions: &mut [Question],
) -> Result<()> {
    let issues: HashMap<u64, &IssueMeta> = issues.iter().map(|issue| (issue.number, issue)).collect();
    let asked: BTreeSet<String> = questions
        .iter()
        .filter(|item| item.question.state == QuestionState::Open)
        .map(|item| item.question.to.username.clone())
        .collect();
    let readers: HashMap<String, Option<RepoReader>> = stream::iter(asked)
        .map(|username| async move {
            let reader = state.core.repo_reader(target.uid.as_str(), &username).await?;
            anyhow::Ok((username, reader))
        })
        .buffer_unordered(LOOKUPS_AT_ONCE)
        .try_collect()
        .await?;
    for item in questions {
        let (Some(issue), QuestionState::Open) = (issues.get(&item.key.issue), &item.question.state) else {
            continue;
        };
        let to = &item.question.to;
        let reader = readers.get(&to.username).and_then(Option::as_ref);
        // Under the same name there may be somebody else by now.
        item.recipient_has_access =
            Some(reader.is_some_and(|reader| reader.viewer.uid() == Some(&to.uid) && issue.visible_to(&reader.viewer)));
    }
    Ok(())
}
