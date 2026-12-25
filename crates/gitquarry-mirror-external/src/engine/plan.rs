//! What each ref should do this run, decided by comparing both sides with the last sync.

use crate::access::{self, RefStatusReason};
use crate::git_remote::peels_to_commit;
use anyhow::{Result, bail};
use gitquarry_core::app::AppContext;
use std::path::Path;

/// What one ref should do this tick, decided by [`plan_ref_sync`] before any
/// git subprocess runs.
#[derive(Debug)]
pub(super) enum RefAction {
    /// Already matches `last_synced` (or both sides already agree and this
    /// is the very first tick that's noticed) — just (re)record it.
    Record(String),
    Push(String),
    Pull(String),
    /// A tag that moved here while the forge still holds `lease`, its
    /// `last_synced` sha: moved there too, with a lease on that sha.
    MoveRemote {
        lease: String,
        to: String,
    },
    /// A tag that moved on the forge while this repo still holds `lease`, its
    /// `last_synced` sha: moved here too, if the manifest still holds it.
    MoveLocal {
        lease: String,
        to: String,
    },
    /// Left as it is on both sides, with the reason when the bare status
    /// can't tell it apart from two branches that both moved.
    Diverged(Option<RefStatusReason>),
    /// The ref exists on exactly one side *and* this mirror has a
    /// `last_synced` sha for it, so it once existed on both: somebody
    /// deleted it. Never re-created from the surviving side — that would
    /// silently undo the deletion on the next tick, forever. Propagating it
    /// is `deletion::run_deletions`, which runs before the ref loop; what
    /// reaches this action is a deletion left alone this run.
    DeletedOneSide,
}

/// Which rules [`plan_ref_sync`] applies to a ref whose two sides differ.
#[derive(Debug, Clone, Copy)]
pub(super) enum RefClass {
    Branch,
    /// `may_move`: the mirror has `move_tags` on, the tag isn't protected
    /// and the trigger may change history. The direction is checked apart.
    Tag {
        may_move: bool,
    },
}

/// The three-way comparison itself: `local`/`remote` are this ref's current
/// sha on each side (`None` = ref doesn't exist there), `last_synced` the
/// last sha this mirror recorded for it. Async only because the one case
/// where both sides moved needs a real `gitquarry_core::git::is_ancestor`
/// call — every other branch is a pure lookup.
///
/// - Present on one side only, with a `last_synced` sha: it existed on
///   both once, so this is a deletion — [`RefAction::DeletedOneSide`],
///   never re-created from the surviving side.
/// - Local only, never synced: push (new local ref) if the direction allows it.
/// - Remote only, never synced: pull (new remote ref) if the direction allows it.
/// - Same sha: nothing to move, just make sure it's recorded.
/// - Different shas, a branch: fast-forward whichever side is behind, via
///   `is_ancestor` — regardless of which one moved since `last_synced`, so
///   a rewound side is never replayed onto the other. Neither is an
///   ancestor of the other → [`RefAction::Diverged`], never forced.
/// - Different shas, a tag: see [`plan_moved_tag`].
pub(super) async fn plan_ref_sync(
    bare_repo: &std::path::Path,
    local: Option<&str>,
    remote: Option<&str>,
    last_synced: Option<&str>,
    direction: access::SyncDirection,
    class: RefClass,
) -> Result<Option<RefAction>> {
    Ok(match (local, remote) {
        (Some(_), None) | (None, Some(_)) if last_synced.is_some() => Some(RefAction::DeletedOneSide),
        (Some(l), None) => direction.allows_push().then(|| RefAction::Push(l.to_string())),
        (None, Some(r)) => direction.allows_pull().then(|| RefAction::Pull(r.to_string())),
        (None, None) => None,
        (Some(l), Some(r)) if l == r => (last_synced != Some(l)).then(|| RefAction::Record(l.to_string())),
        (Some(l), Some(r)) => match class {
            RefClass::Tag { may_move } => {
                Some(plan_moved_tag(bare_repo, l, r, last_synced, direction, may_move).await?)
            }
            RefClass::Branch => fast_forward(bare_repo, l, r, direction).await?,
        },
    })
}

/// A tag at a different object on each side. Never ordered by ancestry: a tag
/// names one object, so any other object under it is a move, even the same
/// commit tagged again with a new tag object, which ancestry would take for a
/// fast-forward and either pull silently or, push-only, never sync at all.
///
/// - Either side on a tree or a blob: [`RefStatusReason::NotACommit`]. The
///   ids are all that can be compared, since `merge-base` refuses anything
///   but commits.
/// - Exactly one side moved, the other still at `last_synced`: the
///   stationary side is moved to match when `may_move` and the direction
///   writes that side, with `last_synced` as the lease.
/// - Anything else is [`RefStatusReason::TagMoved`]: a move that isn't
///   allowed, both sides moved, or no `last_synced` to tell which one did.
///   Settling those is #298's conflict levels, never this sweep.
async fn plan_moved_tag(
    bare_repo: &Path,
    local: &str,
    remote: &str,
    last_synced: Option<&str>,
    direction: access::SyncDirection,
    may_move: bool,
) -> Result<RefAction> {
    if !(peels_to_commit(bare_repo, local).await? && peels_to_commit(bare_repo, remote).await?) {
        return Ok(RefAction::Diverged(Some(RefStatusReason::NotACommit)));
    }
    Ok(match last_synced {
        Some(synced) if synced == remote && may_move && direction.allows_push() => RefAction::MoveRemote {
            lease: synced.to_string(),
            to: local.to_string(),
        },
        Some(synced) if synced == local && may_move && direction.allows_pull() => RefAction::MoveLocal {
            lease: synced.to_string(),
            to: remote.to_string(),
        },
        _ => RefAction::Diverged(Some(RefStatusReason::TagMoved)),
    })
}

/// Two different commits on the two sides of one ref: whichever is behind is
/// fast-forwarded, if the direction allows writing it.
///
/// Ancestry decides, never "which side moved since `last_synced`": a side
/// that moved backwards (a force-push on the external forge, a local history
/// rewrite) is *not* something to replay onto the other side just because
/// the other one sat still. Only a genuine fast-forward syncs; anything else
/// is a divergence.
async fn fast_forward(
    bare_repo: &Path,
    local: &str,
    remote: &str,
    direction: access::SyncDirection,
) -> Result<Option<RefAction>> {
    Ok(if gitquarry_core::git::is_ancestor(bare_repo, local, remote).await? {
        direction.allows_pull().then(|| RefAction::Pull(remote.to_string()))
    } else if gitquarry_core::git::is_ancestor(bare_repo, remote, local).await? {
        direction.allows_push().then(|| RefAction::Push(local.to_string()))
    } else {
        Some(RefAction::Diverged(None))
    })
}

/// Refuses `new_sha` for `ref_name` unless this repo's own push policy would
/// have let a push write it (see the gate's construction in
/// [`sync_mirror_once`](super::sync_mirror_once)). `gate` is `None` only for a mirror that can't pull.
pub(super) async fn check_inbound(
    gate: Option<&Result<gitquarry_core::mirror::policy::InboundGate, String>>,
    ctx: &AppContext,
    bare_repo: &Path,
    ref_name: &str,
    local_sha: Option<&str>,
    new_sha: &str,
) -> Result<()> {
    match gate {
        Some(Ok(gate)) => {
            if let Some(reason) = gate.check(ctx, bare_repo, ref_name, local_sha, new_sha).await? {
                bail!("refused by this repo's own policy: {reason}");
            }
            Ok(())
        }
        Some(Err(e)) => bail!("couldn't read this repo's own policy, refusing the pull: {e}"),
        // Unreachable: a mirror that can't pull never plans a write here.
        // Refusing rather than assuming keeps that an invariant instead of a
        // comment.
        None => bail!("a mirror that can't pull tried to"),
    }
}
