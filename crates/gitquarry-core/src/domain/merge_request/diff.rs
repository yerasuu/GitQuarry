use super::source_fork;
use crate::app::{AppContext, ResolvedRepo};
use crate::git;
use crate::storage::merge_requests::MergeRequestMeta;
use crate::storage::remote::Manifest;
use anyhow::Result;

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
/// always taken after its parent's ([`super::create`] only accepts a fork of the
/// target), and a repo is never a fork of one of its own forks.
pub(super) async fn fetch_source_ref(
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

/// What [`compared`] found to compare.
pub enum Compared {
    /// Two commits: what the merge request changes is what changed from the
    /// tree of `base` to the tree of `head`.
    Commits { base: String, head: String },
    /// The source and target branches share no commit.
    Unrelated,
    /// The source branch, or the fork it was on, is gone and nothing was merged.
    Gone,
}

/// The two commits [`diff`] compares, for a caller that reads the trees
/// itself: the merge base and the source's head or, once merged, what landed.
/// Takes the target's open mirror for the reason [`diff`] gives, and leaves in
/// it the objects both commits need.
///
/// # Errors
///
/// Git or the bucket failed. Unlike in [`diff`], that is never told as a
/// source that is gone.
pub async fn compared(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
) -> Result<Compared> {
    let head = match super::source_head(ctx, target, mr).await? {
        Some(_) => match fetch_source_ref(ctx, target, git_dir, mr).await? {
            Some(head_ref) => git::browse::resolve_commit(git_dir, &head_ref).await?,
            None => None,
        },
        None => None,
    };
    let Some((base, head)) = diff_endpoints(git_dir, mr, head.as_deref()).await? else {
        return Ok(Compared::Gone);
    };
    Ok(match git::merge_base(git_dir, &base, &head).await? {
        Some(base) => Compared::Commits { base, head },
        None => Compared::Unrelated,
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

/// The commits a merge of an open merge request would join.
#[derive(PartialEq)]
struct Tips {
    target: String,
    source: String,
}

/// The [`Tips`] as the cache and the mirror have them, and whether the two
/// agree on the target's: a push through this server moves the mirror's at once
/// and the cached manifest's only when that expires. `None` when a branch or
/// the fork is gone.
async fn cached_tips(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
) -> Result<(Option<Tips>, bool)> {
    let Ok(Some(head_ref)) = fetch_source_ref(ctx, target, git_dir, mr).await else {
        return Ok((None, true));
    };
    let target_ref = format!("refs/heads/{}", mr.target_branch);
    let (manifest, _etag) = target.remote.get_manifest().await?;
    let mirrored = git::browse::resolve_commit(git_dir, &target_ref).await?;
    let stored = manifest.refs.get(&target_ref).cloned();
    let agree = mirrored == stored;
    let source = git::browse::resolve_commit(git_dir, &head_ref).await?;
    Ok((
        stored.zip(source).map(|(target, source)| Tips { target, source }),
        agree,
    ))
}

/// The [`Tips`] as the bucket has them now. The mirror at `git_dir` can lack
/// their objects, since nobody can sync it while its caller holds it open.
async fn stored_tips(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
) -> Result<Option<Tips>> {
    let branch = |manifest: &Manifest, name: &str| manifest.refs.get(&format!("refs/heads/{name}")).cloned();
    let (manifest, _etag) = target.remote.get_latest_manifest().await?;
    let source = if mr.source_repo == target.uid {
        branch(&manifest, &mr.source_branch)
    } else {
        let Some(fork) = source_fork(ctx, mr).await? else {
            return Ok(None);
        };
        fork.remote.get_latest_manifest().await?;
        // Synced to the manifest just read, unlike the target's mirror.
        fetch_source_ref(ctx, target, git_dir, mr).await?
    };
    Ok(branch(&manifest, &mr.target_branch)
        .zip(source)
        .map(|(target, source)| Tips { target, source }))
}

/// What the bucket says after a probe of the [`cached_tips`] gave bad news, or
/// when those are known to be outdated: a push that solved it, or caused it,
/// may not have reached this process's cache. Good news is taken from the
/// cache, or every page would read the bucket; a merge looks again anyway.
enum Recheck {
    /// The tips are the same, or can't be read.
    Stands,
    Gone,
    Moved(Tips),
}

async fn recheck(
    ctx: &AppContext,
    target: &ResolvedRepo,
    git_dir: &std::path::Path,
    mr: &MergeRequestMeta,
    cached: Option<&Tips>,
) -> Recheck {
    match stored_tips(ctx, target, git_dir, mr).await {
        Ok(None) => Recheck::Gone,
        Ok(Some(stored)) if Some(&stored) != cached => Recheck::Moved(stored),
        Ok(Some(_)) => Recheck::Stands,
        // Whatever kept the bucket from answering, a page still has the cached
        // answer to show, and a merge reports the failure itself.
        Err(_) => Recheck::Stands,
    }
}

/// The paths a merge of `tips` conflicts in; `None` when git can't tell.
async fn conflicting_paths(git_dir: &std::path::Path, tips: &Tips) -> Option<Vec<String>> {
    match git::merge_tree(git_dir, &tips.target, &tips.source, None).await {
        Ok(git::MergeTreeOutcome::Conflicted(paths)) => Some(paths),
        Ok(git::MergeTreeOutcome::Clean(_)) => Some(Vec::new()),
        // Not told apart, because this only decorates a page (see
        // [`conflicts`]); a merge attempt reports the real reason.
        Err(_) => None,
    }
}

/// Whether this MR would merge cleanly right now: `None` for a clean
/// merge, `Some(paths)` for the files that conflict. Dry-run only —
/// `git merge-tree` writes nothing beyond git's own scratch objects, so
/// unlike [`super::merge()`] this can be called on a plain page render.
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
    let (cached, agree) = cached_tips(ctx, target, git_dir, mr).await?;
    let paths = match &cached {
        Some(tips) => conflicting_paths(git_dir, tips).await.unwrap_or_default(),
        None => Vec::new(),
    };
    let paths = if agree && paths.is_empty() {
        paths
    } else {
        match recheck(ctx, target, git_dir, mr, cached.as_ref()).await {
            Recheck::Stands => paths,
            Recheck::Gone => Vec::new(),
            Recheck::Moved(tips) => conflicting_paths(git_dir, &tips).await.unwrap_or(paths),
        }
    };
    Ok(Some(paths).filter(|paths| !paths.is_empty()))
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
    let (cached, agree) = cached_tips(ctx, target, git_dir, mr).await?;
    let ahead = async |tips: &Tips| {
        git::is_ancestor(git_dir, &tips.target, &tips.source)
            .await
            .unwrap_or(false)
    };
    let can = match &cached {
        Some(tips) => ahead(tips).await,
        None => false,
    };
    if agree && (can || cached.is_none()) {
        return Ok(can);
    }
    Ok(match recheck(ctx, target, git_dir, mr, cached.as_ref()).await {
        Recheck::Stands => can,
        Recheck::Gone => false,
        Recheck::Moved(tips) => ahead(&tips).await,
    })
}
