//! `POST /_api/v1/repos/{uid}/commits` (kb #435): one commit on a branch,
//! made from a list of file changes without a clone.
//!
//! Only on a branch that is neither the default one nor protected: those
//! take changes through a merge request, whoever asks. The commit is built
//! in a [`tree_edit::quarantine`] of the repo's mirror, signed with the
//! instance key as a merge commit is (author the token's owner, committer
//! the instance, see [`crate::git::signing`]), and lands through the same
//! [`crate::mirror::receive`] a git push runs in its `pre-receive` hook, so
//! the ref's compare-and-swap, the quota, `require_signed_commits`,
//! `lfs_max_blob_size` and the size and last-push accounting apply as for a
//! push, and it emits the same `push` event. The mirror gets the commit's
//! objects only from the pack that lands in the bucket, on the re-sync that
//! follows; a dry run or a refused commit leaves nothing in it.

mod changes;

use crate::api::audit;
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::{RepoUid, Target, repo};
use crate::api::resource::{Id, Operation, Resource, Stamps};
use crate::api::write::{Mode, WriteRequest};
use crate::app::{AppContext, REQUEST_BACKEND, ResolvedRepo};
use crate::auth::entities::Permission;
use crate::domain::merge_request::{git_date_now, merger_identity};
use crate::events::{self, RepoEvent};
use crate::git::{self, browse, tree_edit};
use crate::mirror::{self, Landing, PushTarget, RefUpdate, Refusal, Repository};
use crate::storage::remote::Manifest;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use changes::{Kind, Request};
use serde::Serialize;
use std::sync::Arc;

#[derive(Serialize)]
struct ChangeBody {
    op: Kind,
    path: String,
    /// A move's source; `null` otherwise.
    from: Option<String>,
}

#[derive(Serialize)]
struct CommitBody {
    /// `null` in a dry run, which makes no commit.
    sha: Option<String>,
    tree: String,
    branch: String,
    parent: String,
    branch_created: bool,
    changes: Vec<ChangeBody>,
}

/// The one answer for a branch this endpoint never commits to.
fn needs_merge_request(target: &Target, branch: &str, why: &str) -> ApiError {
    ApiError::new(
        ErrorCode::Forbidden,
        format!("`{branch}` is {why}: changes reach it only through a merge request"),
    )
    .with_hint(format!(
        "commit to another branch (`create_branch: true` makes one at `base_sha`), then open a merge request \
         into `{branch}` with `POST /_api/v1/repos/{}/merges`",
        target.resolved.uid
    ))
}

fn stale(branch: &str) -> ApiError {
    ApiError::new(
        ErrorCode::StaleHead,
        format!("`base_sha` is not the head of `{branch}` any more; nothing was written"),
    )
    .with_hint("read the branch's head again (`GET /_api/v1/repos/{uid}/commits?rev=<branch>&limit=1`) and redo the change on it")
}

/// Checks that `request` may commit to its branch of `manifest`: not the
/// default or a protected branch, and its head still `base_sha`, or, to
/// create it, absent with `base_sha` a commit of the repo.
async fn check_branch(
    target: &Target,
    manifest: &Manifest,
    git_dir: &std::path::Path,
    request: &Request,
) -> Result<(), ApiError> {
    let branch = request.branch.as_str();
    let refname = format!("refs/heads/{branch}");
    if manifest.head.as_deref() == Some(refname.as_str()) {
        return Err(needs_merge_request(target, branch, "the default branch"));
    }
    if target.config.protected_branches.contains(branch) {
        return Err(needs_merge_request(target, branch, "a protected branch"));
    }
    match (manifest.refs.get(&refname), request.create_branch) {
        (Some(head), false) if *head == request.base_sha => Ok(()),
        (Some(_), false) => Err(stale(branch)),
        (None, false) => Err(
            ApiError::new(ErrorCode::NotFound, format!("no branch `{branch}` in this repo"))
                .with_hint("pass `create_branch: true` to make it at `base_sha`"),
        ),
        (Some(_), true) => Err(
            ApiError::new(ErrorCode::AlreadyExists, format!("branch `{branch}` already exists"))
                .with_hint("drop `create_branch` and send the branch's head as `base_sha`"),
        ),
        (None, true) => {
            let found = browse::resolve_commit(git_dir, &request.base_sha)
                .await
                .map_err(|e| ApiError::internal(&e))?;
            if found.as_deref() == Some(request.base_sha.as_str()) {
                Ok(())
            } else {
                Err(
                    ApiError::new(ErrorCode::NotFound, "`base_sha` is no commit of this repo")
                        .with_hint("list commits with `GET /_api/v1/repos/{uid}/commits`"),
                )
            }
        }
    }
}

fn refusal(refusal: Refusal, branch: &str) -> ApiError {
    match refusal {
        Refusal::Stale(_) => stale(branch),
        Refusal::Policy(message) => ApiError::new(ErrorCode::Forbidden, message),
        Refusal::Access(lost) => lost.into(),
    }
}

/// `POST /_api/v1/repos/{uid}/commits`: commits `changes` on top of
/// `base_sha` to `branch`, as the token's owner. Answers `201` with the
/// commit and its URL in `Location`; a dry run checks everything but what
/// only landing the ref can (quota, `require_signed_commits`,
/// `lfs_max_blob_size`, a concurrent push) and answers the tree it would
/// commit.
pub(in crate::api) async fn commit(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let (target, permission) = repo(&ctx, &principal, Area::Contents, uid, Operation::Write).await?;
    // To its end even if the client leaves: cut after the ref has landed, it
    // would skip the audit entry and the push event.
    let shutdown = ctx.shutdown.clone();
    shutdown
        .run_to_end(async move { run_commit(&ctx, &principal, &target, permission, &headers, write).await })
        .await
        .map_err(|e| ApiError::internal(&e))
}

async fn run_commit(
    ctx: &Arc<AppContext>,
    principal: &ApiPrincipal,
    target: &Target,
    permission: Permission,
    headers: &HeaderMap,
    write: WriteRequest,
) -> Response {
    write
        .run(ctx, principal, |mode, body| async move {
            let request = changes::parse_request(&body)?;
            for path in request.paths() {
                principal.require_path(ctx, &target.resolved.uid, path).await?;
            }
            target.require_unarchived()?;
            let resolved = &target.resolved;
            let mirror = ctx.open_mirror(resolved).await.map_err(|e| ApiError::internal(&e))?;
            let git_dir = mirror.path.as_path();
            let (manifest, _) = resolved
                .remote
                .get_manifest()
                .await
                .map_err(|e| ApiError::internal(&e))?;
            check_branch(target, &manifest, git_dir, &request).await?;
            let base = request.base_sha.as_str();
            let internal = |e: anyhow::Error| ApiError::internal(&e);
            let quarantine = tree_edit::quarantine(git_dir).await.map_err(internal)?;
            let work = quarantine.path();
            let edits = changes::plan(work, base, &request.changes).await?;
            let tree = tree_edit::edit_tree(work, base, &edits).await.map_err(|e| {
                if e.is::<tree_edit::Refused>() {
                    ApiError::new(ErrorCode::InvalidParameter, "git refuses a path in `changes`")
                } else {
                    internal(e)
                }
            })?;
            if tree == tree_edit::commit_tree_sha(work, base).await.map_err(internal)? {
                return Err(ApiError::new(
                    ErrorCode::InvalidParameter,
                    "the changes leave the tree as it is at `base_sha`; there is nothing to commit",
                ));
            }
            let mut body = CommitBody {
                sha: None,
                tree,
                branch: request.branch.clone(),
                parent: request.base_sha.clone(),
                branch_created: request.create_branch,
                changes: request
                    .changes
                    .iter()
                    .map(|change| ChangeBody {
                        op: change.kind,
                        path: change.path.clone(),
                        from: change.from.clone(),
                    })
                    .collect(),
            };
            if mode == Mode::DryRun {
                let answer = Resource::new(headers, None, Stamps::default(), Some(permission), body);
                return Ok(Json(answer).into_response());
            }

            let username = principal.user().username.as_str();
            let (name, email) = merger_identity(ctx, username).await.map_err(internal)?;
            let key = git::signing::load_or_create(ctx.backend().as_ref(), &ctx.cipher)
                .await
                .map_err(internal)?;
            let key_file = key.to_temp_file().map_err(internal)?;
            let date = git_date_now();
            let sha = git::commit_tree(
                work,
                &body.tree,
                &[base],
                &request.message,
                (&name, &email, &date),
                (git::signing::INSTANCE_NAME, git::signing::INSTANCE_EMAIL, &date),
                Some(key_file.path()),
            )
            .await
            .map_err(internal)?;

            let refname = format!("refs/heads/{}", request.branch);
            let old = if request.create_branch {
                "0".repeat(sha.len())
            } else {
                request.base_sha.clone()
            };
            // What this request has read is from before the tree was built: the
            // branch may have been protected since.
            let backend = ctx.latest_backend();
            let latest = ResolvedRepo {
                uid: resolved.uid.clone(),
                remote: REQUEST_BACKEND.sync_scope(Arc::clone(&backend), || ctx.remote_for_uid(&resolved.uid)),
            };
            let paths = request.paths().map(str::to_string).collect();
            let push = PushTarget {
                remote: principal.guarded(ctx, &latest, Area::Contents, paths).remote,
                backend,
                cipher: Arc::clone(&ctx.cipher),
            };
            let update = RefUpdate {
                refname: refname.clone(),
                old,
                new: sha.clone(),
            };
            mirror::receive(
                &push,
                Repository {
                    mirror: git_dir,
                    objects: work,
                    landing: Landing::Atomic,
                },
                resolved.uid.as_str(),
                Some(username),
                std::slice::from_ref(&update),
            )
            .await
            .map_err(internal)?
            .map_err(|r| refusal(r, &request.branch))?;

            if let Err(e) = mirror::take_pushed_head(work, git_dir).await {
                tracing::warn!(error = %e, "api: couldn't hand the mirror a commit's new HEAD");
            }
            drop(quarantine);
            if let Err(e) = mirror::resync_after_push(&mirror.remote, git_dir).await {
                tracing::warn!(error = %e, "api: couldn't re-sync after a commit");
            }
            let (task_ctx, task_uid, task_path) = (Arc::clone(ctx), resolved.uid.clone(), mirror.path.clone());
            ctx.shutdown.spawn(async move {
                crate::domain::repo::update_primary_language(&task_ctx, &task_uid, &task_path).await;
                crate::domain::repo::update_search_index(&task_ctx, &task_uid, &task_path).await;
            });
            let event = RepoEvent::Push {
                repo_uid: resolved.uid.clone(),
                refs: vec![events::RefUpdate {
                    refname,
                    old: (!request.create_branch).then(|| request.base_sha.clone()),
                    new: Some(sha.clone()),
                }],
                pusher: Some(username.to_string()),
            };
            let event_ctx = Arc::clone(ctx);
            ctx.shutdown.spawn(async move { events::emit(&event_ctx, event) });
            audit::record(
                ctx,
                principal,
                "code.commit",
                &resolved.uid,
                &format!("{}@{}", target.full_name, request.branch),
                Some(sha.clone()),
            )
            .await;

            let path = format!("/repos/{}/commits?rev={sha}", resolved.uid);
            let location = format!("{}{path}", crate::api::PREFIX);
            let stamps = Stamps {
                created: Some(gitquarry_wire::time::now_stamp()),
                updated: None,
            };
            body.sha = Some(sha.clone());
            let answer = Resource::new(headers, Some((Id::Sha(sha), path)), stamps, Some(permission), body);
            Ok((StatusCode::CREATED, [(header::LOCATION, location)], Json(answer)).into_response())
        })
        .await
}
