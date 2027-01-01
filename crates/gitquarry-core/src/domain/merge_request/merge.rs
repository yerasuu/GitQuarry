use super::diff::fetch_source_ref;
use super::rejection::{RejectionKind, reject, reject_naming};
use super::review::{CountedReviews, ReviewSummary, counted_reviews, list_reviews};
use super::{
    account_named, archived, branch_exists, event_head, not_found, refresh, require_unarchived, source_fork,
    tracker_push,
};
use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::git;
use crate::storage::Cas;
use crate::storage::entities::RepoConfig;
use crate::storage::merge_requests::{self, MergeRequestMeta, MergeStrategy, MrStatus};
use crate::storage::remote::{Manifest, Remote};
use anyhow::{Context, Result, bail};
use gitquarry_i18n::shared::merge_request as msg;
use gitquarry_wire::authorship::Whose;
use gitquarry_wire::time::{now_stamp, unix_secs};
use std::collections::BTreeSet;
use std::path::Path;
use tracing::warn;

/// `GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE` want `<unix-seconds> <tz-offset>`,
/// not the ISO 8601 shape [`now_stamp`] gives every other timestamp in this
/// module — always UTC here, there's no per-request timezone to thread in.
pub(crate) fn git_date_now() -> String {
    let secs = unix_secs();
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
                "Merge merge request !{} from {}\n\n{}",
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
            let mut message = format!("{} (!{})\n", mr.title, mr.number);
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
                            "can't rebase merge request !{}: commit {sha} isn't a single-parent commit (merge or root commit in the source branch)",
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
/// self-approval is already blocked elsewhere ([`super::add_review`]), so requiring
/// it would make such an MR permanently unmergeable. When that name is provably
/// another account's by now it isn't left out, as that one can approve.
/// `CODEOWNERS` is read from the *target* branch's tree at `target_sha` (the
/// state this MR would land against), same "target's rules apply" convention
/// GitHub's own feature uses; [`codeowners_rules`] says which files it refuses.
async fn required_reviewers(
    ctx: &AppContext,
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
        names.extend(codeowners.iter().cloned());
    }

    if names.contains(&mr.author) {
        let named = account_named(ctx, &mr.author).await?;
        if named.is_none_or(|user| mr.signature().whose(&user.account()) != Whose::Others) {
            names.remove(&mr.author);
            codeowners.remove(&mr.author);
        }
    }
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

/// Which of `required` still have to approve, by the reviews that count. The
/// approval of one in `replaced` isn't from the account it was asked of.
fn missing_required_reviewers(
    required: BTreeSet<String>,
    replaced: &BTreeSet<String>,
    reviews: &CountedReviews,
) -> MissingReviewers {
    let approved = |summary: &ReviewSummary, name: &String| summary.approved_by.binary_search(name).is_ok();
    let names: Vec<String> = required
        .into_iter()
        .filter(|name| replaced.contains(name) || !approved(&reviews.counted, name))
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
/// at `git_dir` (the target's, its lock held by the caller, shared or not),
/// which the caller opened after a [`refresh`].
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
    let repo_config = target.remote.get_repo_config_uncached().await?;
    if repo_config.archived {
        return Err(archived(locale));
    }
    let reviews = counted_reviews(
        ctx.latest_backend().as_ref(),
        &ctx.cipher,
        &target.uid,
        &repo_config.full_name,
        &reviews,
        Some(&head_sha),
    )
    .await?;
    if !reviews.counted.changes_requested_by.is_empty() {
        return Err(reject(
            RejectionKind::Blocked,
            msg::merge_request_changes_requested_pending(locale),
        ));
    }

    let replaced = crate::domain::repo::replaced_reviewers(ctx, &repo_config).await?;
    let RequiredReviewers {
        names: required,
        codeowners,
    } = required_reviewers(ctx, &repo_config, git_dir, &mr, &target_sha, &head_sha, locale).await?;
    let MissingReviewers {
        names: missing,
        mut approved_without_grant,
    } = missing_required_reviewers(required, &replaced, &reviews);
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
/// [`super::conflicts`] makes. Writes no bucket object, ref, key or merge request;
/// the probe only leaves git's own scratch objects in the mirror. For
/// [`MergeStrategy::Rebase`] the probe merges the whole branch at once, so
/// a replay that conflicts commit by commit can still pass it.
///
/// All that leaves nothing in the mirror but new objects, so its lock is only
/// held shared: a dry run doesn't wait for a clone, nor a clone for it.
pub async fn preview_merge(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    strategy: &MergeStrategy,
    locale: gitquarry_i18n::Locale,
) -> Result<MergePreview> {
    refresh(ctx, target, number).await?;
    let mirror = ctx.open_mirror_read(target).await?;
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
    let Landed {
        outcome,
        head_sha,
        own_branch,
    } = land(ctx, target, number, merged_by, strategy, locale).await?;
    let deleted = match (&outcome, own_branch) {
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
/// Unlike [`super::diff()`], this opens the target's mirror itself: called directly
/// from a `POST /_merges/merge` request, not nested inside a `handler_repo`
/// GET view that already holds it, so there's no reentrant-lock risk here.
///
/// `Err` if `number` doesn't exist, isn't `Open`, is still a draft, has a
/// reviewer's latest verdict that counts ([`counted_reviews`]) at
/// [`merge_requests::ReviewVerdict::ChangesRequested`], or the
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
    Ok(land(ctx, target, number, merged_by, strategy, locale).await?.outcome)
}

/// What came of a [`merge`], and of what.
struct Landed {
    outcome: MergeOutcome,
    /// The source's head that was merged or found in conflict.
    head_sha: String,
    /// The source branch, unless it is a fork's.
    own_branch: Option<String>,
}

/// [`merge`], along with what it merged.
async fn land(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    merged_by: &str,
    strategy: MergeStrategy,
    locale: gitquarry_i18n::Locale,
) -> Result<Landed> {
    let backend = ctx.backend();
    refresh(ctx, target, number).await?;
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
    let own_branch = (mr.source_repo == target.uid).then(|| mr.source_branch.clone());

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
            outcome @ MergeOutcome::Conflict(_) => {
                return Ok(Landed {
                    outcome,
                    head_sha,
                    own_branch,
                });
            }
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
    if closes_issues {
        tracker_push::merged(ctx, target, &mr, merged_by);
    }

    record_merged(ctx, target, (mr, mr_etag), &merge_sha, merged_by).await?;

    Ok(Landed {
        outcome: MergeOutcome::Merged(merge_sha),
        head_sha,
        own_branch,
    })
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
///
/// # Errors
///
/// The repo is archived, `number` doesn't exist, or the merge request can't be
/// read or changed meanwhile.
pub async fn mark_merged_externally(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    merge_commit_sha: &str,
    merged_by: Option<&str>,
) -> Result<()> {
    require_unarchived(target, gitquarry_i18n::Locale::DEFAULT).await?;
    let backend = ctx.backend();
    let (mr, etag) = merge_requests::get_merge_request(backend.as_ref(), &ctx.cipher, &target.uid, number).await?;
    let Some(mut mr) = mr else {
        bail!("no such merge request: !{number}");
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
        Cas::Conflict => bail!("concurrent edit while marking merge request !{number} merged externally"),
    }
}
