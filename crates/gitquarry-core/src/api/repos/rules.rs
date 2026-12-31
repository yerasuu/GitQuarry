//! `/_api/v1/repos/{uid}/rules` and `.../default-branch` (kb #1369): what a
//! repo's settings pages save but for its description, visibility and archived
//! state, which `PATCH /repos/{uid}` takes.
//!
//! They need `rules:write`, which no older token has, and `Maintainer` from the
//! token and its owner both, as those pages do. That goes for reading them too,
//! since nobody below sees those pages. A token confined to paths gets nothing:
//! every rule is about the whole repo.
//!
//! Taking off or loosening a rule that guards what is pushed or merged takes what
//! pushing to a protected ref does, an owner of the repo's namespace by a token whose
//! ceiling is `Owner`: whoever is kept below that could otherwise loosen it first and
//! write then. So does changing the default branch, since the API lets nobody commit to
//! it: the one left behind would take commits.
//!
//! What those pages ask to confirm an identity for is not here, nor the mirrors,
//! nor deleting or moving the repo.

use super::{RepoUid, Target, path, repo};
use crate::api::audit;
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::landing;
use crate::api::resource::{Id, IfMatch, Operation, Resource, Stamps};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::{AppContext, REQUEST_BACKEND};
use crate::auth::entities::Permission;
use crate::auth::token_permissions::{Level, Subject};
use crate::domain::release::{Rejection, RejectionKind};
use crate::domain::repo::{NotABranch, RulesPatch, checked_rules, set_default_branch as store_default_branch};
use crate::mirror::gc::parse_size;
use crate::storage::entities::RepoConfig;
use crate::storage::remote::AccessLost;
use crate::storage::{Cas, settings};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Serialize)]
struct RulesBody {
    topics: BTreeSet<String>,
    is_template: bool,
    lfs_max_blob_size: Option<String>,
    protected_branches: BTreeSet<String>,
    protected_tags: BTreeSet<String>,
    require_signed_commits: BTreeSet<String>,
    required_reviewers: BTreeSet<String>,
}

impl From<RepoConfig> for RulesBody {
    fn from(config: RepoConfig) -> Self {
        RulesBody {
            topics: config.topics,
            is_template: config.is_template,
            lfs_max_blob_size: config.lfs_max_blob_size,
            protected_branches: config.protected_branches,
            protected_tags: config.protected_tags,
            require_signed_commits: config.require_signed_commits,
            required_reviewers: config.required_reviewers,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    topics: Option<BTreeSet<String>>,
    is_template: Option<bool>,
    /// `""` takes the limit off.
    lfs_max_blob_size: Option<String>,
    protected_branches: Option<BTreeSet<String>>,
    protected_tags: Option<BTreeSet<String>>,
    require_signed_commits: Option<BTreeSet<String>>,
    required_reviewers: Option<BTreeSet<String>>,
}

impl From<UpdateInput> for RulesPatch {
    fn from(input: UpdateInput) -> Self {
        RulesPatch {
            topics: input.topics,
            is_template: input.is_template,
            lfs_max_blob_size: input.lfs_max_blob_size,
            protected_branches: input.protected_branches,
            protected_tags: input.protected_tags,
            require_signed_commits: input.require_signed_commits,
            required_reviewers: input.required_reviewers,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultBranchBody {
    default_branch: String,
}

/// One request on the rules of a repo it may change.
struct Gate {
    ctx: Arc<AppContext>,
    principal: ApiPrincipal,
    target: Target,
    permission: Permission,
}

impl Gate {
    /// Checks the repo, then the permission, then the token's path list, so the
    /// answer never says more than the token may know.
    async fn open(ctx: Arc<AppContext>, principal: ApiPrincipal, uid: RepoUid) -> Result<Gate, ApiError> {
        if !principal.may(Subject::Rules, Level::Write) {
            // Told only of a repo it reads.
            repo(&ctx, &principal, Area::Contents, uid, Operation::Read).await?;
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "a repo's rules and default branch need the `rules:write` permission",
            )
            .with_hint("use a token with `rules:write`; `settings:write` doesn't include it"));
        }
        let (target, permission) = repo(&ctx, &principal, Area::Rules, uid, Operation::Admin).await?;
        principal.require_whole_repo(&target.resolved.uid, "a repo's rules span")?;
        Ok(Gate {
            ctx,
            principal,
            target,
            permission,
        })
    }

    /// Without stamps: the repo's own `updated_at` moves with every push, and an
    /// `ETag` over it would fail an `If-Match` that nobody's change of the rules
    /// is behind.
    fn resource<T: Serialize>(&self, headers: &HeaderMap, segment: &str, body: T) -> Resource<T> {
        let uid = &self.target.resolved.uid;
        let id = Some((Id::Uid(uid.clone()), format!("{}{segment}", path(uid))));
        let mut resource = Resource::new(headers, id, Stamps::default(), Some(self.permission), body);
        if !self.principal.may(Subject::Contents, Level::Write) {
            resource.without_write();
        }
        resource
    }

    fn rules(&self, headers: &HeaderMap, config: RepoConfig) -> Resource<RulesBody> {
        self.resource(headers, "/rules", RulesBody::from(config))
    }

    async fn record(&self, action: &str, detail: Option<String>) {
        let Target {
            full_name, resolved, ..
        } = &self.target;
        audit::record(&self.ctx, &self.principal, action, &resolved.uid, full_name, detail).await;
    }

    /// Refuses whoever couldn't push to the repo's protected refs, as stored now.
    /// `does` completes who the refusal says may.
    async fn require_owner(&self, does: &str, hint: &'static str) -> Result<(), ApiError> {
        let (ctx, uid) = (&self.ctx, &self.target.resolved.uid);
        let whole_repo = [String::new()];
        let checked = self
            .principal
            .check_repo(ctx, Area::Rules, uid, &whole_repo, Permission::Owner);
        let Err(refused) = REQUEST_BACKEND.scope(ctx.latest_backend(), checked).await else {
            return Ok(());
        };
        if AccessLost::of(&refused) != Some(AccessLost::Permission) {
            return Err(ApiError::internal(&refused));
        }
        let message = format!(
            "only an owner of the repo or of its group, not by a grant on the repo alone, and by a token whose \
             ceiling on it is owner, {does}"
        );
        Err(ApiError::new(ErrorCode::Forbidden, message).with_hint(hint))
    }

    async fn update(
        &self,
        headers: &HeaderMap,
        mode: Mode,
        if_match: &IfMatch,
        input: UpdateInput,
    ) -> Result<Response, ApiError> {
        let (ctx, current) = (&self.ctx, &self.target.config);
        if if_match.is_given() {
            if_match.check(&self.rules(headers, current.clone()).etag()?)?;
        }
        let latest = landing::latest(ctx, &self.target.resolved.uid);
        // A reviewer's grant counts as it is stored now, not as it was cached.
        let config = REQUEST_BACKEND
            .scope(ctx.latest_backend(), checked_rules(ctx, &latest, current, input.into()))
            .await
            .map_err(|e| ApiError::internal(&e))?
            .map_err(|refused| {
                ApiError::new(
                    ErrorCode::InvalidParameter,
                    format!("`{}`: {}", refused.field, refused.message),
                )
            })?;
        let needed = if loosens(current, &config) {
            Permission::Owner
        } else {
            Permission::Maintainer
        };
        if needed == Permission::Owner {
            self.require_owner(
                "takes off a protection, a required signature or a required reviewer, or takes off or raises the LFS \
                 limit",
                "keep every name those lists have now in the ones you send, and the limit no higher",
            )
            .await?;
        }
        if mode == Mode::DryRun {
            return Ok(Json(self.rules(headers, config)).into_response());
        }
        if config != *current {
            let uid = &self.target.resolved.uid;
            let guard = self.principal.settings_guard(ctx, Area::Rules, uid, needed);
            let store = async {
                let (backend, etag) = (ctx.backend(), self.target.config_etag.as_deref());
                settings::put_repo_config(backend.as_ref(), uid.as_str(), &config, etag, &ctx.cipher).await
            };
            let stored = ctx.while_allowed(Some(&guard), store).await?;
            if stored.map_err(|e| ApiError::internal(&e))? == Cas::Conflict {
                return Err(conflict());
            }
            for (action, detail) in changes(current, &config) {
                self.record(action, detail).await;
            }
        }
        self.rules(headers, config).tagged(StatusCode::OK)
    }

    async fn set_default_branch(
        &self,
        headers: &HeaderMap,
        mode: Mode,
        DefaultBranchBody { default_branch: branch }: DefaultBranchBody,
    ) -> Result<Response, ApiError> {
        self.target.require_unarchived()?;
        self.require_owner(
            "changes the default branch",
            "have an owner change it, by such a token or in the repo's settings on the web",
        )
        .await?;
        let internal = |e: anyhow::Error| ApiError::internal(&e);
        let latest = landing::latest(&self.ctx, &self.target.resolved.uid);
        let refname = format!("refs/heads/{branch}");
        let (manifest, _) = latest.remote.get_manifest().await.map_err(internal)?;
        if !manifest.refs.contains_key(&refname) {
            return Err(not_a_branch());
        }
        if mode == Mode::Apply && manifest.head.as_ref() != Some(&refname) {
            let whole_repo = vec![String::new()];
            let guarded = self.principal.guarded(&self.ctx, &latest, Area::Rules, whole_repo);
            self.ctx.keep_unsaved_refs(&guarded).await;
            let stored = store_default_branch(&guarded, &branch, Locale::DEFAULT).await;
            if stored.map_err(|e| unset(&e))? == Cas::Conflict {
                return Err(conflict());
            }
            self.record("repo.set_default_branch", Some(branch.clone())).await;
        }
        let body = DefaultBranchBody { default_branch: branch };
        Ok(Json(self.resource(headers, "", body)).into_response())
    }
}

/// Whether `after` lets something be pushed or merged that `before` refuses. A name
/// the repo no longer has counts too: whoever creates that branch or tag again, or
/// gives that reviewer access back, would find the rule gone.
fn loosens(before: &RepoConfig, after: &RepoConfig) -> bool {
    [
        (&before.protected_branches, &after.protected_branches),
        (&before.protected_tags, &after.protected_tags),
        (&before.require_signed_commits, &after.require_signed_commits),
        (&before.required_reviewers, &after.required_reviewers),
    ]
    .iter()
    .any(|(was, is)| !was.is_subset(is))
        || raises_limit(before.lfs_max_blob_size.as_deref(), after.lfs_max_blob_size.as_deref())
}

fn raises_limit(before: Option<&str>, after: Option<&str>) -> bool {
    let Some(was) = before else { return false };
    let Some(is) = after else { return true };
    match (parse_size(was), parse_size(is)) {
        (Ok(was), Ok(is)) => is > was,
        // A stored limit that can't be read refuses every push, so any other lets more through.
        _ => was != is,
    }
}

fn not_a_branch() -> ApiError {
    ApiError::new(
        ErrorCode::InvalidParameter,
        "`default_branch`: the repo has no branch of that name",
    )
    .with_hint("pass the name of a branch it has, without `refs/heads/`")
}

/// Why the default branch stayed as it was, when that changed after the request
/// was checked.
fn unset(error: &anyhow::Error) -> ApiError {
    if error.is::<NotABranch>() {
        return not_a_branch();
    }
    match Rejection::of(error).map(Rejection::kind) {
        Some(RejectionKind::Archived) => super::archived(),
        _ => ApiError::internal(error),
    }
}

fn conflict() -> ApiError {
    ApiError::new(ErrorCode::EditConflict, "the repo changed while this request ran")
        .with_hint("read it again and retry under a new Idempotency-Key")
}

/// The audit entries of a change from `before` to `after`: one for each rule that
/// is another now, as the settings page that saves it records it.
fn changes(before: &RepoConfig, after: &RepoConfig) -> Vec<(&'static str, Option<String>)> {
    let mut changes = Vec::new();
    for (action, was, is) in [
        ("repo.set_topics", &before.topics, &after.topics),
        (
            "repo.set_protected_branches",
            &before.protected_branches,
            &after.protected_branches,
        ),
        ("repo.set_protected_tags", &before.protected_tags, &after.protected_tags),
        (
            "repo.set_require_signed_commits",
            &before.require_signed_commits,
            &after.require_signed_commits,
        ),
        (
            "repo.set_required_reviewers",
            &before.required_reviewers,
            &after.required_reviewers,
        ),
    ] {
        if was != is {
            let names: Vec<&str> = is.iter().map(String::as_str).collect();
            changes.push((action, (!names.is_empty()).then(|| names.join(", "))));
        }
    }
    if before.is_template != after.is_template {
        changes.push(("repo.set_conf", Some(format!("is_template={}", after.is_template))));
    }
    if before.lfs_max_blob_size != after.lfs_max_blob_size {
        changes.push(("repo.set_lfs_max_blob_size", after.lfs_max_blob_size.clone()));
    }
    changes
}

/// `GET /_api/v1/repos/{uid}/rules`, with the `ETag` its `PATCH` takes back.
pub(in crate::api) async fn view(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid).await?;
    gate.rules(&headers, gate.target.config.clone()).tagged(StatusCode::OK)
}

/// `PATCH /_api/v1/repos/{uid}/rules`: the fields given, all in one write, the
/// rest left as they are. Like the settings pages, on an archived repo too. Unlike
/// them, what [`loosens`] a rule that guards a push or a merge takes an owner. A
/// change that lands in between is `edit_conflict`, never overwritten, and
/// whether the request may is asked again as it is stored.
pub(in crate::api) async fn update(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid).await?;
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

/// `PATCH /_api/v1/repos/{uid}/default-branch`: apart from the rules, since it is
/// stored with the refs and one write can't hold both. Never on an archived repo, and
/// only by an owner, even to the branch it is.
pub(in crate::api) async fn set_default_branch(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid).await?;
    let shutdown = gate.ctx.shutdown.clone();
    // As in `update`.
    shutdown
        .run_to_end(async move {
            let (gate, headers) = (&gate, &headers);
            write
                .run(&gate.ctx, &gate.principal, |mode, body| async move {
                    gate.set_default_branch(headers, mode, parse(&body)?).await
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}
