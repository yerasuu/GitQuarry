//! What a run does about deleted refs: purges, and the first run that may delete.

use super::SyncTrigger;
use crate::access::{self};
use crate::ref_state::RefChanges;
use anyhow::Result;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::uncached::Uncached;
use gitquarry_wire::without_contents;
use tracing::warn;

/// Purges what `mirror` keeps for a while so that a user can bring it back,
/// once its time is over: records of deletions, whatever the mode is now, of
/// forced overwrites, and the release trash. Each is only logged if it fails.
///
/// The mirror is read again, past the cache: a retention turned off or extended
/// while the run was under way is obeyed, also when another process did it.
///
/// Never of a deleted repo, which keeps everything for its restore, or for the
/// purge that takes all of it at once. Never on a backup's replica, which
/// outlives what its source deletes, nor when its mark can't be read: the next
/// run can still purge.
pub(super) async fn purge_expired(ctx: &AppContext, resolved: &ResolvedRepo, mirror_id: &str) {
    match replica_mark::is_replica(ctx.backend().as_ref()).await {
        Ok(false) => {}
        Ok(true) => return,
        Err(e) => {
            warn!(repo = %resolved.uid, mirror = mirror_id, error = %without_contents(&e), "couldn't tell whether this is a replica, nothing expired is purged");
            return;
        }
    }
    match resolved.remote.get_repo_config_uncached().await {
        Ok(config) if config.deleted_at.is_none() => {}
        Ok(_deleted) => return,
        Err(e) => {
            warn!(repo = %resolved.uid, mirror = mirror_id, error = %without_contents(&e), "couldn't tell whether the repo is deleted, nothing expired is purged");
            return;
        }
    }
    let bucket = Uncached(ctx.backend());
    let mirror = match access::get_external_mirror(&bucket, &ctx.cipher, &resolved.uid, mirror_id).await {
        Ok((Some(mirror), _etag)) => mirror,
        // Deleting a mirror purges what it kept.
        Ok((None, _etag)) => return,
        Err(e) => {
            warn!(repo = %resolved.uid, mirror = mirror_id, error = %without_contents(&e), "couldn't read the mirror's retention, nothing expired is purged");
            return;
        }
    };
    if let Err(e) = crate::deletion::purge_expired_applied(ctx, &resolved.uid, &mirror).await {
        warn!(repo = %resolved.uid, mirror = mirror_id, error = %without_contents(&e), "couldn't purge expired deletion records");
    }
    if let Err(e) = crate::force::purge_expired(ctx, &resolved.uid, &mirror).await {
        warn!(repo = %resolved.uid, mirror = mirror_id, error = %without_contents(&e), "couldn't purge expired forced-overwrite records");
    }
    if let Err(e) = crate::deletion::purge_expired_releases(ctx, resolved, &mirror).await {
        warn!(repo = %resolved.uid, mirror = mirror_id, error = %without_contents(&e), "couldn't purge the expired release trash");
    }
}

/// Whether this run would delete if [`access::ExternalMirror::deletions_ready`]
/// didn't hold it back.
pub(super) fn is_first_deleting_run(mirror: &access::ExternalMirror, trigger: SyncTrigger) -> bool {
    trigger.may_change_history_or_delete()
        && mirror.deletions != access::RefDeletionMode::Off
        && !mirror.deletions_ready
}

/// Drops what `mirror` last synced of every ref this repo doesn't have, and
/// returns the mirror without it. Whether such a ref was deleted here or was
/// pulled and never stored can't be told apart any more, and only the first
/// may be deleted on the forge: a mirror that pulls brings them all back, and
/// one that only pushes leaves them there. Holding the deletions back for one
/// run without this would only have the next one make them.
///
/// Whatever the patterns: widening them later would bring the entry back.
///
/// A ref in `refused` is here although `local_refs`, read from the served
/// mirror, may lack it: its entry stays, or deleting it here later would have
/// the forge bring it back.
///
/// # Errors
///
/// The mirror's record can't be written.
pub(super) async fn forget_refs_missing_here(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    local_refs: &std::collections::HashMap<String, String>,
    refused: &[gitquarry_core::git::RefusedRef],
) -> Result<access::ExternalMirror> {
    let mut kept = mirror.clone();
    let mut changes = RefChanges::default();
    kept.last_synced.retain(|name, _| {
        let here = local_refs.contains_key(name) || refused.iter().any(|r| r.name == *name);
        if !here {
            changes.forget(name);
        }
        here
    });
    let forgotten = mirror.last_synced.len() - kept.last_synced.len();
    warn!(repo = %resolved.uid, mirror = %mirror.id, forgotten, "first sync that may delete: nothing is deleted, refs missing here are taken as never synced");
    // On its own and first: the refs' outcomes, written at the end, are at
    // most one change per ref and don't all touch what was last synced.
    changes.write(ctx, &resolved.uid, &mirror.id).await?;
    Ok(kept)
}

/// Ends the state [`is_first_deleting_run`] is about, after a run whose ref
/// sync got to the end. Logged, not returned: without it the next run holds
/// its deletions back too.
pub(super) async fn allow_deletions_from_now_on(
    ctx: &AppContext,
    uid: &Uid,
    mirror: &access::ExternalMirror,
    trigger: SyncTrigger,
) {
    if !is_first_deleting_run(mirror, trigger) {
        return;
    }
    let ready = access::update_mirror(
        ctx.backend().as_ref(),
        &ctx.cipher,
        uid,
        &mirror.id,
        "deletions_ready",
        |mirror| mirror.deletions_ready = true,
    )
    .await;
    if let Err(e) = ready {
        warn!(repo = %uid, mirror = %mirror.id, error = %without_contents(&e), "couldn't record the mirror's first deleting run");
    }
}
