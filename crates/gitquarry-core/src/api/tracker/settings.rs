//! `/_api/v1/repos/{uid}/tracker/settings` (kb #1370): the labels, states,
//! priorities and kinds the repo's issues can have, as its settings pages save
//! them. Core holds them, so they are here on an instance without a tracker too.
//!
//! They and the board's columns ([`super::columns`]) need `tracker_settings:write`,
//! which no older token has, reading them included, and from the token and its owner
//! both the tier the web asks: `Maintainer` here, `Developer` for a column. A token
//! confined to paths gets nothing: they are about the whole repo.
//!
//! What some issue is in or holds isn't dropped, a confidential one's included, so
//! changing the states, priorities or kinds also takes being shown every issue
//! ([`require_every_issue`]).

use super::token_viewer;
use crate::api::audit;
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::{RepoUid, Target, repo};
use crate::api::resource::{Id, IfMatch, Operation, Resource, Stamps};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::{AppContext, REQUEST_BACKEND};
use crate::auth::entities::Permission;
use crate::auth::token_permissions::{Level, Subject};
use crate::domain::tracker_catalogues::{self, CataloguesPatch};
use crate::storage::entities::{IssueChoice, Label, RepoConfig, WorkflowState};
use crate::storage::uid::Uid;
use crate::storage::{Cas, settings};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// One request on what a repo's tracker is set up with.
pub(super) struct Gate {
    pub ctx: Arc<AppContext>,
    pub principal: ApiPrincipal,
    pub target: Target,
    permission: Permission,
    op: Operation,
}

/// Refuses whoever `principal` stands for unless they are shown every confidential
/// issue of the repo, as for a write: what is refused about a state, a priority or a
/// kind says that an issue has it. Before anything is asked of the issues, and the
/// same whatever they are.
///
/// # Errors
///
/// `forbidden`, or `internal` on storage failures.
async fn require_every_issue(ctx: &AppContext, principal: &ApiPrincipal, uid: &Uid) -> Result<(), ApiError> {
    if token_viewer(ctx, principal, uid, Operation::Admin)
        .await?
        .sees_confidential()
    {
        return Ok(());
    }
    Err(ApiError::new(
        ErrorCode::Forbidden,
        "changing a repo's states, priorities or kinds needs the `issues:write` and `confidential_issues:write` \
         permissions too",
    )
    .with_hint(
        "what some issue has can't be dropped, so the answer may tell of a confidential one; labels don't need them",
    ))
}

impl Gate {
    /// Checks the repo, then the permission, then the token's path list, so the
    /// answer never says more than the token may know.
    ///
    /// # Errors
    ///
    /// `not_found` for a repo the token can't read, `forbidden` for a token or an
    /// owner that falls short of `op`, `internal` on storage failures.
    pub async fn open(
        ctx: Arc<AppContext>,
        principal: ApiPrincipal,
        uid: RepoUid,
        op: Operation,
    ) -> Result<Gate, ApiError> {
        if !principal.may(Subject::TrackerSettings, Level::Write) {
            // Told only of a repo it reads, be it the code or the issues.
            let reads = match principal.scope_ceiling(Area::Contents) {
                Some(_) => Area::Contents,
                None => Area::Tracker,
            };
            repo(&ctx, &principal, reads, uid, Operation::Read).await?;
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "a repo's labels, states, priorities, kinds and board columns need the \
                 `tracker_settings:write` permission",
            )
            .with_hint("use a token with `tracker_settings:write`; `issues:write` doesn't include it"));
        }
        let (target, permission) = repo(&ctx, &principal, Area::TrackerSettings, uid, op).await?;
        principal.require_whole_repo(&target.resolved.uid, "what a tracker is set up with spans")?;
        Ok(Gate {
            ctx,
            principal,
            target,
            permission,
            op,
        })
    }

    /// The request's principal and the repo's config now, past every cache, if the
    /// request may still do what it was let in for. Asked right before each write:
    /// checking what is written, with calls to the tracker, takes time enough to lose
    /// the access.
    ///
    /// # Errors
    ///
    /// The refusal that access lost has, `internal` on storage failures.
    pub async fn still_open(&self) -> Result<(ApiPrincipal, RepoConfig), ApiError> {
        let whole_repo = [String::new()];
        let checked = self.principal.check_repo(
            &self.ctx,
            Area::TrackerSettings,
            &self.target.resolved.uid,
            &whole_repo,
            self.op.needs(),
        );
        REQUEST_BACKEND
            .scope(self.ctx.latest_backend(), checked)
            .await
            .map_err(|e| ApiError::internal(&e))
    }

    /// Without stamps, as the repo's own move with every push.
    pub fn resource<T: Serialize>(&self, headers: &HeaderMap, segment: &str, body: T) -> Resource<T> {
        let uid = &self.target.resolved.uid;
        let id = Some((Id::Uid(uid.clone()), format!("/repos/{uid}{segment}")));
        let mut resource = Resource::new(headers, id, Stamps::default(), Some(self.permission), body);
        if !self.principal.may(Subject::Contents, Level::Write) {
            resource.without_write();
        }
        resource
    }

    pub async fn record(&self, action: &str, detail: Option<String>) {
        let Target {
            full_name, resolved, ..
        } = &self.target;
        audit::record(&self.ctx, &self.principal, action, &resolved.uid, full_name, detail).await;
    }

    fn settings(&self, headers: &HeaderMap, config: &RepoConfig) -> Resource<SettingsBody> {
        self.resource(headers, "/tracker/settings", SettingsBody::from(config))
    }

    async fn update(
        &self,
        headers: &HeaderMap,
        mode: Mode,
        if_match: &IfMatch,
        input: UpdateInput,
    ) -> Result<Response, ApiError> {
        let (ctx, current, uid) = (&self.ctx, &self.target.config, &self.target.resolved.uid);
        let asks_of_issues = input.states.is_some() || input.priorities.is_some() || input.kinds.is_some();
        if asks_of_issues {
            require_every_issue(ctx, &self.principal, uid).await?;
        }
        if if_match.is_given() {
            if_match.check(&self.settings(headers, current).etag()?)?;
        }
        let config = tracker_catalogues::checked(ctx, &self.target.resolved, current, input.into())
            .await
            .map_err(|e| super::tracker_error(&e))?
            .map_err(|refused| {
                ApiError::new(
                    ErrorCode::InvalidParameter,
                    format!("`{}`: {}", refused.field, refused.message),
                )
            })?;
        if mode == Mode::DryRun {
            return Ok(Json(self.settings(headers, &config)).into_response());
        }
        if config != *current {
            let (principal, _config) = self.still_open().await?;
            if asks_of_issues {
                REQUEST_BACKEND
                    .scope(ctx.latest_backend(), require_every_issue(ctx, &principal, uid))
                    .await?;
            }
            let backend = ctx.backend();
            let stored = settings::put_repo_config(
                backend.as_ref(),
                uid.as_str(),
                &config,
                self.target.config_etag.as_deref(),
                &ctx.cipher,
            );
            if stored.await.map_err(|e| ApiError::internal(&e))? == Cas::Conflict {
                return Err(super::issues::edit_conflict());
            }
            for (action, detail) in changes(current, &config) {
                self.record(action, detail).await;
            }
        }
        self.settings(headers, &config).tagged(StatusCode::OK)
    }
}

/// A priority; a kind has a [`KindBody`].
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PriorityBody {
    id: String,
    name: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KindBody {
    id: String,
    name: String,
    #[serde(default)]
    level: Option<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateBody {
    id: String,
    name: String,
    /// Asked for in every state: one that closes issues is never made by leaving
    /// a field out, nor one that opens them.
    terminal: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LabelBody {
    name: String,
    color: String,
}

/// What is in effect: the defaults, where the repo has none of its own.
#[derive(Serialize)]
struct SettingsBody {
    labels: Vec<LabelBody>,
    states: Vec<StateBody>,
    priorities: Vec<PriorityBody>,
    kinds: Vec<KindBody>,
}

impl From<&RepoConfig> for SettingsBody {
    fn from(config: &RepoConfig) -> Self {
        SettingsBody {
            labels: config
                .labels
                .iter()
                .cloned()
                .map(|Label { name, color }| LabelBody { name, color })
                .collect(),
            states: config
                .effective_workflow_states()
                .iter()
                .cloned()
                .map(|WorkflowState { id, name, terminal }| StateBody { id, name, terminal })
                .collect(),
            priorities: config
                .effective_issue_priorities()
                .iter()
                .cloned()
                .map(|IssueChoice { id, name, level: _ }| PriorityBody { id, name })
                .collect(),
            kinds: config
                .effective_issue_kinds()
                .iter()
                .cloned()
                .map(|IssueChoice { id, name, level }| KindBody { id, name, level })
                .collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    labels: Option<Vec<LabelBody>>,
    states: Option<Vec<StateBody>>,
    priorities: Option<Vec<PriorityBody>>,
    kinds: Option<Vec<KindBody>>,
}

impl From<UpdateInput> for CataloguesPatch {
    fn from(input: UpdateInput) -> Self {
        let UpdateInput {
            labels,
            states,
            priorities,
            kinds,
        } = input;
        CataloguesPatch {
            labels: labels.map(|labels| {
                labels
                    .into_iter()
                    .map(|LabelBody { name, color }| Label { name, color })
                    .collect()
            }),
            states: states.map(|states| {
                states
                    .into_iter()
                    .map(|StateBody { id, name, terminal }| WorkflowState { id, name, terminal })
                    .collect()
            }),
            priorities: priorities.map(|priorities| {
                priorities
                    .into_iter()
                    .map(|PriorityBody { id, name }| IssueChoice { id, name, level: None })
                    .collect()
            }),
            kinds: kinds.map(|kinds| {
                kinds
                    .into_iter()
                    .map(|KindBody { id, name, level }| IssueChoice { id, name, level })
                    .collect()
            }),
        }
    }
}

/// The audit entries of a change from `before` to `after`: one for each list that
/// is another now, as the settings page that saves it records it.
fn changes(before: &RepoConfig, after: &RepoConfig) -> Vec<(&'static str, Option<String>)> {
    let mut changes = Vec::new();
    if before.labels != after.labels {
        let names: Vec<&str> = after.labels.iter().map(|label| label.name.as_str()).collect();
        changes.push(("repo.set_labels", Some(names.join(", "))));
    }
    if before.workflow_states != after.workflow_states {
        let states = after.effective_workflow_states();
        let ids: Vec<&str> = states.iter().map(|state| state.id.as_str()).collect();
        changes.push(("repo.set_workflow_states", Some(ids.join(", "))));
    }
    for (action, was, is, effective) in [
        (
            "repo.set_issue_priorities",
            &before.issue_priorities,
            &after.issue_priorities,
            after.effective_issue_priorities(),
        ),
        (
            "repo.set_issue_kinds",
            &before.issue_kinds,
            &after.issue_kinds,
            after.effective_issue_kinds(),
        ),
    ] {
        if was != is {
            let ids: Vec<&str> = effective.iter().map(|choice| choice.id.as_str()).collect();
            changes.push((action, Some(ids.join(", "))));
        }
    }
    changes
}

/// `GET /_api/v1/repos/{uid}/tracker/settings`, with the `ETag` its `PATCH` takes
/// back.
pub(in crate::api) async fn view_settings(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, Operation::Admin).await?;
    gate.settings(&headers, &gate.target.config).tagged(StatusCode::OK)
}

/// `PATCH /_api/v1/repos/{uid}/tracker/settings`: the lists given, all in one
/// write, the rest left as they are. Like the settings pages, on an archived repo
/// too. A change that lands in between is `edit_conflict`, never overwritten.
pub(in crate::api) async fn update_settings(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, Operation::Admin).await?;
    let shutdown = gate.ctx.shutdown.clone();
    // To its end even if the client leaves: cut after the write, it would skip
    // the audit entries.
    shutdown
        .run_to_end(async move {
            let (gate, headers, if_match) = (&gate, &headers, &if_match);
            write
                .run(&gate.ctx, &gate.principal, |mode, body| async move {
                    gate.update(headers, mode, if_match, parse(&body)?).await
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}
