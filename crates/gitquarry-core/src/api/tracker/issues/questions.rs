use super::{IssueNumber, NoFields, answer, invalid, no_such_issue, segment};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::{Gate, tracker_error};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::tracker_client;
use crate::validate;
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{
    AnswerQuestionRequest, AskQuestionRequest, MAX_QUESTION_BYTES, QuestionActor, QuestionDto, QuestionStateDto,
    QuestionStateFilter, QuestionsQuery, ReassignQuestionRequest, WithdrawQuestionRequest,
};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::sync::Arc;

/// One question as the API answers it. Names people by username alone, as an
/// issue does; whether one is put to the token's owner is what `?to=me` says,
/// since a name may have passed to another account.
#[derive(Debug, Serialize)]
struct QuestionBody {
    /// `None` only in the dry run of asking.
    id: Option<String>,
    issue: u64,
    asked_by: String,
    to: String,
    body: String,
    created_at: String,
    state: &'static str,
    answer: Option<AnswerBody>,
    withdrawn: Option<WithdrawnBody>,
    recipient_has_access: Option<bool>,
}

#[derive(Debug, Serialize)]
struct AnswerBody {
    body: String,
    created_at: String,
}

#[derive(Debug, Serialize)]
struct WithdrawnBody {
    by: String,
    at: String,
}

impl From<QuestionDto> for QuestionBody {
    fn from(question: QuestionDto) -> Self {
        let (state, answer, withdrawn) = match question.state {
            QuestionStateDto::Open => ("open", None, None),
            QuestionStateDto::Answered { body, at } => ("answered", Some(AnswerBody { body, created_at: at }), None),
            QuestionStateDto::Withdrawn { by, at } => ("withdrawn", None, Some(WithdrawnBody { by: by.username, at })),
            QuestionStateDto::Unknown => ("unknown", None, None),
        };
        QuestionBody {
            id: (!question.id.is_empty()).then_some(question.id),
            issue: question.issue,
            asked_by: question.asked_by.username,
            to: question.to.username,
            body: question.body,
            created_at: question.created_at,
            state,
            answer,
            withdrawn,
            recipient_has_access: question.recipient_has_access,
        }
    }
}

fn no_such_question() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such question on this issue")
        .with_hint("list the issue's questions with `GET /_api/v1/repos/{uid}/issues/{number}/questions`")
}

/// The `{question_id}` segment, which the tracker mints in the shape of a
/// comment's.
pub(in crate::api) struct QuestionId(Option<String>);

impl QuestionId {
    fn get(self) -> Result<String, ApiError> {
        self.0.ok_or_else(no_such_question)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for QuestionId {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let valid = |raw: &str| validate::validate_issue_comment_id(raw).is_ok();
        Ok(QuestionId(segment(parts, state, "question_id", valid).await))
    }
}

fn is_moderator(gate: &Gate<'_>) -> bool {
    gate.permission >= Permission::Developer
}

/// Who writes, by the account's uid: [`Gate::viewer`] names nobody for a token
/// without the permission for confidential issues.
fn actor(gate: &Gate<'_>, principal: &ApiPrincipal) -> QuestionActor {
    QuestionActor {
        username: gate.actor(principal).to_string(),
        uid: principal.user().uid.clone(),
        is_moderator: is_moderator(gate),
    }
}

/// `?state=` and `?to=`, checked at the edge, and what tells one combination of
/// them from another in a cursor.
fn filters(
    query: Option<&str>,
    gate: &Gate<'_>,
    principal: &ApiPrincipal,
) -> Result<(QuestionsQuery, String), ApiError> {
    let mut asked = QuestionsQuery {
        is_moderator: is_moderator(gate),
        ..QuestionsQuery::default()
    };
    let mut state = String::new();
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "state" => {
                asked.state = match value.as_ref() {
                    "all" => None,
                    "open" => Some(QuestionStateFilter::Open),
                    "answered" => Some(QuestionStateFilter::Answered),
                    "withdrawn" => Some(QuestionStateFilter::Withdrawn),
                    _ => {
                        return Err(ApiError::new(
                            ErrorCode::InvalidParameter,
                            "`state` must be `open`, `answered`, `withdrawn` or `all`",
                        ));
                    }
                };
                state = value.into_owned();
            }
            "to" if value == "me" => asked.to = Some(principal.user().uid.clone()),
            "to" => {
                return Err(ApiError::new(ErrorCode::InvalidParameter, "`to` must be `me`")
                    .with_hint("omit it for the questions put to anybody"));
            }
            _ => {}
        }
    }
    let narrowed = format!("{state}:{}", asked.to.is_some());
    Ok((asked, narrowed))
}

/// `GET /_api/v1/repos/{uid}/issues/{number}/questions[?state=&to=me]`: one page
/// of the questions on the issue, oldest first.
pub(in crate::api) async fn list_questions(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    page: PageRequest,
    uri: Uri,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let number = number.get()?;
    let (query, narrowed) = filters(uri.query(), &gate, &principal)?;
    let repo_uid = &gate.target.resolved.uid;
    let token = &principal.token().uid;
    let scope = format!("issues.questions:{token}:{repo_uid}:{number}:{narrowed}");
    let skip = page
        .position(&ctx.cipher, &scope)?
        .map(|position| {
            position
                .parse::<usize>()
                .map_err(|_| ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing"))
        })
        .transpose()?
        .unwrap_or(0);
    let listed = tracker_client::issue_questions(gate.link, repo_uid, &gate.viewer, number, &query)
        .await
        .map_err(|e| tracker_error(&e))?
        .ok_or_else(no_such_issue)?;
    let total = listed.items.len();
    let end = skip.saturating_add(page.limit()).min(total);
    let next_cursor = (end < total)
        .then(|| cursor::seal(&ctx.cipher, &scope, &end.to_string()))
        .transpose()?;
    let items: Vec<QuestionBody> = listed
        .items
        .into_iter()
        .skip(skip)
        .take(page.limit())
        .map(QuestionBody::from)
        .collect();
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable: listed.unreadable,
    })
    .into_response())
}

/// `GET /_api/v1/repos/{uid}/questions[?state=&to=me]`: one page of the questions
/// on every issue that the token sees, newest first. The tracker reads only so many
/// for one, so a page can hold fewer than `limit` and still have a `next_cursor`.
pub(in crate::api) async fn list_repo_questions(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    page: PageRequest,
    uri: Uri,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let (mut query, narrowed) = filters(uri.query(), &gate, &principal)?;
    let repo_uid = &gate.target.resolved.uid;
    let scope = format!("questions:{}:{repo_uid}:{narrowed}", principal.token().uid);
    query.after = page.position(&ctx.cipher, &scope)?;
    query.limit = Some(page.limit());
    let listed = tracker_client::repo_questions(gate.link, repo_uid, &gate.viewer, &query)
        .await
        .map_err(|e| tracker_error(&e))?;
    let next_cursor = listed
        .next
        .map(|next| cursor::seal(&ctx.cipher, &scope, &next))
        .transpose()?;
    let items: Vec<QuestionBody> = listed.items.into_iter().map(QuestionBody::from).collect();
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable: listed.unreadable,
    })
    .into_response())
}

/// The text of a question or an answer without its blank edges: not empty, at most
/// [`MAX_QUESTION_BYTES`].
fn text(body: &str) -> Result<String, ApiError> {
    let body = validate::trim_blank_lines(body);
    if body.trim().is_empty() {
        return Err(ApiError::new(ErrorCode::InvalidParameter, "`body` must not be empty"));
    }
    if body.len() > MAX_QUESTION_BYTES {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`body` must be at most {MAX_QUESTION_BYTES} bytes"),
        ));
    }
    validate::validate_text_body(body).map_err(|e| invalid("body", &e))?;
    Ok(body.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskInput {
    to: String,
    body: String,
}

/// `POST /_api/v1/repos/{uid}/issues/{number}/questions`: puts a question to one
/// person, as the token's owner. Gives that person access to nothing. The tracker
/// holds whoever isn't a developer to being the issue's author or an assignee, by
/// the account's uid, as on the web.
pub(in crate::api) async fn ask_question(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open_for_reader(&ctx, &principal, uid).await?;
    let number = number.get()?;
    let (ctx, principal, gate) = (&*ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            gate.target.require_unarchived()?;
            let input: AskInput = parse(&body)?;
            let request = AskQuestionRequest {
                actor: actor(gate, principal),
                to: input.to,
                body: text(&input.body)?,
                dry_run: mode == Mode::DryRun,
            };
            let repo_uid = &gate.target.resolved.uid;
            let question = tracker_client::ask_question(ctx, gate.link, repo_uid, &gate.viewer, number, &request)
                .await
                .map_err(|e| tracker_error(&e))?;
            if mode == Mode::DryRun {
                return Ok(Json(QuestionBody::from(question)).into_response());
            }
            let detail = format!("question {} to {}", question.id, question.to.username);
            gate.record(
                ctx,
                principal,
                "issue.question.ask",
                &format!("#{number}"),
                Some(detail),
            )
            .await;
            answer(StatusCode::CREATED, &QuestionBody::from(question), None)
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerInput {
    body: String,
}

/// `POST /_api/v1/repos/{uid}/issues/{number}/questions/{question_id}/answer`: for
/// the person asked alone; the tracker holds the token's owner to being them.
pub(in crate::api) async fn answer_question(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    id: QuestionId,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open_for_reader(&ctx, &principal, uid).await?;
    let (number, id) = (number.get()?, id.get()?);
    let (ctx, principal, gate, id) = (&*ctx, &principal, &gate, &id);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            gate.target.require_unarchived()?;
            let input: AnswerInput = parse(&body)?;
            let request = AnswerQuestionRequest {
                actor: actor(gate, principal),
                body: text(&input.body)?,
                dry_run: mode == Mode::DryRun,
            };
            let repo_uid = &gate.target.resolved.uid;
            let question =
                tracker_client::answer_question(gate.link, repo_uid, &gate.viewer, (number, id), &request).await;
            let question = question.map_err(|e| tracker_error(&e))?;
            if mode == Mode::Apply {
                let detail = Some(format!("question {id}"));
                gate.record(ctx, principal, "issue.question.answer", &format!("#{number}"), detail)
                    .await;
            }
            Ok(Json(QuestionBody::from(question)).into_response())
        })
        .await;
    Ok(response)
}

/// `POST /_api/v1/repos/{uid}/issues/{number}/questions/{question_id}/withdraw`:
/// closes an open question without an answer. The tracker holds whoever isn't a
/// developer to having asked it.
pub(in crate::api) async fn withdraw_question(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    id: QuestionId,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open_for_reader(&ctx, &principal, uid).await?;
    let (number, id) = (number.get()?, id.get()?);
    let (ctx, principal, gate, id) = (&*ctx, &principal, &gate, &id);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            gate.target.require_unarchived()?;
            parse::<NoFields>(&body)?;
            let request = WithdrawQuestionRequest {
                actor: actor(gate, principal),
                dry_run: mode == Mode::DryRun,
            };
            let repo_uid = &gate.target.resolved.uid;
            let question =
                tracker_client::withdraw_question(gate.link, repo_uid, &gate.viewer, (number, id), &request).await;
            let question = question.map_err(|e| tracker_error(&e))?;
            if mode == Mode::Apply {
                let detail = Some(format!("question {id}"));
                gate.record(ctx, principal, "issue.question.withdraw", &format!("#{number}"), detail)
                    .await;
            }
            Ok(Json(QuestionBody::from(question)).into_response())
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReassignInput {
    to: String,
}

/// `POST /_api/v1/repos/{uid}/issues/{number}/questions/{question_id}/reassign`:
/// passes an open question on to somebody else. The question doesn't keep who it
/// was put to before, so the audit entry does, by uid too: the name may pass to
/// another account.
pub(in crate::api) async fn reassign_question(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    id: QuestionId,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let (number, id) = (number.get()?, id.get()?);
    let (ctx, principal, gate, id) = (&*ctx, &principal, &gate, &id);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            gate.target.require_unarchived()?;
            let input: ReassignInput = parse(&body)?;
            let request = ReassignQuestionRequest {
                actor: actor(gate, principal),
                to: input.to,
                dry_run: mode == Mode::DryRun,
            };
            let repo_uid = &gate.target.resolved.uid;
            let question =
                tracker_client::reassign_question(gate.link, repo_uid, &gate.viewer, (number, id), &request).await;
            let mut question = question.map_err(|e| tracker_error(&e))?;
            let before = question.reassigned_from.take();
            if let (Mode::Apply, Some(before)) = (mode, before) {
                let to = &question.to.username;
                let detail = format!("question {id} from {} ({}) to {to}", before.username, before.uid);
                let target = format!("#{number}");
                gate.record(ctx, principal, "issue.question.reassign", &target, Some(detail))
                    .await;
            }
            Ok(Json(QuestionBody::from(question)).into_response())
        })
        .await;
    Ok(response)
}
