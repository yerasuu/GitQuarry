//! Questions put to one person on an issue, one object each:
//! `issue-questions/<issue>-<id>`. Apart from the issue, so that answering one
//! never races an edit of it. Whether a question may be told of is its issue's
//! to say ([`super::issues::IssueMeta::visible_to`]): nothing here checks it,
//! nor does the object hold it.

use crate::storage::issue_entries::{self, EntryKey};
use crate::storage::scan::{Undecodable, read_entries};
use crate::storage::{REPOS_PREFIX, hard_delete, require_reader_floor};
use anyhow::{Result, bail};
use gitquarry_config::QUESTION_READER_FLOOR;
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, Collection};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};

/// An account. The uid decides, since a name passes to whoever takes it after
/// its account is deleted; the name is what a reader is shown.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub uid: Uid,
}

/// Variants are only ever added; one this build doesn't know reads as
/// [`Self::Unknown`], which nothing can be done to.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuestionState {
    Open,
    /// By [`IssueQuestion::to`].
    Answered {
        body: String,
        at: String,
    },
    Withdrawn {
        by: Person,
        at: String,
    },
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueQuestion {
    #[serde(default)]
    pub asked_by: Person,
    #[serde(default)]
    pub to: Person,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub state: QuestionState,
    /// As [`super::issues::IssueComment::unsettled`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsettled: bool,
}

/// Where a question is.
pub type QuestionKey = EntryKey;

fn collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issue-questions")).without_history()
}

/// Where every question of the repo is, each issue's oldest first. Costs one
/// listing and reads no object.
pub async fn list_keys(backend: &dyn Backend, uid: &Uid) -> Result<Vec<QuestionKey>> {
    issue_entries::list_keys(&collection(uid), backend).await
}

#[derive(Debug, Default)]
pub struct ReadQuestions {
    /// In the order of the keys asked for.
    pub questions: Vec<(QuestionKey, IssueQuestion)>,
    /// Those that were decrypted but can't be parsed.
    pub unreadable: usize,
}

/// The questions at `keys`; one deleted meanwhile is left out.
///
/// # Errors
///
/// The first one that can't be read or decrypted.
pub async fn read(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, keys: &[QuestionKey]) -> Result<ReadQuestions> {
    let names = keys.iter().map(QuestionKey::name).collect();
    let what = "issue question";
    let found = read_entries(&collection(uid), names, backend, cipher, uid, what, Undecodable::Skip).await?;
    Ok(ReadQuestions {
        questions: found
            .items
            .into_iter()
            .filter_map(|(name, question, _etag)| Some((QuestionKey::parse(&name)?, question)))
            .collect(),
        unreadable: found.undecodable.len(),
    })
}

/// The question at `key` and its etag; `None` if there is none.
pub async fn get(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    key: &QuestionKey,
) -> Result<(Option<IssueQuestion>, Option<String>)> {
    collection(uid).get(backend, cipher, &key.name()).await
}

/// Compare-and-swap write; `None` for `expected_etag` only creates.
///
/// # Errors
///
/// The bucket failed, or a release that knows nothing of questions can still
/// open it. Nothing was written in the latter case.
pub async fn put(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    key: &QuestionKey,
    question: &IssueQuestion,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    require_reader_floor(backend, cipher, QUESTION_READER_FLOOR, "question on an issue").await?;
    collection(uid)
        .put(backend, cipher, &key.name(), question, expected_etag)
        .await
}

/// Stores a new question on `issue` and gives where.
///
/// # Errors
///
/// As [`put`].
pub async fn add(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    issue: u64,
    question: &IssueQuestion,
) -> Result<QuestionKey> {
    let key = EntryKey::generate(issue)?;
    match put(backend, cipher, uid, &key, question, None).await? {
        Cas::Ok => Ok(key),
        Cas::Conflict => bail!("key collision writing an issue question (nanos+random collision, extremely unlikely)"),
    }
}

/// Deletes a question for good, for one that shouldn't have been stored.
///
/// # Errors
///
/// It is still there, or whether it is couldn't be told.
pub async fn remove(backend: &dyn Backend, uid: &Uid, key: &QuestionKey) -> Result<()> {
    hard_delete(backend, &collection(uid).key(&key.name())?).await
}
