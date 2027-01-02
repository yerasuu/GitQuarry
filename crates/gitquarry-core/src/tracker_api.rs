//! Loopback-only `/_internal/*` API — what a `gitquarry-tracker` process
//! calls into core for (`docs/tracker-binary-split-concept.md`). Its own
//! listener, apart from federation's [`crate::internal_api`]: each optional
//! module has its own `internal_bind`/`internal_token` pair, so either can be
//! configured without the other and neither ever gets the other's routes.
//! Registered only when `[tracker]` is present in `gitquarry.toml`
//! (`config::TrackerSection`); bound to `internal_bind` (loopback unless
//! `allow_non_loopback = true`; config load refuses anything else) and, defense in depth, every
//! request must also carry the shared secret in the `X-Internal-Token`
//! header matching `internal_token` — the same secret
//! `gitquarry-tracker.toml` is manually configured with.
//!
//! Tracker never receives a [`crate::auth::entities::Permission`] or
//! [`crate::auth::entities::User`] over this API, only which account holds a
//! name ([`gitquarry_wire::tracker::NamedAccount`]): every access decision is
//! made here, in core, the source of truth, never cached or re-derived on
//! tracker's side.

use crate::app::{AppContext, REQUEST_BACKEND};
use crate::auth::access;
use crate::auth::entities::User;
use crate::domain;
use crate::storage;
use crate::storage::uid::Uid;
use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use gitquarry_wire::ipc::AcceptedTokens;
use gitquarry_wire::ipc::{json_error, json_response};
use gitquarry_wire::tracker::{
    MAX_ISSUE_MUTES, MAX_NOTICE_RECIPIENTS, NoticesRequest, NoticesResponse, RepoReader, RepoReaderResponse, RepoState,
};
use gitquarry_wire::without_contents;
use s3db::Entity;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;

pub async fn run_server(bind: &str, ctx: Arc<AppContext>, accepted: AcceptedTokens) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding the internal API to {bind}"))?;
    serve(listener, ctx, accepted).await
}

/// [`run_server`] on a listener the caller already bound, so a caller that
/// needs the port first (an ephemeral one) never releases it before serving.
pub async fn serve(listener: tokio::net::TcpListener, ctx: Arc<AppContext>, accepted: AcceptedTokens) -> Result<()> {
    let accepted = Arc::new(accepted);
    let app = router(ctx).layer(axum::middleware::from_fn(move |req, next| {
        let accepted = Arc::clone(&accepted);
        async move { gitquarry_wire::ipc::require_internal_token(&accepted, req, next).await }
    }));
    axum::serve(listener, app)
        .await
        .context("the internal API server failed")
}

fn router(ctx: Arc<AppContext>) -> Router {
    Router::new()
        .route("/_internal/repos/labels", get(handler_repo_labels))
        .route("/_internal/repos/workflow-states", get(handler_repo_workflow_states))
        .route("/_internal/repos/issue-fields", get(handler_repo_issue_fields))
        .route("/_internal/repos/reader", get(handler_repo_reader))
        .route("/_internal/repos/state", get(handler_repo_state))
        .route("/_internal/users/exists", get(handler_user_exists))
        .route("/_internal/users/account", get(handler_user_account))
        .route("/_internal/tracker/merge-request", get(handler_tracker_merge_request))
        .route("/_internal/tracker/event", post(handler_tracker_event))
        .route("/_internal/tracker/notices", post(handler_tracker_notices))
        // Tracker sends an event only once: a drain waits for the one it is sending.
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&ctx),
            crate::finish_writes::middleware,
        ))
        .with_state(ctx)
}

/// A read that failed (decrypt, corruption, the backend) is a 500, never the
/// 404/`false` of an object that isn't there: tracker would otherwise reject
/// a real label or assignee as unknown and hide the fault. The cause stays
/// in core's log, not in the response.
fn storage_failure(what: &str, error: &anyhow::Error) -> Response {
    tracing::error!(target: "gitquarry_core::tracker_api", error = %without_contents(error), "{what} failed");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{what} failed"))
}

/// The config of the repo `uid`, `None` also for a soft-deleted one: it is
/// kept for a restore and answers as if it weren't there.
async fn find_live_config(ctx: &AppContext, uid: &str) -> Result<Option<storage::entities::RepoConfig>> {
    let found = storage::settings::find_repo_config(ctx.backend().as_ref(), uid, &ctx.cipher).await?;
    Ok(found
        .map(|(config, _etag)| config)
        .filter(|config| config.deleted_at.is_none()))
}

#[derive(Serialize)]
struct RepoLabelsResponse {
    labels: Vec<String>,
    /// Same labels, same order, with their colour. `labels` stays so a
    /// tracker built before colours existed keeps reading the names.
    colors: Vec<gitquarry_wire::tracker::RepoLabelColor>,
}

/// `GET /_internal/repos/labels?uid=` — `gitquarry-tracker`'s label-name
/// vocabulary check at issue-edit time (`domain::issue::edit` used to read
/// `target.remote.get_repo_config().await?.labels` directly when tracker was
/// still in-process; this is that same read, now over the loopback).
async fn handler_repo_labels(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(uid) = params.get("uid") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?uid=");
    };
    match find_live_config(&ctx, uid).await {
        Ok(Some(config)) => json_response(
            StatusCode::OK,
            &RepoLabelsResponse {
                labels: config.labels.iter().map(|l| l.name.clone()).collect(),
                colors: config
                    .labels
                    .into_iter()
                    .map(|l| gitquarry_wire::tracker::RepoLabelColor {
                        name: l.name,
                        color: l.color,
                    })
                    .collect(),
            },
        ),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such repo"),
        Err(e) => storage_failure("reading the repo config", &e),
    }
}

#[derive(Serialize)]
struct RepoWorkflowStatesResponse<'a> {
    states: &'a [storage::entities::WorkflowState],
}

/// `GET /_internal/repos/workflow-states?uid=` — the states tracker
/// validates a transition against and derives open/closed from. Always the
/// effective list: a repo that never edited its workflow answers the
/// default pair, so tracker never needs to know an empty list's meaning.
async fn handler_repo_workflow_states(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(uid) = params.get("uid") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?uid=");
    };
    match find_live_config(&ctx, uid).await {
        Ok(Some(config)) => json_response(
            StatusCode::OK,
            &RepoWorkflowStatesResponse {
                states: &config.effective_workflow_states(),
            },
        ),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such repo"),
        Err(e) => storage_failure("reading the repo config", &e),
    }
}

/// `GET /_internal/repos/issue-fields?uid=` — the priorities and kinds
/// tracker validates an issue's fields against and sorts priorities by.
/// Effective lists, like the workflow states above.
async fn handler_repo_issue_fields(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(uid) = params.get("uid") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?uid=");
    };
    match find_live_config(&ctx, uid).await {
        Ok(Some(config)) => json_response(
            StatusCode::OK,
            &gitquarry_wire::tracker::IssueFieldChoices {
                priorities: config.effective_issue_priorities().into_owned(),
                kinds: config.effective_issue_kinds().into_owned(),
            },
        ),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such repo"),
        Err(e) => storage_failure("reading the repo config", &e),
    }
}

#[derive(Serialize)]
struct UserExistsResponse {
    exists: bool,
}

/// `GET /_internal/users/exists?username=&uid=` — `gitquarry-tracker`'s
/// assignee check at issue-edit time. With `uid`, `exists` is true only for
/// an account that holds a grant on that repo (see
/// [`access::holds_repo_grant`]), so a missing account and one with no stake
/// in the repo answer alike and an issue author can't probe usernames
/// through the assignee field. Nobody holds one on a deleted repo. Without `uid` it is plain existence.
async fn handler_user_exists(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(username) = params.get("username") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?username=");
    };
    let user = match access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await {
        Ok((user, _)) => user,
        Err(e) => return storage_failure("reading the user", &e),
    };
    let Some(user) = user else {
        return json_response(StatusCode::OK, &UserExistsResponse { exists: false });
    };
    let Some(uid) = params.get("uid") else {
        return json_response(StatusCode::OK, &UserExistsResponse { exists: true });
    };
    let config = match find_live_config(&ctx, uid).await {
        Ok(Some(config)) => config,
        Ok(None) => return json_response(StatusCode::OK, &UserExistsResponse { exists: false }),
        Err(e) => return storage_failure("reading the repo config", &e),
    };
    let uid = Uid::from(uid.clone());
    match access::holds_repo_grant(ctx.backend().as_ref(), &ctx.cipher, &user, &config.full_name, &uid).await {
        Ok(exists) => json_response(StatusCode::OK, &UserExistsResponse { exists }),
        Err(e) => storage_failure("reading the repo's groups", &e),
    }
}

/// `GET /_internal/repos/reader?uid=&username=` — who tracker may address a
/// question on an issue to, and whether somebody already asked still sees it.
/// An account that doesn't exist, one that can't read the repo and any on a
/// repo that is gone answer alike, so naming people tells nothing of them.
async fn handler_repo_reader(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (Some(uid), Some(username)) = (params.get("uid"), params.get("username")) else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?uid= or ?username=");
    };
    match find_reader(&ctx, uid, username).await {
        Ok(reader) => json_response(StatusCode::OK, &RepoReaderResponse { reader }),
        Err(e) => storage_failure("reading who can read the repo", &e),
    }
}

async fn find_reader(ctx: &AppContext, uid: &str, username: &str) -> Result<Option<RepoReader>> {
    // No account has such a name, and reading one would fail instead of finding none.
    if access::validate_username(username).is_err() || User::COLLECTION.key(username).is_err() {
        return Ok(None);
    }
    let backend = ctx.backend();
    let (Some(user), _etag) = access::get_user(backend.as_ref(), &ctx.cipher, username).await? else {
        return Ok(None);
    };
    let Some(config) = find_live_config(ctx, uid).await? else {
        return Ok(None);
    };
    let uid = Uid::from(uid.to_string());
    access::repo_reader(backend.as_ref(), &ctx.cipher, &user, &uid, &config).await
}

/// `GET /_internal/repos/state?uid=`: what tracker asks before every write. Read
/// past this process's cache, since another one may have just archived the repo.
async fn handler_repo_state(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(uid) = params.get("uid") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?uid=");
    };
    let config = REQUEST_BACKEND
        .scope(ctx.latest_backend(), find_live_config(&ctx, uid))
        .await;
    match config {
        Ok(Some(config)) => json_response(
            StatusCode::OK,
            &RepoState {
                archived: config.archived,
            },
        ),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such repo"),
        Err(e) => storage_failure("reading the repo config", &e),
    }
}

#[derive(Serialize)]
struct UserAccountResponse {
    account: Option<gitquarry_wire::tracker::NamedAccount>,
}

/// `GET /_internal/users/account?username=`: the account whose name that is now,
/// for tracker to store with a confidential issue, since a name can pass to
/// somebody else. `account` is `null` if there is none.
async fn handler_user_account(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(username) = params.get("username") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?username=");
    };
    match access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await {
        Ok((user, _etag)) => {
            let account = user.map(|user| gitquarry_wire::tracker::NamedAccount {
                uid: user.uid,
                created_at: user.created_at,
                vouched_since: user.vouched_since,
            });
            json_response(StatusCode::OK, &UserAccountResponse { account })
        }
        Err(e) => storage_failure("reading the user", &e),
    }
}

/// `GET /_internal/tracker/merge-request?uid=&number=` — `gitquarry-tracker`'s
/// own MR lookup, uid-keyed (tracker only ever has a uid, never a repo
/// name) and visibility-unfiltered, same posture
/// [`crate::internal_api::handler_authorize`]'s own doc comment establishes: an internal trusted caller, not a public listing.
/// A soft-deleted repo has no merge requests until it is restored.
/// Feeds both the "closes #N" auto-close text parse (title+description) and
/// the board MR-card existence check.
async fn handler_tracker_merge_request(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(uid) = params.get("uid") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?uid=");
    };
    let Some(number) = params.get("number").and_then(|s| s.parse::<u64>().ok()) else {
        return json_error(StatusCode::BAD_REQUEST, "missing or invalid ?number=");
    };
    match find_live_config(&ctx, uid).await {
        Ok(Some(_live)) => {}
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "no such merge request"),
        Err(e) => return storage_failure("reading the repo config", &e),
    }
    let uid = Uid::from(uid.clone());
    let target = crate::app::ResolvedRepo {
        remote: ctx.remote_for_uid(&uid),
        uid,
    };
    match domain::merge_request::get(&ctx, &target, number).await {
        Ok(Some(mr)) => json_response(StatusCode::OK, &mr),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such merge request"),
        Err(e) => json_error(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

/// `POST /_internal/tracker/event` — `gitquarry-tracker`'s own outbound
/// domain events (issue opened/closed/reopened), re-emitted onto core's own
/// [`crate::events::EventBus`] so it stays the single source of truth for
/// "one event source, many consumers" (webhooks, future automation) —
/// `docs/tracker-binary-split-concept.md`.
async fn handler_tracker_event(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(event) = serde_json::from_slice::<gitquarry_wire::tracker::TrackerEvent>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let (action, number) = match event.kind {
        gitquarry_wire::tracker::TrackerEventKind::IssueOpened { number } => {
            (crate::events::IssueAction::Opened, number)
        }
        gitquarry_wire::tracker::TrackerEventKind::IssueClosed { number } => {
            (crate::events::IssueAction::Closed, number)
        }
        gitquarry_wire::tracker::TrackerEventKind::IssueReopened { number } => {
            (crate::events::IssueAction::Reopened, number)
        }
    };
    crate::events::emit(
        &ctx,
        crate::events::RepoEvent::Issue {
            repo_uid: event.repo_uid,
            number,
            action,
        },
    );
    StatusCode::OK.into_response()
}

/// `POST /_internal/tracker/notices`: tells whom an issue's write concerns, if they
/// may read it ([`domain::inbox::deliver`]). Not an event: nothing of it reaches the
/// webhooks, so it may be about a confidential issue.
async fn handler_tracker_notices(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(request) = serde_json::from_slice::<NoticesRequest>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    if request.recipients.len() > MAX_NOTICE_RECIPIENTS || request.readers.len() > MAX_NOTICE_RECIPIENTS {
        return json_error(StatusCode::BAD_REQUEST, "too many recipients or readers");
    }
    if request.muted.len() > MAX_ISSUE_MUTES {
        return json_error(StatusCode::BAD_REQUEST, "too many muted accounts");
    }
    match domain::inbox::deliver(&ctx, &request).await {
        Ok(notified) => json_response(StatusCode::OK, &NoticesResponse { notified }),
        Err(e) => storage_failure("reading the repo config", &e),
    }
}
