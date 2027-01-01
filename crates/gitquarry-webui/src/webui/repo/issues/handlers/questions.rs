//! Asking, answering, withdrawing and passing on a question from the issue
//! page. Who may do which is the tracker's to say, by the account's uid.

use super::{is_developer, tracker_unavailable};
use crate::webui::repo::{Purpose, require_unarchived, writable_repo};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo, TrackerLink};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::validate::{self, normalize_newlines, trim_blank_lines};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::questions as t;
use gitquarry_wire::tracker::{
    AnswerQuestionRequest, AskQuestionRequest, MAX_QUESTION_BYTES, QuestionActor, ReassignQuestionRequest,
    TrackerErrorCode, Viewer, WithdrawQuestionRequest,
};

/// A question of an issue, as the forms that act on one name it.
#[derive(serde::Deserialize)]
pub(crate) struct QuestionForm {
    repo: String,
    number: u64,
    question_id: String,
    /// The answer.
    #[serde(default)]
    body: String,
    /// Who it is passed on to.
    #[serde(default)]
    to: String,
    #[serde(default)]
    csrf: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct AskForm {
    repo: String,
    number: u64,
    #[serde(default)]
    to: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    csrf: String,
}

/// A signed-in write on a repo that takes it.
pub(super) struct Write<'a> {
    me: User,
    pub(super) locale: Locale,
    pub(super) repo: ResolvedRepo,
    name: String,
    pub(super) tracker: &'a TrackerLink,
    pub(super) viewer: Viewer,
    pub(super) actor: QuestionActor,
    /// The issue's page.
    pub(super) page: String,
}

impl<'a> Write<'a> {
    pub(super) async fn open(
        ctx: &'a AppContext,
        headers: &HeaderMap,
        repo: &str,
        number: u64,
        csrf: &str,
    ) -> Result<Result<Self, Box<Response>>, AppError> {
        let me = match require_login(ctx, headers, &format!("/{}", url_encode(repo))).await {
            Ok(me) => me,
            Err(resp) => return Ok(Err(resp)),
        };
        require_csrf(headers, csrf)?;
        let locale = effective_locale(ctx, headers).await;
        let name = validate::sanitize_path(repo).map_err(AppError::bad_request)?;
        let repo = writable_repo(ctx, headers, &name, Purpose::View, locale).await?;
        require_unarchived(&repo.config, locale)?;
        let Some(tracker) = &ctx.tracker else {
            return Err(tracker_unavailable(locale));
        };
        let viewer = tracker_client::viewer_for(ctx, &me, &repo.resolved).await?;
        let actor = QuestionActor {
            username: me.username.clone(),
            uid: me.uid.clone(),
            is_moderator: is_developer(ctx, &me, &name).await?,
        };
        let page = repo_link(&name, "issue", "").number(number).to_string();
        Ok(Ok(Write {
            me,
            locale,
            repo: repo.resolved,
            name,
            tracker,
            viewer,
            actor,
            page,
        }))
    }

    pub(super) async fn record(&self, ctx: &AppContext, action: &str, number: u64, detail: &str) {
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &self.me.username,
            action,
            &format!("{}#{number}", self.name),
            Some(detail.to_string()),
        )
        .await;
    }

    /// `body` without its blank edges, or why it can't be stored.
    fn text<'b>(&self, body: &'b str) -> Result<&'b str, anyhow::Error> {
        let body = trim_blank_lines(body);
        let refusal = if body.trim().is_empty() {
            t::empty_text(self.locale)
        } else if body.len() > MAX_QUESTION_BYTES {
            t::text_too_long(self.locale, MAX_QUESTION_BYTES)
        } else if validate::validate_text_body(body).is_err() {
            t::invalid_text(self.locale)
        } else {
            return Ok(body);
        };
        Err(anyhow::anyhow!("{refusal}"))
    }

    /// `to` as a username, or the refusal tracker gives for one it can't ask.
    fn recipient<'b>(&self, to: &'b str) -> Result<&'b str, anyhow::Error> {
        let to = to.trim();
        access::validate_username(to).map_err(|_| anyhow::anyhow!("{}", t::invalid_recipient(self.locale, to)))?;
        Ok(to)
    }

    /// What tracker refused for something the reader can put right goes back to
    /// the issue, in the reader's language; `invalid` is what a 400 means here.
    fn refused(&self, headers: &HeaderMap, invalid: Option<String>, e: anyhow::Error) -> AppError {
        let refusal = e.downcast_ref::<tracker_client::TrackerRefusal>();
        let told = match refusal.map(|refusal| (refusal.status, refusal.code)) {
            Some((StatusCode::BAD_REQUEST, _)) => invalid,
            Some((StatusCode::CONFLICT, Some(TrackerErrorCode::EditConflict))) => Some(t::no_longer_open(self.locale)),
            Some((StatusCode::CONFLICT, Some(TrackerErrorCode::LimitReached))) => Some(t::too_many(self.locale)),
            _ => None,
        };
        match told {
            Some(told) => AppError::flash_back(headers, &self.page, anyhow::anyhow!("{told}")),
            None => tracker_client::app_error(e),
        }
    }
}

fn question_id(id: &str) -> Result<&str, AppError> {
    crate::validate::validate_comment_id(id).map_err(AppError::bad_request)?;
    Ok(id)
}

pub(crate) async fn handler_question_ask_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<AskForm>,
) -> Result<Response, AppError> {
    let write = match Write::open(&ctx, &headers, &form.repo, form.number, &form.csrf).await? {
        Ok(write) => write,
        Err(resp) => return Ok(*resp),
    };
    let body = normalize_newlines(&form.body);
    // A cut question must not come back as if it were the whole of it.
    let typed = |e: AppError| {
        let whole = (body.chars().count() <= 256).then_some(("question_body", &*body));
        let mut fields = vec![("question_to", form.to.as_str())];
        fields.extend(whole);
        e.keeping(&headers, &fields)
    };
    let back = |e: anyhow::Error| typed(AppError::flash_back(&headers, &write.page, e));
    let request = AskQuestionRequest {
        actor: write.actor.clone(),
        to: write.recipient(&form.to).map_err(back)?.to_string(),
        body: write.text(&body).map_err(back)?.to_string(),
        dry_run: false,
    };
    let question = tracker_client::ask_question(
        &ctx,
        write.tracker,
        &write.repo.uid,
        &write.viewer,
        form.number,
        &request,
    )
    .await
    .map_err(|e| {
        let invalid = t::invalid_recipient(write.locale, &request.to);
        typed(write.refused(&headers, Some(invalid), e))
    })?;
    let detail = format!("question {} to {}", question.id, question.to.username);
    write.record(&ctx, "issue.question.ask", form.number, &detail).await;
    Ok(Redirect::to(&format!("{}#question-{}", write.page, question.id)).into_response())
}

pub(crate) async fn handler_question_answer_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<QuestionForm>,
) -> Result<Response, AppError> {
    let write = match Write::open(&ctx, &headers, &form.repo, form.number, &form.csrf).await? {
        Ok(write) => write,
        Err(resp) => return Ok(*resp),
    };
    let id = question_id(&form.question_id)?;
    let body = normalize_newlines(&form.body);
    let field = format!("answer_{id}");
    let typed = |e: AppError| {
        if body.chars().count() <= 256 {
            e.keeping(&headers, &[(field.as_str(), &*body)])
        } else {
            e
        }
    };
    let request = AnswerQuestionRequest {
        actor: write.actor.clone(),
        body: write
            .text(&body)
            .map_err(|e| typed(AppError::flash_back(&headers, &write.page, e)))?
            .to_string(),
        dry_run: false,
    };
    let at = (form.number, id);
    tracker_client::answer_question(write.tracker, &write.repo.uid, &write.viewer, at, &request)
        .await
        .map_err(|e| typed(write.refused(&headers, None, e)))?;
    write
        .record(&ctx, "issue.question.answer", form.number, &format!("question {id}"))
        .await;
    Ok(Redirect::to(&format!("{}#question-{id}", write.page)).into_response())
}

pub(crate) async fn handler_question_withdraw_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<QuestionForm>,
) -> Result<Response, AppError> {
    let write = match Write::open(&ctx, &headers, &form.repo, form.number, &form.csrf).await? {
        Ok(write) => write,
        Err(resp) => return Ok(*resp),
    };
    let id = question_id(&form.question_id)?;
    let request = WithdrawQuestionRequest {
        actor: write.actor.clone(),
        dry_run: false,
    };
    let at = (form.number, id);
    tracker_client::withdraw_question(write.tracker, &write.repo.uid, &write.viewer, at, &request)
        .await
        .map_err(|e| write.refused(&headers, None, e))?;
    write
        .record(&ctx, "issue.question.withdraw", form.number, &format!("question {id}"))
        .await;
    Ok(Redirect::to(&format!("{}#question-{id}", write.page)).into_response())
}

pub(crate) async fn handler_question_reassign_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<QuestionForm>,
) -> Result<Response, AppError> {
    let write = match Write::open(&ctx, &headers, &form.repo, form.number, &form.csrf).await? {
        Ok(write) => write,
        Err(resp) => return Ok(*resp),
    };
    let id = question_id(&form.question_id)?;
    let field = format!("reassign_{id}");
    let typed = |e: AppError| e.keeping(&headers, &[(field.as_str(), form.to.as_str())]);
    let request = ReassignQuestionRequest {
        actor: write.actor.clone(),
        to: write
            .recipient(&form.to)
            .map_err(|e| typed(AppError::flash_back(&headers, &write.page, e)))?
            .to_string(),
        dry_run: false,
    };
    let at = (form.number, id);
    let question = tracker_client::reassign_question(write.tracker, &write.repo.uid, &write.viewer, at, &request)
        .await
        .map_err(|e| {
            let invalid = t::invalid_recipient(write.locale, &request.to);
            typed(write.refused(&headers, Some(invalid), e))
        })?;
    if let Some(before) = question.reassigned_from {
        let to = &question.to.username;
        let detail = format!("question {id} from {} ({}) to {to}", before.username, before.uid);
        write
            .record(&ctx, "issue.question.reassign", form.number, &detail)
            .await;
    }
    Ok(Redirect::to(&format!("{}#question-{id}", write.page)).into_response())
}
