//! Automatic resolution of a diverged ref by the mirror's conflict level
//! (`access::OnDiverge`, #298, `docs/external-mirror-concept.md` §6.2).
//!
//! The sync's ref loop decides, while it holds the repo's lock and has both
//! sides' objects, which diverged refs a level settles and which side wins
//! ([`winner`]); once the loop is done and the lock released, [`resolve`]
//! applies each through `force::apply_policy`, the path a user's forced sync
//! takes, so every automatic overwrite has the same lease, record, restore
//! and audit as a manual one. Only branches and tags: releases are settled
//! by `releases::resolve`, and assets don't sync yet.
//!
//! In an archived repo no level resolves anything. What a level never touches,
//! whatever it says: a protected branch or tag and the branch `HEAD` points at (left `Diverged` with
//! [`RefStatusReason::Protected`]), a tag on a tree or a blob, a tag that
//! moved on one side only (that is `move_tags`'s), and a divergence a user
//! already undid by restoring the overwritten sha (see [`resolve`]).

use crate::access::{ExternalMirror, OnDiverge, RefStatusReason};
use crate::divergence::{DiffLimits, DivergenceRefused, MirrorRefName, Pins};
use crate::force::{self, ForceDirection, ForceRefused, ForceRequest, ForcedStatus};
use anyhow::Result;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::settings::get_repo_config;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::uncached::Uncached;
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};

/// How far ahead of this server's clock a date [`OnDiverge::NewestWins`]
/// compares may be and still count. Commit and tag dates are whatever the
/// author's clock said, so without a bound an author who dates a commit next
/// year wins every conflict until then; a few minutes cover clocks that are
/// merely out of step.
pub const MAX_FUTURE_SKEW: Duration = Duration::from_secs(10 * 60);

/// A diverged ref a level settles once the ref loop is done.
#[derive(Debug)]
pub(crate) struct Candidate {
    pub ref_name: String,
    pub local: String,
    pub remote: String,
    pub direction: ForceDirection,
    pub level: OnDiverge,
    /// What the ref is left with when it isn't resolved after all.
    pub reason: Option<RefStatusReason>,
}

/// What became of one [`Candidate`].
#[derive(Debug)]
pub(crate) enum Settled {
    /// Overwritten, recorded, and remembered as synced at the winner's sha.
    Resolved,
    /// Left diverged with this reason, nothing written.
    Left(Option<RefStatusReason>),
    /// Left diverged because `force::MAX_FORCES_PER_WINDOW` was reached.
    Capped(Option<RefStatusReason>),
    /// The force failed; already without the mirror's token.
    Failed(String),
}

/// The level that applies to `ref_name`: the `tags` class under
/// `refs/tags/`, `branches` for everything else the sync handles.
pub(crate) fn level_for(mirror: &ExternalMirror, ref_name: &str) -> OnDiverge {
    match ref_name.starts_with("refs/tags/") {
        true => mirror.on_diverge.tags,
        false => mirror.on_diverge.branches,
    }
}

/// The [`Candidate`] a ref the ref loop found diverged is, or `None` when its
/// level leaves it as it is: `Manual`; a tag on a tree or a blob, or one
/// whose `last_synced` sha one side still holds (a move only `move_tags`
/// follows); a direction that can't write the side that loses; or
/// [`OnDiverge::NewestWins`] without a later date it trusts ([`winner`]).
/// `reason` is the one the planner gave the ref.
pub(crate) async fn candidate(
    uid: &Uid,
    bare_repo: &Path,
    mirror: &ExternalMirror,
    ref_name: &str,
    (local, remote): (&str, &str),
    last_synced: Option<&str>,
    reason: Option<RefStatusReason>,
) -> Option<Candidate> {
    let level = level_for(mirror, ref_name);
    if level == OnDiverge::Manual {
        return None;
    }
    let both_moved = match ref_name.starts_with("refs/tags/") {
        true => reason == Some(RefStatusReason::TagMoved) && last_synced.is_none_or(|s| s != local && s != remote),
        false => reason.is_none(),
    };
    if !both_moved {
        return None;
    }
    let direction = match winner(bare_repo, level, local, remote).await {
        Ok(direction) => direction?,
        Err(e) => {
            warn!(repo = %uid, mirror = %mirror.id, ref_name, error = %without_contents(&e), "couldn't compare the two sides of a diverged ref, leaving it");
            return None;
        }
    };
    let writable = match direction {
        ForceDirection::LocalWins => mirror.direction.allows_push(),
        ForceDirection::RemoteWins => mirror.direction.allows_pull(),
    };
    writable.then(|| Candidate {
        ref_name: ref_name.to_string(),
        local: local.to_string(),
        remote: remote.to_string(),
        direction,
        level,
        reason,
    })
}

/// Which side `level` makes win between `local` and `remote`, both of whose
/// objects are in `bare_repo`; `None` leaves the ref diverged.
///
/// [`OnDiverge::NewestWins`] compares the committer date of a commit and
/// the tagger date of an annotated tag (the outermost one, for a tag of a
/// tag), to the second. Equal dates, a missing one (a tag object without a
/// tagger line, which old git wrote), or one more than [`MAX_FUTURE_SKEW`]
/// ahead of now decide nothing.
///
/// # Errors
///
/// A git failure reading either object.
pub(crate) async fn winner(
    bare_repo: &Path,
    level: OnDiverge,
    local: &str,
    remote: &str,
) -> Result<Option<ForceDirection>> {
    Ok(match level {
        OnDiverge::Manual => None,
        OnDiverge::LocalWins => Some(ForceDirection::LocalWins),
        OnDiverge::RemoteWins => Some(ForceDirection::RemoteWins),
        OnDiverge::NewestWins => {
            let latest = unix_secs().saturating_add(MAX_FUTURE_SKEW.as_secs());
            let trusted = |date: Option<i64>| date.filter(|d| *d > 0 && u64::try_from(*d).is_ok_and(|d| d <= latest));
            let local_date = trusted(crate::git_remote::object_date(bare_repo, local).await?);
            let remote_date = trusted(crate::git_remote::object_date(bare_repo, remote).await?);
            match (local_date, remote_date) {
                (Some(l), Some(r)) if l > r => Some(ForceDirection::LocalWins),
                (Some(l), Some(r)) if r > l => Some(ForceDirection::RemoteWins),
                _ => None,
            }
        }
    })
}

/// Applies each candidate in order, as `mirror:<id>`, through
/// `force::apply_policy`, and says what became of it.
///
/// Read once, before any force: the repo's protected refs and `HEAD`, which
/// leave a candidate [`Settled::Left`] with [`RefStatusReason::Protected`],
/// and the mirror's forced-overwrite records. A candidate whose two shas are
/// exactly those of a record a user restored (the loser back at the
/// overwritten sha, the winner still at the written one) is left alone:
/// redoing it would undo the restore on every run. All of it is read past the
/// cache, which can still answer from before a restore or a protection that
/// another process made. A failure to read any of it resolves nothing.
///
/// Once the force cap is reached every remaining candidate is
/// [`Settled::Capped`]. A side that moved since the loop read it is left for
/// the next run, which sees it afresh.
///
/// The caller holds the repo's sweep lock and not the repo's own lock.
pub(crate) async fn resolve(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    candidates: Vec<Candidate>,
) -> Vec<(Candidate, Settled)> {
    let mut settled = Vec::with_capacity(candidates.len());
    if candidates.is_empty() {
        return settled;
    }
    let guards = match Guards::load(ctx, resolved, mirror).await {
        Ok(guards) => guards,
        Err(e) => {
            let error = crate::git_remote::redact_secrets(&without_contents(&e), &[mirror.token.expose()]);
            warn!(repo = %resolved.uid, mirror = %mirror.id, %error, "couldn't read what guards automatic conflict resolution, resolving nothing");
            for candidate in candidates {
                let reason = candidate.reason;
                settled.push((candidate, Settled::Left(reason)));
            }
            return settled;
        }
    };
    let mut capped = false;
    for candidate in candidates {
        let outcome = if guards.protects(&candidate.ref_name) {
            Settled::Left(Some(RefStatusReason::Protected))
        } else if guards.restored_by_user(&candidate) {
            Settled::Left(candidate.reason)
        } else if capped {
            Settled::Capped(candidate.reason)
        } else {
            match apply(ctx, resolved, mirror, &candidate).await {
                Ok(()) => Settled::Resolved,
                Err(e) => match (e.downcast_ref::<ForceRefused>(), e.downcast_ref::<DivergenceRefused>()) {
                    (Some(ForceRefused::Capped { .. }), _) => {
                        capped = true;
                        Settled::Capped(candidate.reason)
                    }
                    (Some(ForceRefused::Protected | ForceRefused::HeadNeedsConfirmation), _) => {
                        Settled::Left(Some(RefStatusReason::Protected))
                    }
                    (
                        Some(
                            ForceRefused::NotDiverged
                            | ForceRefused::Archived
                            | ForceRefused::Deleted
                            | ForceRefused::MirrorChanged,
                        ),
                        _,
                    )
                    | (_, Some(DivergenceRefused::Moved(_))) => Settled::Left(candidate.reason),
                    _ => Settled::Failed(crate::git_remote::redact_secrets(
                        &without_contents(&e),
                        &[mirror.token.expose()],
                    )),
                },
            }
        };
        settled.push((candidate, outcome));
    }
    settled
}

async fn apply(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    candidate: &Candidate,
) -> Result<()> {
    let ref_name: MirrorRefName = candidate.ref_name.parse()?;
    let pins = Pins {
        local: &candidate.local,
        remote: &candidate.remote,
    };
    let request = ForceRequest {
        ref_name: &ref_name,
        direction: candidate.direction,
        pins: Some(pins),
        limits: DiffLimits::default(),
    };
    force::apply_policy(ctx, resolved, mirror, &request, pins, candidate.level).await?;
    info!(repo = %resolved.uid, mirror = %mirror.id, ref_name = %candidate.ref_name, level = candidate.level.as_str(), direction = candidate.direction.as_str(), "resolved a diverged mirror ref by its conflict level");
    Ok(())
}

/// What [`resolve`] reads once per run to know what it must never redo or
/// touch.
struct Guards {
    protected_branches: BTreeSet<String>,
    protected_tags: BTreeSet<String>,
    head: Option<String>,
    restored: Vec<force::ForcedOverwrite>,
}

impl Guards {
    async fn load(ctx: &AppContext, resolved: &ResolvedRepo, mirror: &ExternalMirror) -> Result<Guards> {
        let bucket = Uncached(ctx.backend());
        let (config, _etag) = get_repo_config(&bucket, resolved.uid.as_str(), &ctx.cipher).await?;
        let manifest = resolved.remote.get_manifest_uncached().await?;
        let restored = force::list_named(&bucket, &ctx.cipher, &resolved.uid, &mirror.id)
            .await?
            .into_iter()
            .map(|(_name, record)| record)
            .filter(|r| r.status == ForcedStatus::Restored)
            .collect();
        Ok(Guards {
            protected_branches: config.protected_branches,
            protected_tags: config.protected_tags,
            head: manifest.head,
            restored,
        })
    }

    fn protects(&self, ref_name: &str) -> bool {
        if self.head.as_deref() == Some(ref_name) {
            return true;
        }
        match (
            ref_name.strip_prefix("refs/heads/"),
            ref_name.strip_prefix("refs/tags/"),
        ) {
            (Some(branch), _) => self.protected_branches.contains(branch),
            (_, Some(tag)) => self.protected_tags.contains(tag),
            (None, None) => true,
        }
    }

    fn restored_by_user(&self, candidate: &Candidate) -> bool {
        let (loser, winner) = match candidate.direction {
            ForceDirection::LocalWins => (&candidate.remote, &candidate.local),
            ForceDirection::RemoteWins => (&candidate.local, &candidate.remote),
        };
        self.restored.iter().any(|r| {
            r.ref_name == candidate.ref_name
                && r.side == candidate.direction.overwritten()
                && &r.overwritten_sha == loser
                && &r.written_sha == winner
        })
    }
}
