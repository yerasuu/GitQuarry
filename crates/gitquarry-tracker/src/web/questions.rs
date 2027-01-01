//! Handlers for the questions on issues.

use super::*;
use crate::domain::issue::questions::{self, Actor, Change, Question, QuestionRef};
use crate::storage::issue_questions::{IssueQuestion, Person, QuestionState};

pub(super) fn person_dto(person: Person) -> QuestionPersonDto {
    QuestionPersonDto {
        username: person.username,
        uid: person.uid,
    }
}

fn question_dto(item: Question) -> QuestionDto {
    QuestionDto {
        recipient_has_access: item.recipient_has_access,
        reassigned_from: item.reassigned_from.map(person_dto),
        ..stored_dto(item.key.issue, item.key.id(), item.question)
    }
}

fn stored_dto(issue: u64, id: &str, question: IssueQuestion) -> QuestionDto {
    QuestionDto {
        id: id.to_string(),
        issue,
        asked_by: person_dto(question.asked_by),
        to: person_dto(question.to),
        body: question.body,
        created_at: question.created_at,
        state: match question.state {
            QuestionState::Open => QuestionStateDto::Open,
            QuestionState::Answered { body, at } => QuestionStateDto::Answered { body, at },
            QuestionState::Withdrawn { by, at } => QuestionStateDto::Withdrawn { by: person_dto(by), at },
            QuestionState::Unknown => QuestionStateDto::Unknown,
        },
        recipient_has_access: None,
        reassigned_from: None,
    }
}

fn listing_response(listed: gitquarry_wire::PartialListing<Question>) -> Response {
    let questions: Vec<_> = listed.items.into_iter().map(question_dto).collect();
    gitquarry_wire::with_unreadable(Json(questions).into_response(), listed.unreadable)
}

fn written(result: Result<Question>) -> Response {
    match result {
        Ok(question) => Json(question_dto(question)).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) fn bad_request(e: &anyhow::Error) -> Box<Response> {
    Box::new(json_error(StatusCode::BAD_REQUEST, e.to_string()))
}

/// The repo and whom the call is for.
pub(super) fn scope(params: &HashMap<String, String>) -> Result<(TrackerTarget, Viewer), Box<Response>> {
    Ok((target_from(params)?, viewer_from(params)?))
}

/// A query that can't be read is refused: ignoring it would answer more than was
/// asked for.
fn query_from(params: &HashMap<String, String>) -> Result<QuestionsQuery, Box<Response>> {
    let Some(raw) = params.get(QUESTIONS_PARAM) else {
        return Ok(QuestionsQuery::default());
    };
    let Ok(query) = serde_json::from_str::<QuestionsQuery>(raw) else {
        return Err(Box::new(json_error(StatusCode::BAD_REQUEST, "invalid questions query")));
    };
    if let Some(uid) = &query.to {
        validate::validate_uid(uid.as_str()).map_err(|e| bad_request(&e))?;
    }
    Ok(query)
}

pub(super) fn question_actor(raw: QuestionActor) -> Result<Actor, Box<Response>> {
    actor_from(&raw.username)?;
    let uid = validate::validate_uid(raw.uid.as_str()).map_err(|e| bad_request(&e))?;
    Ok(Actor {
        person: Person {
            username: raw.username,
            uid,
        },
        is_moderator: raw.is_moderator,
    })
}

/// Somebody named as the one to ask, in the shape every username has.
fn recipient_from(raw: &str) -> Result<&str, Box<Response>> {
    validate::validate_actor(raw).map_err(|_shape| Box::new(json_error(StatusCode::BAD_REQUEST, "invalid username")))
}

pub(super) async fn handler_issue_questions(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let ((target, viewer), query) = match scope(&params).and_then(|scope| Ok((scope, query_from(&params)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    match questions::list(&state, &target, &viewer, number, &query).await {
        Ok(Some(listed)) => listing_response(listed),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_repo_questions(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let ((target, viewer), query) = match scope(&params).and_then(|scope| Ok((scope, query_from(&params)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    match questions::list_in_repo(&state, &target, &viewer, &query).await {
        Ok(page) => Json(QuestionPageDto {
            items: page.items.into_iter().map(question_dto).collect(),
            next: page.next,
            unreadable: page.unreadable,
        })
        .into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_question_ask(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<AskQuestionRequest>,
) -> Response {
    let ((target, viewer), actor) = match scope(&params).and_then(|scope| Ok((scope, question_actor(req.actor)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let to = match recipient_from(&req.to) {
        Ok(to) => to,
        Err(resp) => return *resp,
    };
    if req.dry_run {
        return match questions::preview_ask(&state, &target, &viewer, number, &actor, (to, &req.body), API_LOCALE).await
        {
            Ok(question) => Json(stored_dto(number, "", question)).into_response(),
            Err(e) => error_response(e),
        };
    }
    written(questions::ask(&state, &target, &viewer, number, &actor, (to, &req.body), API_LOCALE).await)
}

pub(super) async fn handler_question_answer(
    State(state): State<Arc<TrackerState>>,
    Path((issue, id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<AnswerQuestionRequest>,
) -> Response {
    let ((target, viewer), actor) = match scope(&params).and_then(|scope| Ok((scope, question_actor(req.actor)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let at = QuestionRef { issue, id: &id };
    if req.dry_run {
        let change = Change::Answer(&req.body);
        return written(questions::preview(&state, &target, &viewer, at, &actor, change, API_LOCALE).await);
    }
    written(questions::answer(&state, &target, &viewer, at, &actor, &req.body, API_LOCALE).await)
}

pub(super) async fn handler_question_withdraw(
    State(state): State<Arc<TrackerState>>,
    Path((issue, id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<WithdrawQuestionRequest>,
) -> Response {
    let ((target, viewer), actor) = match scope(&params).and_then(|scope| Ok((scope, question_actor(req.actor)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let at = QuestionRef { issue, id: &id };
    if req.dry_run {
        let change = Change::Withdraw;
        return written(questions::preview(&state, &target, &viewer, at, &actor, change, API_LOCALE).await);
    }
    written(questions::withdraw(&state, &target, &viewer, at, &actor, API_LOCALE).await)
}

pub(super) async fn handler_question_reassign(
    State(state): State<Arc<TrackerState>>,
    Path((issue, id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<ReassignQuestionRequest>,
) -> Response {
    let ((target, viewer), actor) = match scope(&params).and_then(|scope| Ok((scope, question_actor(req.actor)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let to = match recipient_from(&req.to) {
        Ok(to) => to,
        Err(resp) => return *resp,
    };
    let at = QuestionRef { issue, id: &id };
    if req.dry_run {
        let change = Change::Reassign(to);
        return written(questions::preview(&state, &target, &viewer, at, &actor, change, API_LOCALE).await);
    }
    written(questions::reassign(&state, &target, &viewer, at, &actor, to, API_LOCALE).await)
}
