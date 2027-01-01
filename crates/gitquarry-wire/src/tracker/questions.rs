//! Questions put to one person on an issue, and what core tells tracker of the
//! people they name.

use super::Viewer;
use crate::Uid;
use serde::{Deserialize, Serialize};

/// Open questions one issue may have at once.
pub const MAX_OPEN_QUESTIONS: usize = 20;

/// Questions one issue may have in all. Its page reads every one, and asking and
/// withdrawing over and over would otherwise make each view dearer for good.
pub const MAX_ISSUE_QUESTIONS: usize = 500;

/// Bytes of a question, and of its answer.
pub const MAX_QUESTION_BYTES: usize = 8 * 1024;

/// The most questions one page of a repo's may have.
pub const MAX_QUESTIONS_PAGE: usize = 100;

/// The query parameter that carries a [`QuestionsQuery`], as JSON.
pub const QUESTIONS_PARAM: &str = "questions";

/// Which questions a listing gives, and how much of each.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionsQuery {
    /// Only those put to this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Uid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<QuestionStateFilter>,
    /// Whether whoever asks is `Developer` or above on the repo, as core resolved
    /// it: only they are told [`QuestionDto::recipient_has_access`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_moderator: bool,
    /// The most to give, [`MAX_QUESTIONS_PAGE`] if `None`. Only for the questions
    /// of a whole repo: an issue's are given whole, as [`MAX_ISSUE_QUESTIONS`]
    /// bounds them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// [`QuestionPageDto::next`] of the page before, as `limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionStateFilter {
    Open,
    Answered,
    Withdrawn,
}

/// An account as it was called when it was named. The uid is what tells it from
/// a later one of the same name.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionPersonDto {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub uid: Uid,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuestionStateDto {
    Open,
    /// By [`QuestionDto::to`].
    Answered {
        body: String,
        at: String,
    },
    Withdrawn {
        by: QuestionPersonDto,
        at: String,
    },
    /// Written by a newer tracker than the one that read it.
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionDto {
    /// Unique within the issue; empty only in the dry run of asking.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub issue: u64,
    #[serde(default)]
    pub asked_by: QuestionPersonDto,
    #[serde(default)]
    pub to: QuestionPersonDto,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub state: QuestionStateDto,
    /// On an open question, whether [`Self::to`] can still see the issue. `None`
    /// on any other, and for whoever isn't told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_has_access: Option<bool>,
    /// Who was asked before [`Self::to`], only in the answer to the write that
    /// passed the question on: nothing keeps it. `None` if that changed nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reassigned_from: Option<QuestionPersonDto>,
}

/// `GET /_internal/questions`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionPageDto {
    #[serde(default)]
    pub items: Vec<QuestionDto>,
    /// Where the next page starts, `None` on the last one. A page may hold fewer
    /// than asked for, none even, and not be the last.
    #[serde(default)]
    pub next: Option<String>,
    /// Those that can't be parsed among the ones read for this page, which two
    /// pages may both have read.
    #[serde(default)]
    pub unreadable: usize,
}

/// Who writes, as core resolved them. The uid comes apart from the [`Viewer`],
/// which names nobody for a token that may not see confidential issues.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionActor {
    pub username: String,
    pub uid: Uid,
    /// `Developer` or above on the repo, for a token within its own ceiling.
    #[serde(default)]
    pub is_moderator: bool,
}

/// `POST /_internal/issues/{number}/questions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskQuestionRequest {
    pub actor: QuestionActor,
    /// The username of the one person asked.
    pub to: String,
    pub body: String,
    /// Answers what the write would leave, having checked all that it does,
    /// without storing it.
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /_internal/issues/{number}/questions/{id}/answer`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerQuestionRequest {
    pub actor: QuestionActor,
    pub body: String,
    /// Answers what the write would leave, having checked all that it does,
    /// without storing it.
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /_internal/issues/{number}/questions/{id}/withdraw`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WithdrawQuestionRequest {
    pub actor: QuestionActor,
    /// Answers what the write would leave, having checked all that it does,
    /// without storing it.
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /_internal/issues/{number}/questions/{id}/reassign`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReassignQuestionRequest {
    pub actor: QuestionActor,
    pub to: String,
    /// Answers what the write would leave, having checked all that it does,
    /// without storing it.
    #[serde(default)]
    pub dry_run: bool,
}

/// The answer of core's `GET /_internal/repos/reader`.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct RepoReaderResponse {
    /// `None` for an account that doesn't exist or can't read the repo.
    #[serde(default)]
    pub reader: Option<RepoReader>,
}

/// An account that can read a repo, as somebody else may name it there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoReader {
    /// What it sees when signed in on the web.
    pub viewer: Viewer,
    /// Whether it holds a role on the repo, and doesn't only read it as anybody
    /// or by the account's default permission.
    #[serde(default)]
    pub holds_role: bool,
}
