//! Every mutation of a [`crate::storage::merge_requests::MergeRequestMeta`]
//! goes through here — same `domain`/`web` boundary [`crate::domain::repo`]'s
//! doc comment describes: transport-agnostic, `anyhow::Result`, no CSRF/
//! session/audit concerns, those stay in `webui::repo::merges`.
//!
//! An MR can be same-repo (`source_repo == target.uid`) or cross-fork
//! (`source_repo` is one of the target's forks — `RepoConfig::forked_from`
//! must point back at the target, never an arbitrary unrelated repo). A
//! cross-fork MR still lives entirely on the *target*'s own storage, same as
//! a GitHub MR belongs to the upstream repo, not the fork.
//!
//! Forks are fully independent S3 prefixes and bare mirrors (`domain::repo::fork`,
//! `storage::remote::Remote::copy_contents_to` — a one-time full re-encrypt copy,
//! nothing shared afterward) — there's no other path for the target's mirror
//! to see a fork's objects, so [`diff`]/[`merge`] fetch them on demand via
//! [`crate::git::fetch_local`], under no ref and never persisted to the
//! target's own manifest (see [`fetch_source_ref`]'s own doc comment).
//!
//! Every refusal made on purpose is a [`Rejection`], so a caller can tell
//! one from a storage failure. The `preview_*` functions run every check
//! their writing counterpart runs and write nothing, for a dry run.

mod push;
mod rejection;
mod state;

pub use push::source_push_consumer;
pub use rejection::{Rejection, RejectionKind};
pub use state::{StateChange, StatusFilter, matches_query, may_manage, may_merge};

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::auth::entities::User;
use crate::git;
use crate::storage::Cas;
use crate::storage::entities::RepoConfig;
use crate::storage::merge_requests::{
    self, CommentAnchor, MergeRequestMeta, MergeStrategy, MrComment, MrReview, MrStatus, ReviewVerdict,
};
use crate::storage::remote::{Manifest, Remote};
use crate::storage::uid::Uid;
use anyhow::{Context, Result, bail};
use gitquarry_i18n::shared::merge_request as msg;
use gitquarry_wire::PartialListing;
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use gitquarry_wire::time::now_stamp;
use rejection::{reject, reject_naming};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

/// `GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE` want `<unix-seconds> <tz-offset>`,
/// not the ISO 8601 shape [`now_stamp`] gives every other timestamp in this
/// module — always UTC here, there's no per-request timezone to thread in.
pub(crate) fn git_date_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{secs} +0000")
}

/// Resolves `username` to a `(name, email)` git identity for a merge commit.
///
/// An account with no `email` (allowed at signup, and the *only* thing
/// `setup.rs`'s bootstrap admin can be) gets a synthetic `users.noreply`
/// address rather than failing the merge or leaving it to `git`'s own
/// config, which a bare deploy container never has
/// ([`commit_tree`](git::commit_tree) always wants both explicit).
///
/// A backend *error* is NOT that case and must not be collapsed into it.
/// This used to `.ok()` the read away, so a transient failure fetching the
/// user stamped the merge commit `<username>@users.noreply.gitquarry` and
/// moved on — permanently misattributed, and indistinguishable afterward
/// from an account that genuinely has no email. Nothing has been written
/// yet when this is called, so failing here just means a retry; a bad
/// identity in a commit object is forever.
pub(crate) async fn merger_identity(ctx: &AppContext, username: &str) -> Result<(String, String)> {
    // No local account is a legitimate case, not an error: a merge proxied
    // in over federation (`internal_api::handler_pr_merge`) names whoever
    // merged it on *their* instance, who by definition has no `User` here.
    // Same noreply treatment as a local account without an email — both are
    // "there is no address to use", which is exactly what that synthetic
    // domain is for.
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
    let email = user
        .and_then(|u| u.email)
        .unwrap_or_else(|| format!("{username}@users.noreply.gitquarry"));
    Ok((username.to_string(), email))
}

async fn branch_exists(remote: &Remote, branch: &str) -> Result<bool> {
    let (manifest, _etag) = remote.get_manifest().await?;
    Ok(manifest.refs.contains_key(&format!("refs/heads/{branch}")))
}

pub struct NewMergeRequest<'a> {
    pub source_repo: &'a Uid,
    pub source_branch: &'a str,
    pub target_branch: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    pub author: &'a str,
}

/// The title and description to store, filling either in from the source
/// branch's tip commit when the submitted one is blank: its subject becomes
/// the title, its body the description — the same thing a `git request-pull`
/// or a one-commit GitHub MR does, and the only description an MR
/// necessarily already has.
///
/// The title is also *validated* here, which [`create`] never did before —
/// only [`edit`] ran `validate_issue_title`, so an MR could be created with
/// an empty (or control-character-laden) title and only become
/// unrepresentable once someone tried to edit it. Falling back to the
/// commit subject means that no longer needs to be an error in the common
/// case: the only way to reach one now is a branch whose tip commit has an
/// empty subject too.
///
/// A blank description stays blank when the tip commit has no body — unlike
/// the title, an empty description is a perfectly ordinary MR.
async fn resolve_title_and_description(
    ctx: &AppContext,
    target: &ResolvedRepo,
    source_remote: &Remote,
    new: &NewMergeRequest<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<(String, String)> {
    let valid_title = |title: &str| {
        crate::validate::validate_issue_title(title).map_err(|e| reject(RejectionKind::Invalid, e.to_string()))
    };
    let title = new.title.trim();
    let description = new.description;
    if !title.is_empty() && !description.trim().is_empty() {
        return Ok((valid_title(title)?, description.to_string()));
    }

    // Only opened when something is actually missing — a fully filled-in
    // form shouldn't pay for syncing a mirror. Safe to open the target's
    // own here: unlike `diff`/`merge`, `create` is reached from the
    // top-level `/_merges` POST route, which holds no mirror lock (see
    // `diff`'s doc comment on why that distinction matters).
    let source = ResolvedRepo {
        uid: new.source_repo.clone(),
        remote: source_remote.clone(),
    };
    let mirror = if new.source_repo == &target.uid {
        ctx.open_mirror(target).await?
    } else {
        ctx.open_mirror(&source).await?
    };
    let (subject, body) = git::browse::commit_message(&mirror.path, new.source_branch).await?;

    let title = if title.is_empty() { subject.trim() } else { title };
    let description = if description.trim().is_empty() {
        body
    } else {
        description.to_string()
    };
    if title.is_empty() {
        return Err(reject(RejectionKind::Invalid, msg::merge_request_needs_a_title(locale)));
    }
    Ok((valid_title(title)?, description))
}

/// The merge request [`create`] would store for `new`, after every check
/// it runs, with `number` 0: none is minted and nothing is written.
///
/// `Err` if `new.source_repo` isn't the target itself or one of its live forks
/// (`RepoConfig::forked_from` pointing back at `target.uid`), if source and
/// target are the same branch of the same repo, or if
/// `source_branch`/`target_branch` aren't actual branches on their
/// respective repos.
pub async fn preview_create(
    ctx: &AppContext,
    target: &ResolvedRepo,
    new: &NewMergeRequest<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<MergeRequestMeta> {
    let fork_remote;
    let source_remote = if new.source_repo == &target.uid {
        &target.remote
    } else {
        fork_remote = ctx.remote_for_uid(new.source_repo);
        let found = fork_remote.find_repo_config().await?;
        let Some((source_config, _etag)) = found.filter(|(config, _)| config.deleted_at.is_none()) else {
            return Err(reject(
                RejectionKind::NotFound,
                gitquarry_i18n::shared::repo::repo_not_found(locale, new.source_repo.as_str()),
            ));
        };
        if source_config.forked_from.as_ref() != Some(&target.uid) {
            return Err(reject(RejectionKind::Invalid, msg::source_repo_not_a_fork(locale)));
        }
        &fork_remote
    };
    if new.source_repo == &target.uid && new.source_branch == new.target_branch {
        return Err(reject(
            RejectionKind::Invalid,
            msg::merge_request_into_itself(locale, new.source_branch),
        ));
    }
    for (remote, branch) in [(source_remote, new.source_branch), (&target.remote, new.target_branch)] {
        if !branch_exists(remote, branch).await? {
            return Err(reject(
                RejectionKind::Invalid,
                msg::merge_request_branch_not_found(locale, branch),
            ));
        }
    }

    let (title, description) = resolve_title_and_description(ctx, target, source_remote, new, locale).await?;
    let stamp = now_stamp();
    Ok(MergeRequestMeta {
        number: 0,
        title,
        description,
        source_repo: new.source_repo.clone(),
        source_branch: new.source_branch.to_string(),
        target_branch: new.target_branch.to_string(),
        status: MrStatus::Open,
        author: new.author.to_string(),
        created_at: stamp.clone(),
        updated_at: stamp,
        merged_at: None,
        merged_by: None,
        merge_commit_sha: None,
        is_draft: false,
        labels: Vec::new(),
        assignees: Vec::new(),
        requested_reviewers: Vec::new(),
        milestone: None,
    })
}

/// Stores the merge request [`preview_create`] describes under the next
/// number, refused for the same reasons.
pub async fn create(
    ctx: &AppContext,
    target: &ResolvedRepo,
    new: NewMergeRequest<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<MergeRequestMeta> {
    let mut mr = preview_create(ctx, target, &new, locale).await?;
    let backend = ctx.backend();
    mr.number = merge_requests::next_mr_number(backend.as_ref(), &ctx.cipher, &target.uid).await?;
    let cas = merge_requests::put_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, &mr, None).await?;
    if cas != Cas::Ok {
        bail!("MR number collision — the counter is supposed to guarantee this never happens");
    }
    crate::events::emit(
        ctx,
        crate::events::RepoEvent::MergeRequest {
            repo_uid: target.uid.clone(),
            number: mr.number,
            action: crate::events::MergeRequestAction::Opened,
            actor: Some(mr.author.clone()),
            head_sha: event_head(ctx, target, &mr).await,
            merge_commit_sha: None,
        },
    );
    Ok(mr)
}

pub async fn get(ctx: &AppContext, target: &ResolvedRepo, number: u64) -> Result<Option<MergeRequestMeta>> {
    let (mr, _etag) =
        merge_requests::get_merge_request(ctx.backend().as_ref(), &ctx.cipher, &target.uid, number).await?;
    Ok(mr)
}

/// Every MR on `target` to show, newest-first, optionally narrowed to one
/// status. One that can't be parsed is only counted, see
/// [`merge_requests::list_readable_merge_requests`].
pub async fn list(
    ctx: &AppContext,
    target: &ResolvedRepo,
    status_filter: Option<MrStatus>,
) -> Result<PartialListing<MergeRequestMeta>> {
    let backend = ctx.backend();
    let mut mrs = merge_requests::list_readable_merge_requests(&backend, &ctx.cipher, &target.uid).await?;
    if let Some(status) = status_filter {
        mrs.items.retain(|mr| mr.status == status);
    }
    Ok(mrs)
}

/// [`list`] with every status, narrowed by `status` and, when given, to
/// those whose title or description contains `query` ([`matches_query`]).
pub async fn search(
    ctx: &AppContext,
    target: &ResolvedRepo,
    status: StatusFilter,
    query: Option<&str>,
) -> Result<PartialListing<MergeRequestMeta>> {
    let mut mrs = list(ctx, target, None).await?;
    mrs.items
        .retain(|mr| status.keeps(mr) && query.is_none_or(|q| matches_query(mr, q)));
    Ok(mrs)
}

fn not_found(number: u64, locale: gitquarry_i18n::Locale) -> anyhow::Error {
    reject(RejectionKind::NotFound, msg::merge_request_not_found(locale, number))
}

/// Applies `change` to `number` in one get/CAS-put; closing and reopening
/// also emit their event, naming `actor` as who acted. `Err` if `number`
/// doesn't exist or [`StateChange::apply`] refuses it.
pub async fn change_state(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    change: StateChange,
    actor: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let backend = ctx.backend();
    let (mr, etag) = merge_requests::get_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, number).await?;
    let mut mr = mr.ok_or_else(|| not_found(number, locale))?;
    change.apply(&mut mr, locale)?;
    let cas =
        merge_requests::put_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, &mr, etag.as_deref()).await?;
    let action = match change {
        StateChange::Close => Some(crate::events::MergeRequestAction::Closed),
        StateChange::Reopen => Some(crate::events::MergeRequestAction::Reopened),
        StateChange::MarkDraft | StateChange::MarkReady => None,
    };
    if let Some(action) = action.filter(|_| cas == Cas::Ok) {
        crate::events::emit(
            ctx,
            crate::events::RepoEvent::MergeRequest {
                repo_uid: target.uid.clone(),
                number,
                action,
                actor: actor.map(str::to_string),
                head_sha: event_head(ctx, target, &mr).await,
                merge_commit_sha: None,
            },
        );
    }
    Ok(cas)
}

/// [`change_state`] to closed; `actor` is who closed it, `None` when no
/// local user did (an external mirror following upstream).
pub async fn close(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    actor: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    change_state(ctx, target, number, StateChange::Close, actor, locale).await
}

pub async fn reopen(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    actor: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    change_state(ctx, target, number, StateChange::Reopen, actor, locale).await
}

pub async fn mark_draft(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    change_state(ctx, target, number, StateChange::MarkDraft, None, locale).await
}

pub async fn mark_ready(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    change_state(ctx, target, number, StateChange::MarkReady, None, locale).await
}

/// Bundled so [`edit_metadata`] doesn't cross clippy's `too_many_arguments`
/// — same reasoning as [`NewMergeRequest`]. All three are comma-separated
/// free text, same shape every other CSV-ish field in this codebase
/// (`domain::issue::IssueEdit`, `topics`, mirror scopes) takes at the edge.
pub struct MrMetadataEdit<'a> {
    pub title: &'a str,
    pub description: &'a str,
    pub labels_csv: &'a str,
    pub assignees_csv: &'a str,
    pub reviewers_csv: &'a str,
    /// `None` clears the milestone. Unlike `domain::issue::IssueEdit::milestone`,
    /// this crate no longer checks the number resolves to a real milestone —
    /// milestones are owned by the optional `gitquarry-tracker` crate
    /// (`docs/tracker-binary-split-concept.md`), so the caller
    /// (`webui::repo::pulls::handlers`) validates this at the edge, where it
    /// can reach that crate behind `#[cfg(feature = "tracker")]`.
    pub milestone: Option<u64>,
}

/// Title, description, labels, assignees, and requested reviewers all
/// change together in a single get-etag/mutate/CAS-put — same shape as
/// `gitquarry_tracker::domain::issue::edit` (when that crate is compiled
/// in), including reusing its title validation (length cap + control-char
/// rejection isn't an issue-specific concern, both titles render the same
/// way). Every label in `edit.labels_csv` must already exist in `target`'s
/// `RepoConfig.labels`, every name added to `assignees_csv`/`reviewers_csv`
/// must be an account holding a grant on `target` — the first one that isn't
/// bails with an error naming it, before anything is written. A name the
/// merge request already holds in that role is kept without the check, so a
/// revoked grant doesn't block later edits. `actor` is who edited it, named in
/// the event.
pub async fn edit_metadata(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    edit: MrMetadataEdit<'_>,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mr, etag) = edited(ctx, target, number, &edit, locale).await?;
    let cas = merge_requests::put_merge_request(ctx.backend().as_ref(), &ctx.cipher, &target.uid, &mr, etag.as_deref())
        .await?;
    if cas == Cas::Ok {
        crate::events::emit(
            ctx,
            crate::events::RepoEvent::MergeRequest {
                repo_uid: target.uid.clone(),
                number,
                action: crate::events::MergeRequestAction::Updated,
                actor: Some(actor.to_string()),
                head_sha: event_head(ctx, target, &mr).await,
                merge_commit_sha: None,
            },
        );
    }
    Ok(cas)
}

/// The merge request [`edit_metadata`] would store, after every check it
/// runs; nothing is written.
pub async fn preview_edit(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    edit: &MrMetadataEdit<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<MergeRequestMeta> {
    Ok(edited(ctx, target, number, edit, locale).await?.0)
}

/// `number` with `edit` applied, and the etag it was read at.
async fn edited(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    edit: &MrMetadataEdit<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<(MergeRequestMeta, Option<String>)> {
    let title =
        crate::validate::validate_issue_title(edit.title).map_err(|e| reject(RejectionKind::Invalid, e.to_string()))?;
    let (config, _etag) = target.remote.get_repo_config().await?;
    let known_labels: std::collections::BTreeSet<&str> = config.labels.iter().map(|l| l.name.as_str()).collect();
    let mut labels = Vec::new();
    for name in edit.labels_csv.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if !known_labels.contains(name) {
            return Err(reject(
                RejectionKind::Invalid,
                gitquarry_i18n::shared::repo::unknown_label(locale, name),
            ));
        }
        labels.push(name.to_string());
    }

    let backend = ctx.backend();
    let (mr, etag) = merge_requests::get_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, number).await?;
    let mut mr = mr.ok_or_else(|| not_found(number, locale))?;
    if mr.status != MrStatus::Open {
        return Err(reject(
            RejectionKind::WrongStatus,
            msg::merge_request_wrong_status(locale),
        ));
    }
    let mut assignees = Vec::new();
    for username in edit.assignees_csv.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if !mr.assignees.iter().any(|a| a == username)
            && !crate::domain::repo::holds_grant(ctx, &config.full_name, &target.uid, username).await?
        {
            return Err(reject(
                RejectionKind::Invalid,
                gitquarry_i18n::shared::repo::invalid_assignee(locale, username),
            ));
        }
        assignees.push(username.to_string());
    }
    let mut reviewers = Vec::new();
    for username in edit.reviewers_csv.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if !mr.requested_reviewers.iter().any(|r| r == username)
            && !crate::domain::repo::holds_grant(ctx, &config.full_name, &target.uid, username).await?
        {
            return Err(reject(RejectionKind::Invalid, msg::invalid_reviewer(locale, username)));
        }
        reviewers.push(username.to_string());
    }

    mr.title = title;
    mr.description = edit.description.to_string();
    mr.labels = labels;
    mr.assignees = assignees;
    mr.requested_reviewers = reviewers;
    // Tracker off: this deploy has no milestone vocabulary to validate
    // against and no UI to re-set the field, so an edit passes the existing
    // value through untouched rather than silently clearing a milestone
    // that was assigned while tracker was compiled in. The wire DTO field
    // (`MergeRequestMeta.milestone`) itself stays unconditional — only this
    // write is gated (docs/tracker-binary-split-concept.md).
    #[cfg(feature = "tracker")]
    {
        mr.milestone = edit.milestone;
    }
    #[cfg(not(feature = "tracker"))]
    {
        let _ = edit.milestone;
    }
    mr.updated_at = now_stamp();
    Ok((mr, etag))
}

/// `Err` if `number` doesn't exist — a comment can't be left on an MR that
/// was never created (or was, somewhere else, but not on this repo).
pub async fn add_comment(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    author: &str,
    body: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    add_comment_anchored(ctx, target, number, author, body, None, locale).await
}

/// [`add_comment`], but hung off one diff line instead of the flat thread.
/// The anchor is only checked for being well-formed (a path, a 1-based
/// line) — never for actually appearing in the MR's current diff: a diff is
/// recomputed per request against a moving head, so a "does this line
/// exist" check would be a race, and the render side already falls back to
/// the flat thread for an anchor it can't place.
pub async fn add_line_comment(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    author: &str,
    body: &str,
    anchor: CommentAnchor,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    if anchor.path.is_empty() || anchor.line == 0 {
        return Err(reject(RejectionKind::Invalid, msg::invalid_comment_anchor(locale)));
    }
    add_comment_anchored(ctx, target, number, author, body, Some(anchor), locale).await
}

async fn add_comment_anchored(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    author: &str,
    body: &str,
    anchor: Option<CommentAnchor>,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    if get(ctx, target, number).await?.is_none() {
        return Err(not_found(number, locale));
    }
    let comment = MrComment {
        author: author.to_string(),
        body: body.to_string(),
        created_at: now_stamp(),
        anchor,
        ..Default::default()
    };
    merge_requests::add_mr_comment(ctx.backend().as_ref(), &ctx.cipher, &target.uid, number, &comment).await?;
    crate::events::emit(
        ctx,
        crate::events::RepoEvent::MergeRequestComment {
            repo_uid: target.uid.clone(),
            number,
            author: comment.author,
        },
    );
    Ok(())
}

/// Oldest first, each paired with the storage key `edit_comment`/
/// `delete_comment` need to target it — same shape
/// `domain::issue::list_comments` already returns.
pub async fn list_comments(ctx: &AppContext, target: &ResolvedRepo, number: u64) -> Result<Vec<(String, MrComment)>> {
    let backend = ctx.backend();
    merge_requests::list_mr_comments_with_keys(&backend, &ctx.cipher, &target.uid, number).await
}

/// `Err` if `comment_id` doesn't exist or `actor` isn't the comment's own
/// author — same author-only bar as `domain::issue::edit_comment`, no
/// `Developer`+ override.
pub async fn edit_comment(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    comment_id: &str,
    actor: &str,
    body: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let backend = ctx.backend();
    let (comment, etag) =
        merge_requests::get_mr_comment(backend.as_ref(), &ctx.cipher, &target.uid, number, comment_id).await?;
    let Some(mut comment) = comment else {
        bail!("comment {comment_id} not found on MR #{number}");
    };
    if comment.author != actor {
        bail!("{}", gitquarry_i18n::shared::merge_request::not_comment_author(locale));
    }
    comment.body = body.to_string();
    merge_requests::put_mr_comment(
        backend.as_ref(),
        &ctx.cipher,
        &target.uid,
        number,
        comment_id,
        &comment,
        etag.as_deref(),
    )
    .await
}

/// Same author-only bar as [`edit_comment`] — *unless* `is_moderator`, same
/// `Developer`+ override `domain::issue::delete_comment` now has (see that
/// function's own doc comment for why delete gets one and edit doesn't).
pub async fn delete_comment(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    comment_id: &str,
    actor: &str,
    is_moderator: bool,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    let backend = ctx.backend();
    let (comment, _etag) =
        merge_requests::get_mr_comment(backend.as_ref(), &ctx.cipher, &target.uid, number, comment_id).await?;
    let Some(comment) = comment else {
        bail!("comment {comment_id} not found on MR #{number}");
    };
    if comment.author != actor && !is_moderator {
        bail!("{}", gitquarry_i18n::shared::merge_request::not_comment_author(locale));
    }
    merge_requests::delete_mr_comment(backend.as_ref(), &ctx.cipher, &target.uid, number, comment_id)
        .await
        .context("couldn't delete the comment, it is still there")
}

/// The commit `mr.source_branch` points at now, read from the source repo's
/// manifest (the fork's, for a cross-fork MR) rather than a mirror, so it
/// needs no mirror lock and is safe to call from any handler. `None` when
/// the branch, or the fork holding it, is gone ([`source_fork`]).
pub async fn source_head(ctx: &AppContext, target: &ResolvedRepo, mr: &MergeRequestMeta) -> Result<Option<String>> {
    let fork;
    let remote = if mr.source_repo == target.uid {
        &target.remote
    } else {
        let Some(found) = source_fork(ctx, mr).await? else {
            return Ok(None);
        };
        fork = found;
        &fork.remote
    };
    let (mut manifest, _etag) = remote.get_manifest().await?;
    Ok(manifest.refs.remove(&format!("refs/heads/{}", mr.source_branch)))
}

/// The fork a cross-fork `mr` comes from; `None` if it is deleted, purged yet
/// or not, or has no `config.json`. Every other path answers that such a repo
/// doesn't exist, and a merge request must not be the way to read or land
/// what it holds. Restoring the fork brings it back.
async fn source_fork(ctx: &AppContext, mr: &MergeRequestMeta) -> Result<Option<ResolvedRepo>> {
    let remote = ctx.remote_for_uid(&mr.source_repo);
    let found = remote.find_repo_config().await?;
    Ok(found
        .filter(|(config, _etag)| config.deleted_at.is_none())
        .map(|_| ResolvedRepo {
            uid: mr.source_repo.clone(),
            remote,
        }))
}

/// [`source_head`] for an event's `head_sha`: a failed read leaves it out
/// rather than failing a change that has already been stored.
async fn event_head(ctx: &AppContext, target: &ResolvedRepo, mr: &MergeRequestMeta) -> Option<String> {
    match source_head(ctx, target, mr).await {
        Ok(head) => head,
        Err(e) => {
            warn!(number = mr.number, error = %format!("{e:#}"), "couldn't read a merge request's source head for its event");
            None
        }
    }
}

pub struct NewReview<'a> {
    pub author: &'a str,
    pub verdict: ReviewVerdict,
    pub body: &'a str,
    /// The source head the reviewer was shown ([`MrDiff::head_sha`]); `None`
    /// if they were shown none because the branch was gone.
    pub seen_head: Option<&'a str>,
}

/// Records a review of `number`, bound to the source head it was made on.
///
/// `Err` if `number` doesn't exist, if the author is the MR's own author
/// submitting anything but the neutral [`ReviewVerdict::Commented`] — you
/// don't get to approve your own work — or if `seen_head` is no longer the
/// source head. That last one is a rejection rather than recording the
/// review against `seen_head`: a review of a head that is already gone
/// could never count, and storing it would let the reviewer believe they
/// approved the current code. They reload and review what is there now.
pub async fn add_review(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    new: NewReview<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    let review = preview_review(ctx, target, number, &new, locale).await?;
    merge_requests::add_mr_review(ctx.backend().as_ref(), &ctx.cipher, &target.uid, number, &review).await?;
    crate::events::emit(
        ctx,
        crate::events::RepoEvent::MergeRequestReview {
            repo_uid: target.uid.clone(),
            number,
            author: review.author,
            verdict: review.verdict,
        },
    );
    Ok(())
}

/// The review [`add_review`] would record, after every check it runs;
/// nothing is written.
pub async fn preview_review(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    new: &NewReview<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<MrReview> {
    let mr = get(ctx, target, number)
        .await?
        .ok_or_else(|| not_found(number, locale))?;
    if mr.author == new.author && new.verdict != ReviewVerdict::Commented {
        return Err(reject(
            RejectionKind::NotAllowed,
            msg::cannot_review_own_merge_request(locale),
        ));
    }
    let head_sha = source_head(ctx, target, &mr).await?;
    if head_sha.as_deref() != new.seen_head {
        return Err(reject(RejectionKind::StaleHead, msg::review_of_outdated_head(locale)));
    }
    let (author, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, new.author).await?;
    Ok(MrReview {
        author: new.author.to_string(),
        verdict: new.verdict,
        body: new.body.to_string(),
        created_at: now_stamp(),
        head_sha,
        author_uid: author.map(|user| user.uid),
    })
}

pub async fn list_reviews(ctx: &AppContext, target: &ResolvedRepo, number: u64) -> Result<Vec<MrReview>> {
    let backend = ctx.backend();
    merge_requests::list_mr_reviews(&backend, &ctx.cipher, &target.uid, number).await
}

/// Who currently approves and who currently requests changes, both sorted
/// by username for a stable render.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReviewSummary {
    pub approved_by: Vec<String>,
    pub changes_requested_by: Vec<String>,
}

/// Collapses a review thread to its current state: only each reviewer's
/// *latest* review counts, so someone who requested changes and later
/// approved shows up as an approval only — same semantics GitHub's own
/// review state has. A [`ReviewVerdict::Commented`] review counts for
/// neither side, but still supersedes that reviewer's earlier verdict:
/// it's an explicit "I no longer hold a position", not a no-op.
///
/// An approval counts only if it is [`review_is_current`] for `head_sha`,
/// the source head being judged: once the branch moves, every approval has
/// to be given again. A change request blocks whatever head it was made on —
/// pushing new commits is not how a request for changes gets dismissed; the
/// reviewer does that with a later review.
///
/// Everyone who reviewed is in it, with a grant on the repo or not: only
/// [`counted_reviews`] tells whose verdict counts. This is all there is to
/// show for a peer's merge request, whose accounts can't be looked up here.
pub fn review_summary(reviews: &[MrReview], head_sha: Option<&str>) -> ReviewSummary {
    let mut latest = std::collections::HashMap::new();
    for review in reviews {
        latest.insert(review.author.as_str(), review);
    }

    let mut summary = ReviewSummary::default();
    for (author, review) in latest {
        match review.verdict {
            ReviewVerdict::Approved if review_is_current(review, head_sha) => {
                summary.approved_by.push(author.to_string())
            }
            ReviewVerdict::Approved | ReviewVerdict::Commented => {}
            ReviewVerdict::ChangesRequested => summary.changes_requested_by.push(author.to_string()),
        }
    }
    summary.approved_by.sort_unstable();
    summary.changes_requested_by.sort_unstable();
    summary
}

/// The [`review_summary`] of a merge request, split by whether each verdict
/// counts.
#[derive(Debug, Default)]
pub struct CountedReviews {
    pub counted: ReviewSummary,
    /// Verdicts to show that neither approve nor block anything.
    pub discounted: ReviewSummary,
}

/// Which of `reviews` count for a merge request of `target`, whose full name
/// is `full_name`. Anyone who can read a public repo can review it, and a
/// review names its author by username, so without this a stranger could block
/// a merge for good, and a revoked reviewer, or a new account under the name of
/// a deleted one, could approve it. A review that says which account made it
/// ([`MrReview::author_uid`]) never counts for another one.
///
/// An approval counts only while its author holds a grant on the repo above
/// guest ([`access::approval_counts`]). A change request also counts from a
/// guest, from an admin and from who has the repo through `default_permission`
/// alone: they are no strangers, and a merge held back by mistake is easier to put right than one
/// that landed over their objection.
///
/// # Errors
///
/// When an account or the repo's group chain can't be read.
pub async fn counted_reviews(
    ctx: &AppContext,
    target: &ResolvedRepo,
    full_name: &str,
    reviews: &[MrReview],
    head_sha: Option<&str>,
) -> Result<CountedReviews> {
    let backend = ctx.backend();
    let ReviewSummary {
        approved_by,
        changes_requested_by,
    } = review_summary(reviews, head_sha);
    // Oldest first, so this keeps the review that `review_summary` went by.
    let accounts: HashMap<&str, Option<&Uid>> = reviews
        .iter()
        .map(|review| (review.author.as_str(), review.author_uid.as_ref()))
        .collect();
    let reviewer = async |name: &str| -> Result<Option<User>> {
        let (user, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, name).await?;
        let made_by = accounts.get(name).copied().flatten();
        Ok(user.filter(|user| made_by.is_none_or(|uid| *uid == user.uid)))
    };
    let mut split = CountedReviews::default();
    for name in approved_by {
        let counts = match reviewer(&name).await? {
            Some(user) => access::approval_counts(backend.as_ref(), &ctx.cipher, &user, full_name, &target.uid).await?,
            None => false,
        };
        split.side(counts).approved_by.push(name);
    }
    for name in changes_requested_by {
        let counts = match reviewer(&name).await? {
            Some(user) => {
                user.is_admin
                    || user.default_permission.is_some()
                    || access::holds_repo_grant(backend.as_ref(), &ctx.cipher, &user, full_name, &target.uid).await?
            }
            None => false,
        };
        split.side(counts).changes_requested_by.push(name);
    }
    Ok(split)
}

impl CountedReviews {
    fn side(&mut self, counts: bool) -> &mut ReviewSummary {
        if counts {
            &mut self.counted
        } else {
            &mut self.discounted
        }
    }
}

/// Whether `review` was made against `head_sha`, the source head being
/// judged. A review with no recorded head (stored before reviews carried
/// one, or from a peer that doesn't send it) is never current, and nothing
/// is current against an unknown head: either way nothing proves the
/// reviewer saw this code.
pub fn review_is_current(review: &MrReview, head_sha: Option<&str>) -> bool {
    head_sha.is_some() && review.head_sha.as_deref() == head_sha
}

#[derive(Default)]
pub struct MrDiff {
    pub stat: String,
    pub diff: String,
    pub commits: Vec<git::browse::CommitInfo>,
    /// `stat` or `diff` hit [`diff`]'s `max_bytes` and holds only a prefix.
    pub truncated: bool,
    /// The source head this diff was computed from, for a review form to
    /// send back as the head the reviewer saw. `None` when the source
    /// branch (or its fork) is gone.
    pub head_sha: Option<String>,
}

/// For a same-repo MR, `mr.source_branch` is already a local ref in
/// `git_dir` — no fetch needed. For a cross-fork one, opens the fork's own
/// mirror and [`crate::git::fetch_local`]s `source_branch` into `git_dir`,
/// returning the commit to diff/merge against instead. Only adds objects, so
/// holding the target's lock shared is enough. `None` if [`source_fork`]
/// finds no fork.
///
/// Waiting for the fork's lock with the target's held can't deadlock: it is
/// always taken after its parent's ([`create`] only accepts a fork of the
/// target), and a repo is never a fork of one of its own forks.
async fn fetch_source_ref(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
) -> Result<Option<String>> {
    if mr.source_repo == target.uid {
        return Ok(Some(mr.source_branch.clone()));
    }
    let Some(source) = source_fork(ctx, mr).await? else {
        return Ok(None);
    };
    let source_mirror = ctx.open_mirror_read(&source).await?;
    git::fetch_local(
        git_dir,
        &source_mirror.path,
        &format!("refs/heads/{}", mr.source_branch),
    )
    .await
    .map(Some)
}

/// The diff/commit-list an MR proposes: `target_branch` (base) vs
/// `source_branch` (head, fetched via [`fetch_source_ref`] if cross-fork),
/// same three-dot/two-dot convention `webui::repo::compare::render_compare`
/// uses for the standalone compare view. Takes the *target*'s already-open
/// mirror's `git_dir` rather than opening one itself — `webui::repo::handler_repo`
/// already holds the target repo's mirror lock for the whole request by the
/// time it reaches a `"merge"` view, and `AppContext::open_mirror`'s lock
/// isn't reentrant: a second call on the *target* from in here would
/// deadlock against the caller's own guard (opening the *source* fork's
/// mirror is fine — different uid, different lock).
///
/// `stat` and `diff` each stop at `max_bytes` ([`MrDiff::truncated`] says
/// so): anyone who can read the repo can open a merge request page, and the
/// two branches can be arbitrarily far apart.
pub async fn diff(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
    max_bytes: u64,
) -> Result<MrDiff> {
    // Tolerated, not propagated: for a cross-fork merge request this opens
    // the source fork's mirror and fetches from it, and that fork may be
    // gone by now — which is the same "nothing to compare" case as a
    // deleted branch, not a server error.
    let head_sha = match fetch_source_ref(ctx, target, git_dir, mr).await.ok().flatten() {
        Some(head_ref) => git::browse::resolve_commit(git_dir, &head_ref).await?,
        None => None,
    };
    let Some((base, head)) = diff_endpoints(git_dir, mr, head_sha.as_deref()).await? else {
        return Ok(MrDiff {
            head_sha,
            ..MrDiff::default()
        });
    };
    let (stat, stat_truncated) = git::browse::diffstat_range(git_dir, &base, &head, max_bytes).await?;
    let (diff, diff_truncated) = git::browse::diff_range(git_dir, &base, &head, max_bytes).await?;
    let range = format!("{base}..{head}");
    let commits = git::browse::log(git_dir, &range, usize::MAX, None).await?;
    Ok(MrDiff {
        stat,
        diff,
        commits,
        truncated: stat_truncated || diff_truncated,
        head_sha,
    })
}

/// The `(base, head)` pair [`diff`] compares, or `None` when there is
/// nothing left to compare at all.
///
/// Normally that is simply `(target_branch, source_branch)`. The reason it
/// needs resolving at all is that a *merged* merge request usually outlives
/// its source branch — the merge form's own "delete branch" checkbox
/// removes it — and every `git diff base...head` behind the merge-request
/// page then failed on an unknown revision, so viewing a closed merge
/// request returned a 500.
///
/// The fallback compares the merge commit against its own first parent,
/// which for both a merge and a squash is exactly what the merge request
/// landed on the target. A rebase-merged one is the imperfect case: its
/// recorded sha is the last replayed commit, so only that commit shows —
/// still an honest, readable page rather than an error, and the commit
/// list beside it says the same.
///
/// `None` (an empty diff, no error) is the last resort: a merge request
/// closed *without* merging whose branch was then deleted has no surviving
/// endpoint to reconstruct anything from.
async fn diff_endpoints(
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
    head: Option<&str>,
) -> Result<Option<(String, String)>> {
    if let Some(head) = head
        && git::browse::resolve_commit(git_dir, &mr.target_branch).await?.is_some()
        // A merged merge request whose branch outlived the merge is the one
        // case where the live pair says nothing: the source is now an
        // ancestor of the target, so `base...head` is empty and the page
        // claimed a merge that plainly changed things had no changes at
        // all. Fall through to the merge commit, which still holds them.
        // Only when it really is contained -- a rebase-merged branch keeps
        // its original commits, which aren't in the target under those
        // shas, and comparing them is still the truest answer available.
        && !git::is_ancestor(git_dir, head, &mr.target_branch).await.unwrap_or(false)
    {
        return Ok(Some((mr.target_branch.clone(), head.to_string())));
    }
    if let Some(merge) = mr.merge_commit_sha.as_deref()
        && git::browse::resolve_commit(git_dir, merge).await?.is_some()
    {
        // Three-dot against the merge's own first parent is the same set of
        // changes two-dot would give (the first parent *is* the merge base
        // of the pair), and keeps this on the identical code path the
        // normal case uses.
        return Ok(Some((format!("{merge}^"), merge.to_string())));
    }
    Ok(None)
}

/// Whether this MR would merge cleanly right now: `None` for a clean
/// merge, `Some(paths)` for the files that conflict. Dry-run only —
/// `git merge-tree` writes nothing beyond git's own scratch objects, so
/// unlike [`merge`] this can be called on a plain page render.
///
/// Deliberately probes the `Merge` strategy alone even though an MR can be
/// merged three ways: `Squash` computes the identical tree (it differs
/// only in how many parents the commit gets), and `Rebase` replays commit
/// by commit, so a conflict there depends on which commit you stop at.
/// Reporting "merge and squash would conflict here" is honest for two of
/// the three and never a false *clean* for the third — a rebase that
/// conflicts always has at least one conflicting path in this set too.
///
/// Errors like a deleted branch or fork surface as `Ok(None)`, not `Err`:
/// this only ever decorates a page, and a merge attempt reports the real
/// reason properly. A view must not 500 because a probe couldn't run.
pub async fn conflicts(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
) -> Result<Option<Vec<String>>> {
    let Ok(Some(head_ref)) = fetch_source_ref(ctx, target, git_dir, mr).await else {
        return Ok(None);
    };
    let (manifest, _etag) = target.remote.get_manifest().await?;
    let Some(target_sha) = manifest.refs.get(&format!("refs/heads/{}", mr.target_branch)).cloned() else {
        return Ok(None);
    };
    let Some(head_sha) = git::browse::resolve_commit(git_dir, &head_ref).await? else {
        return Ok(None);
    };
    match git::merge_tree(git_dir, &target_sha, &head_sha, None).await {
        Ok(git::MergeTreeOutcome::Conflicted(paths)) => Ok(Some(paths)),
        Ok(git::MergeTreeOutcome::Clean(_)) => Ok(None),
        // Any failure is "can't tell" here, because this only decorates a
        // page (see the doc above); a merge attempt reports the real reason.
        Err(_) => Ok(None),
    }
}

/// Whether this merge request could be merged by moving the target branch
/// alone — the target is still an ancestor of the source, nothing diverged.
/// Read-only, and tolerant like [`conflicts`] of a branch that has since
/// gone: a probe that only decorates a page must never fail the page.
pub async fn fast_forwardable(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
) -> Result<bool> {
    let Ok(Some(head_ref)) = fetch_source_ref(ctx, target, git_dir, mr).await else {
        return Ok(false);
    };
    let (manifest, _etag) = target.remote.get_manifest().await?;
    let Some(target_sha) = manifest.refs.get(&format!("refs/heads/{}", mr.target_branch)).cloned() else {
        return Ok(false);
    };
    let Some(head_sha) = git::browse::resolve_commit(git_dir, &head_ref).await? else {
        return Ok(false);
    };
    Ok(git::is_ancestor(git_dir, &target_sha, &head_sha).await.unwrap_or(false))
}

pub enum MergeOutcome {
    Merged(String),
    Conflict(Vec<String>),
}

/// Computes the final sha to fast-forward the target branch to, per
/// `strategy`. Doesn't touch the manifest or the MR's own metadata — [`merge`]
/// does that once for all three strategies, since it's identical either way.
///
/// - `Merge`: a real 3-way merge commit with both `target_sha`/`head_sha` as
///   parents, same as today.
/// - `Squash`: the same 3-way merge tree, but a single-parent commit (just
///   `target_sha`) — the source branch's own commits never become ancestors
///   of the target, only their combined diff does. Message lists each
///   squashed commit's subject under the MR title, same shape GitHub's
///   squash-merge produces.
/// - `Rebase`: replays each source commit onto the target tip one at a time
///   via [`git::merge_tree`]'s `merge_base` override (cherry-pick
///   semantics), preserving each commit's own author/date. Bails if any
///   replayed commit is itself a merge commit or a root commit — a linear
///   MR branch never hits either, and guessing a merge base for one would
///   silently replay the wrong diff (see [`git::RebaseCommit`]'s doc
///   comment).
async fn merge_commit(
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
    target_sha: &str,
    head_sha: &str,
    strategy: MergeStrategy,
    merger: (&str, &str),
    signing_key: Option<&std::path::Path>,
) -> Result<MergeOutcome> {
    let merge_date = git_date_now();
    let merger_ident = (merger.0, merger.1, merge_date.as_str());
    // Author stays whoever asked for the merge; committer becomes the
    // instance whenever it signs. Git checks an SSH signature against the
    // allowed-signers principal for the *committer* address, so a signed
    // commit has to be committed by the identity that owns the key — the
    // same author/committer split GitHub's own web-made commits use.
    let committer_ident = if signing_key.is_some() {
        (
            git::signing::INSTANCE_NAME,
            git::signing::INSTANCE_EMAIL,
            merge_date.as_str(),
        )
    } else {
        merger_ident
    };
    match strategy {
        // Handled entirely by [`merge`] before it ever gets here: a
        // fast-forward creates no commit, so there is nothing for this
        // function — whose only job is building one — to do.
        MergeStrategy::FastForward => Ok(MergeOutcome::Merged(head_sha.to_string())),
        MergeStrategy::Merge => {
            let tree = match git::merge_tree(git_dir, target_sha, head_sha, None).await? {
                git::MergeTreeOutcome::Conflicted(paths) => return Ok(MergeOutcome::Conflict(paths)),
                git::MergeTreeOutcome::Clean(tree) => tree,
            };
            let message = format!(
                "Merge merge request #{} from {}\n\n{}",
                mr.number, mr.source_branch, mr.title
            );
            let sha = git::commit_tree(
                git_dir,
                &tree,
                &[target_sha, head_sha],
                &message,
                merger_ident,
                committer_ident,
                signing_key,
            )
            .await?;
            Ok(MergeOutcome::Merged(sha))
        }
        MergeStrategy::Squash => {
            let tree = match git::merge_tree(git_dir, target_sha, head_sha, None).await? {
                git::MergeTreeOutcome::Conflicted(paths) => return Ok(MergeOutcome::Conflict(paths)),
                git::MergeTreeOutcome::Clean(tree) => tree,
            };
            let range = format!("{target_sha}..{head_sha}");
            let mut commits = git::browse::log(git_dir, &range, usize::MAX, None).await?;
            commits.reverse(); // browse::log is newest-first; a squash body reads oldest-first
            let mut message = format!("{} (#{})\n", mr.title, mr.number);
            for commit in &commits {
                message.push_str(&format!("\n* {}", commit.subject));
            }
            let sha = git::commit_tree(
                git_dir,
                &tree,
                &[target_sha],
                &message,
                merger_ident,
                committer_ident,
                signing_key,
            )
            .await?;
            Ok(MergeOutcome::Merged(sha))
        }
        MergeStrategy::Rebase => {
            let range = format!("{target_sha}..{head_sha}");
            let shas = git::rev_list_range(git_dir, &range).await?;
            let mut new_tip = target_sha.to_string();
            for sha in shas {
                let commit = git::commit_detail_for_rebase(git_dir, &sha).await?;
                let [parent] = commit.parents.as_slice() else {
                    return Err(reject(
                        RejectionKind::Blocked,
                        format!(
                            "can't rebase merge request #{}: commit {sha} isn't a single-parent commit (merge or root commit in the source branch)",
                            mr.number
                        ),
                    ));
                };
                let tree = match git::merge_tree(git_dir, &new_tip, &sha, Some(parent)).await? {
                    git::MergeTreeOutcome::Conflicted(paths) => return Ok(MergeOutcome::Conflict(paths)),
                    git::MergeTreeOutcome::Clean(tree) => tree,
                };
                new_tip = git::commit_tree(
                    git_dir,
                    &tree,
                    &[&new_tip],
                    &commit.message,
                    (&commit.author_name, &commit.author_email, &commit.author_date),
                    committer_ident,
                    signing_key,
                )
                .await?;
            }
            Ok(MergeOutcome::Merged(new_tip))
        }
    }
}

/// The `CODEOWNERS` file location this codebase checks — repo root only,
/// unlike GitHub's own fallback chain (`.github/CODEOWNERS`,
/// `docs/CODEOWNERS`) — one location is enough for what this feature needs
/// to cover.
const CODEOWNERS_PATH: &str = "CODEOWNERS";

/// GitHub's own ceiling for the file, so one that works there works here.
const MAX_CODEOWNERS_BYTES: u64 = 3 * 1024 * 1024;

/// Every rule can be tried against every changed path, and
/// [`MAX_CODEOWNERS_BYTES`] alone leaves room for hundreds of thousands.
const MAX_CODEOWNERS_RULES: usize = 10_000;

/// The rules of the `CODEOWNERS` at `target_sha`, the tip of `target_branch`;
/// none when there is no such file (nothing, a folder, a submodule).
///
/// # Errors
///
/// A [`RejectionKind::Blocked`] when it is a symlink or over
/// [`MAX_CODEOWNERS_BYTES`] or [`MAX_CODEOWNERS_RULES`], or git failing to
/// read it: taking any of those for no file, or keeping only the rules that
/// fit, would drop reviewers it names without anyone noticing.
async fn codeowners_rules(
    git_dir: &Path,
    target_branch: &str,
    target_sha: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Vec<git::codeowners::Rule>> {
    let root = git::browse::ls_tree(git_dir, target_sha, "")
        .await
        .context("looking for CODEOWNERS in the target branch")?;
    let Some(entry) = root
        .into_iter()
        .find(|entry| entry.name == CODEOWNERS_PATH && entry.kind == "blob")
    else {
        return Ok(Vec::new());
    };
    // Not followed: its target can be a path outside the repo.
    if entry.mode == "120000" {
        return Err(reject(
            RejectionKind::Blocked,
            msg::merge_request_codeowners_is_symlink(locale, target_branch),
        ));
    }
    let (bytes, cut_short) = git::browse::read_blob_capped(git_dir, &entry.sha, MAX_CODEOWNERS_BYTES)
        .await
        .context("reading CODEOWNERS of the target branch")?;
    if cut_short {
        return Err(reject(
            RejectionKind::Blocked,
            msg::merge_request_codeowners_too_large(locale, target_branch, MAX_CODEOWNERS_BYTES >> 20),
        ));
    }
    let rules = git::codeowners::parse(&String::from_utf8_lossy(&bytes));
    if rules.len() > MAX_CODEOWNERS_RULES {
        return Err(reject(
            RejectionKind::Blocked,
            msg::merge_request_codeowners_too_many_rules(locale, target_branch, MAX_CODEOWNERS_RULES),
        ));
    }
    Ok(rules)
}

/// How many of the people `CODEOWNERS` asks for are looked up to explain a
/// refused merge: the file can name any number, and each one reads the bucket.
const MAX_CODEOWNERS_LOOKUPS: usize = 20;

struct RequiredReviewers {
    names: BTreeSet<String>,
    /// Those of `names` that `CODEOWNERS` asks for, whether or not the repo's
    /// settings do too.
    codeowners: BTreeSet<String>,
}

/// Everyone who has to approve `mr` before it merges: the repo's own
/// `RepoConfig::required_reviewers` plus whoever `CODEOWNERS` names for a
/// path it touches. The MR's own author is left out even if named:
/// self-approval is already blocked elsewhere ([`add_review`]), so requiring
/// it would make such an MR permanently unmergeable. `CODEOWNERS` is read
/// from the *target* branch's tree at `target_sha` (the state this MR would
/// land against), same "target's rules apply" convention GitHub's own feature
/// uses; [`codeowners_rules`] says which files it refuses.
async fn required_reviewers(
    repo_config: &RepoConfig,
    git_dir: &Path,
    mr: &MergeRequestMeta,
    target_sha: &str,
    head_sha: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<RequiredReviewers> {
    let mut names = repo_config.required_reviewers.clone();
    let mut codeowners = BTreeSet::new();

    let rules = codeowners_rules(git_dir, &mr.target_branch, target_sha, locale).await?;
    if !rules.is_empty() {
        let paths = git::browse::diff_range_name_only(git_dir, target_sha, head_sha).await?;
        // Every rule against every path: a large file and a large merge
        // request keep a thread busy for long enough to stall other requests.
        codeowners = tokio::task::spawn_blocking(move || git::codeowners::owners_for_paths(&rules, &paths))
            .await
            .context("matching CODEOWNERS against the changed paths")?;
        codeowners.remove(&mr.author);
        names.extend(codeowners.iter().cloned());
    }

    names.remove(&mr.author);
    Ok(RequiredReviewers { names, codeowners })
}

/// Which of `owners`, asked for by `CODEOWNERS`, hold no grant on the repo that
/// makes their approval count, so that waiting for it never ends; only the first
/// [`MAX_CODEOWNERS_LOOKUPS`] are looked at.
///
/// # Errors
///
/// When an account or the repo's group chain can't be read.
async fn codeowners_without_grant(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_config: &RepoConfig,
    owners: impl Iterator<Item = &String>,
) -> Result<Vec<String>> {
    let mut without = Vec::new();
    for name in owners.take(MAX_CODEOWNERS_LOOKUPS) {
        // A team or an email, as GitHub's file allows, is no username, and must
        // not reach the storage key an account is read from.
        if access::validate_username(name).is_err()
            || !crate::domain::repo::can_approve(ctx, &repo_config.full_name, &target.uid, name).await?
        {
            without.push(name.clone());
        }
    }
    Ok(without)
}

/// Both sorted.
struct MissingReviewers {
    names: Vec<String>,
    /// Those of `names` who did approve, but hold no grant on the repo that
    /// makes it count.
    approved_without_grant: Vec<String>,
}

/// Which of `required` still have to approve, by the reviews that count.
fn missing_required_reviewers(required: BTreeSet<String>, reviews: &CountedReviews) -> MissingReviewers {
    let approved = |summary: &ReviewSummary, name: &String| summary.approved_by.binary_search(name).is_ok();
    let names: Vec<String> = required
        .into_iter()
        .filter(|name| !approved(&reviews.counted, name))
        .collect();
    let approved_without_grant = names
        .iter()
        .filter(|name| approved(&reviews.discounted, name))
        .cloned()
        .collect();
    MissingReviewers {
        names,
        approved_without_grant,
    }
}

/// What every gate of [`merge`] passed with, read once so the write lands
/// exactly what was checked.
struct Ready {
    mr: MergeRequestMeta,
    mr_etag: Option<String>,
    manifest: Manifest,
    manifest_etag: Option<String>,
    target_ref: String,
    target_sha: String,
    head_sha: String,
    repo_config: RepoConfig,
}

/// Runs every gate [`merge`] has before it builds anything, in the mirror
/// at `git_dir` (the target's, its lock held by the caller).
async fn ready(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &Path,
    number: u64,
    strategy: &MergeStrategy,
    locale: gitquarry_i18n::Locale,
) -> Result<Ready> {
    let backend = ctx.backend();
    let (mr, mr_etag) = merge_requests::get_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, number).await?;
    let mr = mr.ok_or_else(|| not_found(number, locale))?;
    if mr.status != MrStatus::Open {
        return Err(reject(
            RejectionKind::WrongStatus,
            msg::merge_request_wrong_status(locale),
        ));
    }
    if mr.is_draft {
        return Err(reject(RejectionKind::WrongStatus, msg::merge_request_is_draft(locale)));
    }
    let gone = |branch: &str| {
        reject(
            RejectionKind::Blocked,
            gitquarry_i18n::shared::repo::not_a_branch(locale, branch),
        )
    };
    let head_ref = match fetch_source_ref(ctx, target, git_dir, &mr).await {
        Ok(head_ref) => head_ref,
        // Git fails the same way on a branch the fork no longer has as on a
        // real fault; only the first is a refusal.
        Err(e) => {
            let deleted = match source_fork(ctx, &mr).await? {
                Some(source) => !branch_exists(&source.remote, &mr.source_branch).await?,
                None => false,
            };
            return Err(if deleted { gone(&mr.source_branch) } else { e });
        }
    };

    let (manifest, manifest_etag) = target.remote.get_manifest().await?;
    let target_ref = format!("refs/heads/{}", mr.target_branch);
    let target_sha = manifest
        .refs
        .get(&target_ref)
        .cloned()
        .ok_or_else(|| gone(&mr.target_branch))?;
    let head_ref =
        head_ref.ok_or_else(|| reject(RejectionKind::Blocked, msg::merge_request_source_repo_gone(locale)))?;
    let head_sha = git::browse::resolve_commit(git_dir, &head_ref)
        .await?
        .ok_or_else(|| gone(&mr.source_branch))?;

    // Judged against `head_sha`, the commit this call is about to land, not
    // the head anyone saw earlier: an approval of any other head approves
    // code that isn't the code being merged.
    let reviews = list_reviews(ctx, target, number).await?;
    let (repo_config, _etag) = target.remote.get_repo_config().await?;
    let reviews = counted_reviews(ctx, target, &repo_config.full_name, &reviews, Some(&head_sha)).await?;
    if !reviews.counted.changes_requested_by.is_empty() {
        return Err(reject(
            RejectionKind::Blocked,
            msg::merge_request_changes_requested_pending(locale),
        ));
    }

    let RequiredReviewers {
        names: required,
        codeowners,
    } = required_reviewers(&repo_config, git_dir, &mr, &target_sha, &head_sha, locale).await?;
    let MissingReviewers {
        names: missing,
        mut approved_without_grant,
    } = missing_required_reviewers(required, &reviews);
    if !missing.is_empty() {
        let mut message = msg::merge_request_missing_required_reviewers(locale, &missing.join(", "));
        let mut without_grant =
            crate::domain::repo::required_reviewers_without_grant(ctx, &target.uid, &repo_config).await?;
        without_grant.retain(|name| missing.contains(name));
        approved_without_grant.retain(|name| !without_grant.contains(name));
        if !without_grant.is_empty() {
            let names = without_grant.into_iter().collect::<Vec<_>>().join(", ");
            message.push_str("; ");
            message.push_str(&msg::required_reviewers_without_grant(locale, &names));
        }
        // One who did approve is explained below instead.
        let approved = &reviews.discounted.approved_by;
        let waited_for = codeowners
            .iter()
            .filter(|name| missing.contains(name) && approved.binary_search(name).is_err());
        let owners_without_grant = codeowners_without_grant(ctx, target, &repo_config, waited_for).await?;
        if !owners_without_grant.is_empty() {
            message.push_str("; ");
            message.push_str(&msg::merge_request_codeowners_without_grant(
                locale,
                &mr.target_branch,
                &owners_without_grant.join(", "),
            ));
        }
        if !approved_without_grant.is_empty() {
            message.push_str("; ");
            message.push_str(&msg::merge_request_approvals_without_grant(
                locale,
                &approved_without_grant.join(", "),
            ));
        }
        return Err(reject_naming(
            RejectionKind::Blocked,
            message,
            msg::merge_request_missing_required_approvals(locale),
        ));
    }
    if *strategy == MergeStrategy::FastForward && !git::is_ancestor(git_dir, &target_sha, &head_sha).await? {
        return Err(reject(
            RejectionKind::Blocked,
            msg::merge_request_not_fast_forwardable(locale, &mr.target_branch),
        ));
    }
    Ok(Ready {
        mr,
        mr_etag,
        manifest,
        manifest_etag,
        target_ref,
        target_sha,
        head_sha,
        repo_config,
    })
}

/// What [`preview_merge`] found.
pub enum MergePreview {
    /// Every gate passes and no conflict was found: the target branch at
    /// `target_sha` would take the source at `head_sha`.
    Clean {
        target_sha: String,
        head_sha: String,
    },
    Conflict(Vec<String>),
}

/// Every gate [`merge`] runs, refused for the same reasons, then for a
/// strategy that builds a commit the same `git merge-tree` probe
/// [`conflicts`] makes. Writes no bucket object, ref, key or merge request;
/// the probe only leaves git's own scratch objects in the mirror. For
/// [`MergeStrategy::Rebase`] the probe merges the whole branch at once, so
/// a replay that conflicts commit by commit can still pass it.
pub async fn preview_merge(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    strategy: &MergeStrategy,
    locale: gitquarry_i18n::Locale,
) -> Result<MergePreview> {
    let mirror = ctx.open_mirror(target).await?;
    let Ready {
        target_sha, head_sha, ..
    } = ready(ctx, target, &mirror.path, number, strategy, locale).await?;
    if *strategy != MergeStrategy::FastForward
        && let git::MergeTreeOutcome::Conflicted(paths) =
            git::merge_tree(&mirror.path, &target_sha, &head_sha, None).await?
    {
        return Ok(MergePreview::Conflict(paths));
    }
    Ok(MergePreview::Clean { target_sha, head_sha })
}

/// [`merge`], then, when `delete_source` is set and the merge landed,
/// deletes a same-repo merge request's source branch with
/// [`crate::domain::repo::delete_branch_at`]. Best-effort: a protected or
/// default branch, or one that is no longer at the merged commit, stays and
/// the merge still stands: what was pushed to it meanwhile isn't merged. A
/// cross-fork source branch lives on the fork and is never touched. The
/// `bool` is whether the branch was deleted.
pub async fn merge_and_delete_source(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    merged_by: &str,
    strategy: MergeStrategy,
    delete_source: bool,
    locale: gitquarry_i18n::Locale,
) -> Result<(MergeOutcome, bool)> {
    let source_branch = get(ctx, target, number)
        .await?
        .filter(|mr| mr.source_repo == target.uid)
        .map(|mr| mr.source_branch);
    let (outcome, head_sha) = land(ctx, target, number, merged_by, strategy, locale).await?;
    let deleted = match (&outcome, source_branch) {
        (MergeOutcome::Merged(_), Some(branch)) if delete_source => matches!(
            crate::domain::repo::delete_branch_at(target, &branch, &head_sha, locale).await,
            Ok(Cas::Ok)
        ),
        _ => false,
    };
    Ok((outcome, deleted))
}

/// How many times `merge` tries to write the manifest, each retry over a
/// fresh read, before reporting Raced — usually one retry clears the 30 s
/// settings cache (kb #213).
const MERGE_MAX_ATTEMPTS: u32 = 4;

/// Points `target_ref` at `merge_sha` in the bucket, only while it is still at
/// `target_sha`, the tip the gates and the merge were computed against. Each
/// retry starts from the manifest it just read: writing any earlier ref list
/// under the fresh etag would undo every push that landed in between.
///
/// What `merge_sha` adds to `target_sha` is packed from `git_dir` and uploaded
/// before each attempt, not once: the write that won may be a repack's, which
/// deletes the packs no ref needed when it read them. If the repo was purged
/// meanwhile, those packs are deleted again and the answer is `Conflict`.
async fn move_target_ref(
    remote: &Remote,
    git_dir: &Path,
    read: (Manifest, Option<String>),
    target_ref: &str,
    target_sha: &str,
    merge_sha: &str,
) -> Result<Cas> {
    let mut uploaded = BTreeSet::new();
    let moved = write_target_ref(
        remote,
        git_dir,
        read,
        target_ref,
        (target_sha, merge_sha),
        &mut uploaded,
    )
    .await;
    if remote.store().purged_meanwhile(&uploaded).await {
        return Ok(Cas::Conflict);
    }
    moved
}

/// [`move_target_ref`] without its last look for a purge. Every pack that may
/// have reached the bucket is in `uploaded`, also on an error.
async fn write_target_ref(
    remote: &Remote,
    git_dir: &Path,
    (mut manifest, mut etag): (Manifest, Option<String>),
    target_ref: &str,
    (target_sha, merge_sha): (&str, &str),
    uploaded: &mut BTreeSet<String>,
) -> Result<Cas> {
    for attempt in 1..=MERGE_MAX_ATTEMPTS {
        match manifest.refs.get_mut(target_ref) {
            Some(sha) if sha == target_sha => *sha = merge_sha.to_string(),
            // The S3 client resends a request whose response was lost, so a
            // write that landed can still answer `Conflict`.
            Some(sha) if attempt > 1 && sha == merge_sha => return Ok(Cas::Ok),
            Some(_) | None => return Ok(Cas::Conflict),
        }
        let scratch = git::scratch_dir(git_dir)?;
        let have = [target_sha.to_string()];
        if let Some(pack) = git::pack_objects_for_push(git_dir, merge_sha, &have, scratch.path()).await? {
            uploaded.insert(pack.base_name.clone());
            remote
                .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
                .await?;
        }
        if remote.put_manifest(&manifest, etag.as_deref()).await? == Cas::Ok {
            return Ok(Cas::Ok);
        }
        if attempt < MERGE_MAX_ATTEMPTS {
            crate::storage::cas_retry_backoff(attempt).await;
            (manifest, etag) = remote.get_manifest().await?;
            if etag.is_none() {
                return Ok(Cas::Conflict);
            }
        }
    }
    Ok(Cas::Conflict)
}

/// Merges `number` into its target branch per `strategy` (or `Conflict`
/// with the conflicting paths, nothing written), then uploaded and
/// CAS-linked into the target's own manifest exactly the way a real push
/// would — reusing [`git::pack_objects_for_push`]/[`Remote::upload_pack`]
/// rather than inventing separate upload plumbing. See [`merge_commit`] for
/// how each strategy computes its final sha.
///
/// Unlike [`diff`], this opens the target's mirror itself: called directly
/// from a `POST /_merges/merge` request, not nested inside a `handler_repo`
/// GET view that already holds it, so there's no reentrant-lock risk here.
///
/// `Err` if `number` doesn't exist, isn't `Open`, is still a draft, has a
/// reviewer's latest verdict that counts ([`counted_reviews`]) at
/// [`ReviewVerdict::ChangesRequested`], or the
/// target branch or the source fork has since been deleted; a merge race (the target branch
/// moved between reading its manifest and the CAS write below) surfaces as
/// [`gitquarry_i18n::shared::cas_conflict`] — same "reload and retry" contract
/// every other CAS writer in this codebase already gives. The review-state
/// gate only checks for a pending *rejection* — it doesn't require any
/// approvals to exist, unlike a GitHub branch-protection rule.
pub async fn merge(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    merged_by: &str,
    strategy: MergeStrategy,
    locale: gitquarry_i18n::Locale,
) -> Result<MergeOutcome> {
    let (outcome, _head_sha) = land(ctx, target, number, merged_by, strategy, locale).await?;
    Ok(outcome)
}

/// [`merge`], along with the source's head that it merged or found in
/// conflict.
async fn land(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    merged_by: &str,
    strategy: MergeStrategy,
    locale: gitquarry_i18n::Locale,
) -> Result<(MergeOutcome, String)> {
    let backend = ctx.backend();
    let mirror = ctx.open_mirror(target).await?;
    let git_dir = &mirror.path;
    let Ready {
        mr,
        mr_etag,
        manifest,
        manifest_etag,
        target_ref,
        target_sha,
        head_sha,
        repo_config,
    } = ready(ctx, target, git_dir, number, &strategy, locale).await?;

    // Fast-forward builds nothing, so it needs no merger identity to stamp,
    // no signing key, and can't conflict: the branch moves to commits that
    // already exist, exactly as their author wrote — and signed — them.
    // Everything below (packing the new objects, the manifest CAS, the
    // metadata update) is identical either way, which is why this only
    // picks the sha.
    let merge_sha = if strategy == MergeStrategy::FastForward {
        head_sha.clone()
    } else {
        let (merger_name, merger_email) = merger_identity(ctx, merged_by).await?;
        // Loaded (and, the very first time, generated) only on the path
        // that actually builds a commit: a deploy that only ever
        // fast-forwards never mints a key at all.
        let key = git::signing::load_or_create(backend.as_ref(), &ctx.cipher).await?;
        let key_file = key.to_temp_file()?;
        match merge_commit(
            git_dir,
            &mr,
            &target_sha,
            &head_sha,
            strategy,
            (&merger_name, &merger_email),
            Some(key_file.path()),
        )
        .await?
        {
            MergeOutcome::Conflict(paths) => return Ok((MergeOutcome::Conflict(paths), head_sha)),
            MergeOutcome::Merged(sha) => sha,
        }
    };

    let closes_issues = repo_config
        .close_issues_on
        .closes_on(&target_ref, manifest.head.as_deref());
    let cas = move_target_ref(
        &target.remote,
        git_dir,
        (manifest, manifest_etag),
        &target_ref,
        &target_sha,
        &merge_sha,
    )
    .await?;
    if cas != Cas::Ok {
        return Err(reject(
            RejectionKind::Raced,
            gitquarry_i18n::shared::cas_conflict(locale),
        ));
    }
    // A real ssh/http push never goes through this function at all, so
    // without this call here the home page's "updated" stamp would silently
    // miss every merge — the single most common way code actually lands.
    // Any target branch counts, same as `mirror::hook::run_pre_receive_hook`.
    let range = format!("{target_sha}..{merge_sha}");
    let commits = git::rev_list_count(git_dir, &range).await.unwrap_or(0);
    crate::storage::settings::touch_last_push(
        backend.as_ref(),
        &ctx.cipher,
        &target.uid,
        commits.try_into().unwrap_or(u32::MAX),
        &mr.target_branch,
    )
    .await;
    // For the same reason, the push a client would have made: `push`
    // webhooks, the `repo.push` audit entry and `source_push_consumer` (an
    // open merge request whose source is this target branch) all see it.
    crate::events::emit(
        ctx,
        crate::events::RepoEvent::Push {
            repo_uid: target.uid.clone(),
            refs: vec![crate::events::RefUpdate {
                refname: target_ref,
                old: Some(target_sha),
                new: Some(merge_sha.clone()),
            }],
            pusher: Some(merged_by.to_string()),
        },
    );
    // Fired here, not after the metadata update below: the
    // merge commit landing on the target branch is what "merged" means,
    // and that CAS above just confirmed it — whatever happens to the MR's
    // own metadata afterward doesn't unmerge it (see [`record_merged`]).
    crate::events::emit(
        ctx,
        crate::events::RepoEvent::MergeRequest {
            repo_uid: target.uid.clone(),
            number,
            action: crate::events::MergeRequestAction::Merged,
            actor: Some(merged_by.to_string()),
            head_sha: Some(head_sha.clone()),
            merge_commit_sha: Some(merge_sha.clone()),
        },
    );
    // `gitquarry-tracker`'s own issue-auto-close logic — an in-process
    // `ctx.events` consumer before the tracker binary split
    // (`docs/tracker-binary-split-concept.md`), now a pushed notification
    // instead, since tracker is no longer in this process to register one.
    // Best-effort, same tolerance every other cross-process notification in
    // this codebase has (e.g. `mirror::gc::touch_last_access`): a merge that
    // already landed on the target branch must never fail because tracker
    // happened to be unreachable. The close rule is applied here, not in
    // tracker, because only core holds the repo config and `Manifest::head`;
    // not pushing at all also keeps an older tracker from closing anything.
    if let Some(tracker) = ctx.tracker.as_ref().filter(|_| closes_issues) {
        let notification = gitquarry_wire::tracker::MergeRequestMergedNotification {
            repo_uid: target.uid.clone(),
            mr_number: number,
            actor: merged_by.to_string(),
            title: mr.title.clone(),
            description: mr.description.clone(),
        };
        let url = format!(
            "{}/_internal/tracker/merge-request-merged",
            tracker.base_url.trim_end_matches('/')
        );
        let req = tracker
            .http
            .post(&url)
            .signed(&tracker.internal_token)
            .json(&notification);
        ctx.shutdown.spawn(async move {
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {}
                Ok(resp) => {
                    warn!(status = %resp.status(), "gitquarry-tracker refused the merged-MR notification");
                }
                Err(e) => warn!(error = %e, "couldn't notify gitquarry-tracker of a merged MR"),
            }
        });
    }

    record_merged(ctx, target, (mr, mr_etag), &merge_sha, merged_by).await?;

    Ok((MergeOutcome::Merged(merge_sha), head_sha))
}

/// Marks `mr` as merged at `merge_sha`, on top of whatever edit got in since
/// it was read: the target branch already has the commit, so this can only
/// catch up with it, never refuse it. Losing every attempt is a warning for
/// the same reason.
async fn record_merged(
    ctx: &AppContext,
    target: &ResolvedRepo,
    (mut mr, mut etag): (MergeRequestMeta, Option<String>),
    merge_sha: &str,
    merged_by: &str,
) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 6;
    let backend = ctx.backend();
    let number = mr.number;
    let stamp = now_stamp();
    for attempt in 1..=MAX_ATTEMPTS {
        mr.status = MrStatus::Merged;
        mr.merge_commit_sha = Some(merge_sha.to_string());
        mr.merged_by = Some(merged_by.to_string());
        mr.merged_at = Some(stamp.clone());
        mr.updated_at.clone_from(&stamp);
        let cas =
            merge_requests::put_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, &mr, etag.as_deref()).await?;
        if cas == Cas::Ok {
            return Ok(());
        }
        if attempt == MAX_ATTEMPTS {
            break;
        }
        crate::storage::cas_retry_backoff(attempt).await;
        let (current, current_etag) =
            merge_requests::get_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, number).await?;
        match current {
            Some(current) if current.status != MrStatus::Merged => (mr, etag) = (current, current_etag),
            Some(_) | None => return Ok(()),
        }
    }
    warn!(number, repo = %target.uid, "merge request merged, but edits kept it from being marked as merged");
    Ok(())
}

/// Records an MR as merged without touching git at all — `mirror::external`'s
/// Track B MR sync calls this when it observes upstream (GitHub/GitLab/
/// Codeberg) already reports a linked MR as merged: that merge already
/// happened on the provider's side, and its merge commit arrives locally
/// through Track A's own pull-mirror sync, not through [`merge`]'s real
/// `merge-tree`/`commit-tree` path — calling that here would create a
/// second, redundant local merge commit alongside the one already inbound.
/// Idempotent: already-`Merged` is a no-op success, not an error, since a
/// later sync tick re-observing the same upstream merge is the expected
/// steady state, not a bug.
pub async fn mark_merged_externally(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    merge_commit_sha: &str,
    merged_by: Option<&str>,
) -> Result<()> {
    let backend = ctx.backend();
    let (mr, etag) = merge_requests::get_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, number).await?;
    let Some(mut mr) = mr else {
        bail!("no such merge request: #{number}");
    };
    if mr.status == MrStatus::Merged {
        return Ok(());
    }
    let stamp = now_stamp();
    mr.status = MrStatus::Merged;
    mr.merge_commit_sha = Some(merge_commit_sha.to_string());
    mr.merged_by = merged_by.map(str::to_string);
    mr.merged_at = Some(stamp.clone());
    mr.updated_at = stamp;
    match merge_requests::put_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, &mr, etag.as_deref()).await? {
        Cas::Ok => {
            // No actor: `merged_by` is an upstream login, not a user here.
            crate::events::emit(
                ctx,
                crate::events::RepoEvent::MergeRequest {
                    repo_uid: target.uid.clone(),
                    number,
                    action: crate::events::MergeRequestAction::Merged,
                    actor: None,
                    head_sha: event_head(ctx, target, &mr).await,
                    merge_commit_sha: Some(merge_commit_sha.to_string()),
                },
            );
            Ok(())
        }
        Cas::Conflict => bail!("concurrent edit while marking merge request #{number} merged externally"),
    }
}
