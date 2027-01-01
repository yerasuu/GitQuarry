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
//! to see a fork's objects, so [`diff()`]/[`merge()`] fetch them on demand via
//! [`crate::git::fetch_local`], under no ref and never persisted to the
//! target's own manifest (see [`diff::fetch_source_ref`]'s own doc comment).
//!
//! Every refusal made on purpose is a [`Rejection`], so a caller can tell
//! one from a storage failure. The `preview_*` functions run every check
//! their writing counterpart runs and write nothing, for a dry run.

mod diff;
mod issue_links;
mod merge;
mod push;
mod rejection;
mod review;
mod state;
mod tracker_push;

pub use diff::{Compared, MrDiff, compared, conflicts, diff, fast_forwardable};
pub use issue_links::{ClosingBranches, linked, require_links_editable};
pub use merge::{MergeOutcome, MergePreview, mark_merged_externally, merge, merge_and_delete_source, preview_merge};
pub(crate) use merge::{git_date_now, merger_identity};
pub use push::source_push_consumer;
pub use rejection::{Rejection, RejectionKind};
pub use review::{
    CountedReviews, NewReview, ReviewSummary, add_review, counted_reviews, list_readable_reviews, list_reviews,
    preview_review, review_is_current, review_summary, visit_readable_reviews,
};
pub use state::{StateChange, StatusFilter, matches_query, may_manage, may_merge};

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::auth::entities::User;
use crate::git;
use crate::storage::Cas;
use crate::storage::merge_requests::{self, CommentAnchor, MergeRequestMeta, MrComment, MrStatus};
use crate::storage::remote::Remote;
use crate::storage::uid::Uid;
use anyhow::{Context, Result, bail};
use gitquarry_i18n::shared::merge_request as msg;
use gitquarry_wire::PartialListing;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::without_contents;
use rejection::reject;
use std::collections::BTreeSet;
use tracing::warn;

/// The account that `username` names now. `None` too for a name that is no
/// username, as an imported author's, which must not reach a storage key. Past the
/// cache: another process may have just deleted the account and made it again.
async fn account_named(ctx: &AppContext, username: &str) -> Result<Option<User>> {
    if access::validate_username(username).is_err() {
        return Ok(None);
    }
    let (user, _etag) = access::get_user(ctx.latest_backend().as_ref(), &ctx.cipher, username).await?;
    Ok(user)
}

async fn branch_exists(remote: &Remote, branch: &str) -> Result<bool> {
    let name = format!("refs/heads/{branch}");
    let (manifest, _etag) = remote.get_manifest_with([&name]).await?;
    Ok(manifest.refs.contains_key(&name))
}

/// Leaves this process's cache no older than this call in what decides a merge
/// of `number`: the merge request itself, which another instance may have
/// closed, and the branches of both repos, which the hook of a push moves from
/// a process of its own. A merge can't tell by itself that it read an outdated
/// source head: it would land it, and nothing would conflict.
///
/// The caller must hold no [`crate::app::Mirror`] that it goes on to use, since
/// only one opened after this follows the branches.
///
/// # Errors
///
/// The bucket can't be read. A merge request or a repo that isn't there is left
/// for the caller to find out.
pub(crate) async fn refresh(ctx: &AppContext, target: &ResolvedRepo, number: u64) -> Result<()> {
    let latest = ctx.latest_backend();
    let (mr, _etag) = merge_requests::get_merge_request(latest.as_ref(), &ctx.cipher, &target.uid, number).await?;
    let Some(mr) = mr else {
        return Ok(());
    };
    target.remote.get_latest_manifest().await?;
    if mr.source_repo != target.uid
        && let Some(fork) = source_fork(ctx, &mr).await?
    {
        fork.remote.get_latest_manifest().await?;
    }
    Ok(())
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
/// the title, its body (cut to the length limit of a text) the description —
/// the same thing a `git request-pull`
/// or a one-commit GitHub MR does, and the only description an MR
/// necessarily already has.
///
/// The title is also *validated* here, which [`create`] never did before —
/// only [`edit_metadata`] ran `validate_issue_title`, so an MR could be created with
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
        let mut body = crate::validate::normalize_newlines(&body).into_owned();
        crate::validate::truncate_text_body(&mut body);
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
/// `Err` if the target is archived (the source may be), if `new.source_repo`
/// isn't the target itself or one of its live forks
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
    require_unarchived(target, locale).await?;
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
                gitquarry_i18n::shared::repo::not_a_branch(locale, branch),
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
        author_uid: account_named(ctx, new.author).await?.map(|user| user.uid),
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
/// number, refused for the same reasons, and has the tracker record it on
/// the issues it mentions.
pub async fn create(
    ctx: &AppContext,
    target: &ResolvedRepo,
    new: NewMergeRequest<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<MergeRequestMeta> {
    let mr = store(ctx, target, preview_create(ctx, target, &new, locale).await?).await?;
    tracker_push::referenced(ctx, target, mr.number, tracker_push::mentioned_issues(&mr), &mr.author);
    Ok(mr)
}

/// [`create`] for a merge request copied from another forge: the `#N` in its
/// text are that forge's numbers, so no issue here is told of them. Its
/// author has no account here, so none is recorded: what keeps one from passing for
/// them is that the name given isn't a valid username (`host/login`).
pub async fn import(
    ctx: &AppContext,
    target: &ResolvedRepo,
    new: NewMergeRequest<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<MergeRequestMeta> {
    let mut mr = preview_create(ctx, target, &new, locale).await?;
    mr.author_uid = None;
    store(ctx, target, mr).await
}

/// Mints the number of `mr` and writes it.
async fn store(ctx: &AppContext, target: &ResolvedRepo, mut mr: MergeRequestMeta) -> Result<MergeRequestMeta> {
    let backend = ctx.backend();
    merge_requests::create_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, &mut mr).await?;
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

fn archived(locale: gitquarry_i18n::Locale) -> anyhow::Error {
    reject(
        RejectionKind::Archived,
        gitquarry_i18n::shared::repo::repo_is_archived(locale),
    )
}

/// Refuses a change to the merge requests of an archived `target`. Asked here
/// besides at each edge because federation and the mirrors only pass by here.
async fn require_unarchived(target: &ResolvedRepo, locale: gitquarry_i18n::Locale) -> Result<()> {
    if target.remote.get_repo_config_uncached().await?.archived {
        return Err(archived(locale));
    }
    Ok(())
}

fn not_found(number: u64, locale: gitquarry_i18n::Locale) -> anyhow::Error {
    reject(RejectionKind::NotFound, msg::merge_request_not_found(locale, number))
}

/// Applies `change` to `number` in one get/CAS-put; closing and reopening
/// also emit their event, naming `actor` as who acted. `Err` if `number`
/// doesn't exist, the repo is archived or [`StateChange::apply`] refuses it.
pub async fn change_state(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    change: StateChange,
    actor: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    require_unarchived(target, locale).await?;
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
/// the event and on the issues the edit makes it mention.
pub async fn edit_metadata(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    edit: MrMetadataEdit<'_>,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let Edited {
        mr,
        etag,
        newly_mentioned,
    } = edited(ctx, target, number, &edit, locale).await?;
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
        tracker_push::referenced(ctx, target, number, newly_mentioned, actor);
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
    Ok(edited(ctx, target, number, edit, locale).await?.mr)
}

struct Edited {
    mr: MergeRequestMeta,
    /// The one `mr` was read at.
    etag: Option<String>,
    /// Issues the edit makes `mr` mention that it didn't before.
    newly_mentioned: BTreeSet<u64>,
}

/// `number` with `edit` applied.
async fn edited(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    edit: &MrMetadataEdit<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<Edited> {
    let title =
        crate::validate::validate_issue_title(edit.title).map_err(|e| reject(RejectionKind::Invalid, e.to_string()))?;
    let config = target.remote.get_repo_config_uncached().await?;
    if config.archived {
        return Err(archived(locale));
    }
    let known_labels: BTreeSet<&str> = config.labels.iter().map(|l| l.name.as_str()).collect();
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

    let mentioned = tracker_push::mentioned_issues(&mr);
    mr.title = title;
    mr.description = edit.description.to_string();
    let newly_mentioned = &tracker_push::mentioned_issues(&mr) - &mentioned;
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
    Ok(Edited {
        mr,
        etag,
        newly_mentioned,
    })
}

/// `Err` if the repo is archived or `number` doesn't exist — a comment can't be left on an MR that
/// was never created (or was, somewhere else, but not on this repo).
/// Gives the comment as stored with its key, as [`list_comments`] does.
pub async fn add_comment(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    author: &str,
    body: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(String, MrComment)> {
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
) -> Result<(String, MrComment)> {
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
) -> Result<(String, MrComment)> {
    require_unarchived(target, locale).await?;
    if get(ctx, target, number).await?.is_none() {
        return Err(not_found(number, locale));
    }
    let comment = MrComment {
        author: author.to_string(),
        author_uid: account_named(ctx, author).await?.map(|user| user.uid),
        body: body.to_string(),
        created_at: now_stamp(),
        anchor,
        ..Default::default()
    };
    let id = merge_requests::add_mr_comment(ctx.backend().as_ref(), &ctx.cipher, &target.uid, number, &comment).await?;
    crate::events::emit(
        ctx,
        crate::events::RepoEvent::MergeRequestComment {
            repo_uid: target.uid.clone(),
            number,
            author: comment.author.clone(),
        },
    );
    Ok((id, comment))
}

/// Oldest first, each paired with the storage key `edit_comment`/
/// `delete_comment` need to target it — same shape
/// `domain::issue::list_comments` already returns.
pub async fn list_comments(ctx: &AppContext, target: &ResolvedRepo, number: u64) -> Result<Vec<(String, MrComment)>> {
    let backend = ctx.backend();
    merge_requests::list_mr_comments_with_keys(&backend, &ctx.cipher, &target.uid, number).await
}

/// [`list_comments`] for a page that shows them: one that can't be parsed is
/// counted, and the page must say so.
///
/// # Errors
///
/// The listing, or a comment that can't be read or decrypted.
pub async fn list_readable_comments(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
) -> Result<PartialListing<(String, MrComment)>> {
    merge_requests::list_readable_mr_comments_with_keys(&ctx.backend(), &ctx.cipher, &target.uid, number).await
}

/// [`list_readable_comments`] for a caller that keeps few of them, see
/// [`merge_requests::visit_readable_mr_comments`].
///
/// # Errors
///
/// As [`list_readable_comments`].
pub async fn visit_readable_comments(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    visit: impl FnMut(String, MrComment),
) -> Result<usize> {
    merge_requests::visit_readable_mr_comments(ctx.backend().as_ref(), &ctx.cipher, &target.uid, number, visit).await
}

/// `Err` if the repo is archived, `comment_id` doesn't exist or `actor` isn't
/// the comment's own author — same author-only bar as `domain::issue::edit_comment`, no
/// `Developer`+ override.
pub async fn edit_comment(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    comment_id: &str,
    actor: &User,
    body: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    require_unarchived(target, locale).await?;
    let backend = ctx.backend();
    let (comment, etag) =
        merge_requests::get_mr_comment(backend.as_ref(), &ctx.cipher, &target.uid, number, comment_id).await?;
    let Some(mut comment) = comment else {
        bail!("comment {comment_id} not found on MR !{number}");
    };
    if !comment.signature().is_of(&actor.account()) {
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
    actor: &User,
    is_moderator: bool,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    require_unarchived(target, locale).await?;
    let backend = ctx.backend();
    let (comment, _etag) =
        merge_requests::get_mr_comment(backend.as_ref(), &ctx.cipher, &target.uid, number, comment_id).await?;
    let Some(comment) = comment else {
        bail!("comment {comment_id} not found on MR !{number}");
    };
    if !is_moderator && !comment.signature().is_of(&actor.account()) {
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
            warn!(number = mr.number, error = %without_contents(&e), "couldn't read a merge request's source head for its event");
            None
        }
    }
}
