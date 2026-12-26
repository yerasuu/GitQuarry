//! Commits a sync once pulled into the served mirror and never stored
//! (`crate::unsaved`), kept before the mirror drops them: recorded as the
//! deletion here of the ref that named them, with their objects in the bucket.
//!
//! A record rather than a ref, because a ref of this repo would be pushed to
//! every forge that takes its refs, also where the forge removed the commits on
//! purpose. Nothing but a user restoring the record brings them back.

use super::pending::{self, PendingDeletion, PendingStatus};
use super::plan::{DeletionCandidate, DeletionClass, DeletionSide};
use crate::access::{self, ExternalMirror};
use anyhow::{Context, Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::Cas;
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;
use std::path::Path;
use tracing::{info, warn};

/// Keeps every `(ref, sha)` of `lost`, whose objects are in `bare_repo` and
/// maybe nowhere else, for the retention of `mirror`. One already kept, under
/// any mirror of the repo, isn't kept twice, however many runs find it.
///
/// One that can't be kept is logged and the others go on. The next run tries
/// again if the served mirror still has it by then.
///
/// The caller holds the repo's exclusive lock on `bare_repo`.
///
/// # Errors
///
/// The records there are can't be read.
pub(crate) async fn keep_unsaved(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    bare_repo: &Path,
    lost: &[(String, String)],
) -> Result<()> {
    if lost.is_empty() {
        return Ok(());
    }
    let (backend, uid) = (ctx.latest_backend(), &resolved.uid);
    let mut records = Vec::new();
    for owner in access::list_external_mirrors(backend.as_ref(), &ctx.cipher, uid).await? {
        let cutoff = pending::retention_cutoff(&owner);
        let applied = pending::list_named(backend.as_ref(), &ctx.cipher, uid, &owner.id)
            .await?
            .into_iter()
            .filter(|(_, r)| r.status == PendingStatus::Applied && !pending::expired(r, &cutoff))
            .map(|(name, record)| (owner.id.clone(), name, record));
        records.extend(applied);
    }
    for (ref_name, sha) in lost {
        let Some(class) = DeletionClass::of_ref(ref_name) else {
            continue;
        };
        let of_ref =
            |r: &PendingDeletion| r.side == DeletionSide::Local && r.ref_name == *ref_name && r.expected_sha == *sha;
        let mut found = records.iter().filter(|(_, _, r)| of_ref(r));
        if found.clone().any(|(_, _, r)| r.is_kept()) {
            continue;
        }
        let candidate = DeletionCandidate {
            ref_name: ref_name.clone(),
            side: DeletionSide::Local,
            expected_sha: sha.clone(),
            class,
        };
        let unfinished = found.next().map(|(owner, name, _)| (owner.as_str(), name.as_str()));
        match keep(ctx, resolved, mirror, bare_repo, &candidate, unfinished).await {
            Ok(()) => {
                info!(repo = %uid, mirror = %mirror.id, ref_name, sha, "kept commits pulled earlier and never stored");
            }
            Err(e) => {
                warn!(repo = %uid, mirror = %mirror.id, ref_name, sha, error = %without_contents(&e), "couldn't keep commits pulled earlier and never stored");
            }
        }
    }
    Ok(())
}

/// The record goes before the objects, for the reason `force::force_remote`
/// gives, and says that it is complete only after them. A run cut in between,
/// as the one before serving a clone is after a few seconds, leaves an
/// `unfinished` one, `(mirror, name)`, for the next run to complete.
async fn keep(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    bare_repo: &Path,
    candidate: &DeletionCandidate,
    unfinished: Option<(&str, &str)>,
) -> Result<()> {
    let (mirror_id, name) = match unfinished {
        Some((owner, name)) => (owner, name.to_string()),
        None => {
            let by = format!("mirror:{}", mirror.id);
            let name = pending::record_unsaved(ctx, &resolved.uid, &mirror.id, candidate, &by).await?;
            (mirror.id.as_str(), name)
        }
    };
    if let Err(e) = crate::force::keep_objects(ctx, resolved, bare_repo, &candidate.expected_sha).await {
        // No next run completes the record of a purged repo.
        if resolved.remote.discard_if_purged(&BTreeSet::new()).await? {
            pending::discard_applied(ctx, &resolved.uid, mirror_id, &name).await?;
        }
        return Err(e);
    }
    let backend = ctx.backend();
    let collection = pending::pending_collection(&resolved.uid, mirror_id);
    let (record, etag) = collection
        .get::<PendingDeletion>(backend.as_ref(), &ctx.cipher, &name)
        .await?;
    let mut record = record.context("its record is gone")?;
    record.decided_at = Some(pending::now());
    match collection
        .put(backend.as_ref(), &ctx.cipher, &name, &record, etag.as_deref())
        .await?
    {
        Cas::Ok => Ok(()),
        Cas::Conflict => bail!("its record changed meanwhile"),
    }
}
