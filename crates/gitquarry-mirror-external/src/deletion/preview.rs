//! What a mirror's next run would delete, for the mirror tab (§7.5 of
//! `docs/external-mirror-concept.md`).

use super::pending::{PendingDeletion, PendingStatus, list_pending};
use super::plan::{DeletionCandidate, DeletionDecision, DeletionPlan, DeletionSide, ProtectedRefs, plan_deletions};
use crate::access::{self, RefDeletionMode};
use crate::releases::{self, ReleaseDeletionPreview};
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::storage::uid::Uid;
use gitquarry_wire::without_contents;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug)]
pub struct DeletionPreview {
    pub plan: DeletionPlan,
    /// The releases and assets the same run would delete after the refs.
    pub releases: ReleaseDeletionPreview,
    /// The queue as it stands, which the plan would reconcile on a real run.
    pub pending: Vec<PendingDeletion>,
    /// The next run is the first one that may delete, so it applies and
    /// queues none of [`Self::plan`]; the one after may
    /// (`ExternalMirror::deletions_ready`).
    pub first_run: bool,
    /// The repo is archived, so no run deletes anything until it is
    /// unarchived: the plan is empty and the remote wasn't asked.
    pub archived: bool,
}

/// One release, or one asset of it, that a run would delete.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseDeletion {
    /// The side it is deleted from.
    pub side: DeletionSide,
    pub tag: String,
    /// The asset's file name; `None` for the whole release.
    pub asset: Option<String>,
}

/// Plans `mirror_id`'s deletions against both sides as they are now and
/// returns the plan with the current queue. Writes nothing to the bucket or
/// to the local mirror on disk: the local side is read from the repo's
/// manifest, the remote side with one `ls-remote`, plus one release list when
/// the mirror syncs releases, under the same host allowlist the sync checks.
///
/// The answer can differ from what the next run does: either side may move
/// in between, which is why every deletion is applied with a lease.
///
/// # Errors
///
/// No such mirror; a host the instance doesn't allow; the remote can't be
/// listed, refs or releases (the error carries no credential); a bucket error.
pub async fn preview_deletions(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<DeletionPreview> {
    let backend = ctx.backend();
    let (mirror, _etag) = access::get_external_mirror(backend.as_ref(), &ctx.cipher, uid, mirror_id).await?;
    let Some(mut mirror) = mirror else {
        bail!("no such external mirror: {mirror_id}");
    };
    let (settings, _etag) = gitquarry_core::storage::settings::get_settings(backend.as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(&mirror.remote_url, &crate::validate::effective_allowed_hosts(&settings))?;

    let repo = ctx.remote_for_uid(uid);
    let (config, _etag) = repo.get_repo_config().await?;
    if config.archived {
        return Ok(DeletionPreview {
            plan: DeletionPlan {
                candidates: Vec::new(),
                decision: DeletionDecision::Nothing,
                excluded: BTreeMap::new(),
            },
            releases: ReleaseDeletionPreview::default(),
            pending: list_pending(ctx, uid, mirror_id).await?,
            first_run: false,
            archived: true,
        });
    }
    let (Manifest { refs, head }, _etag) = repo.get_manifest().await?;
    let remote_refs = crate::git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose())
        .await
        .map_err(|e| {
            anyhow::anyhow!(crate::git_remote::redact_secrets(
                &without_contents(&e),
                &[mirror.token.expose()]
            ))
        })?;

    let released_tags = super::apply::released_tags(&repo).await?;
    let local_refs: HashMap<String, String> = refs.into_iter().collect();
    let first_run = mirror.deletions != RefDeletionMode::Off && !mirror.deletions_ready;
    if !mirror.deletions_ready {
        // The next run forgets these instead of deleting them on the forge.
        mirror.last_synced.retain(|name, _| local_refs.contains_key(name));
    }
    let plan = plan_deletions(
        &mirror,
        &local_refs,
        &remote_refs,
        &ProtectedRefs::new(&config, head.as_deref(), &released_tags),
    );
    let pending = list_pending(ctx, uid, mirror_id).await?;
    let spent = match plan.decision {
        DeletionDecision::Apply => plan.candidates.len(),
        DeletionDecision::Queue => {
            let approved = |c: &&DeletionCandidate| {
                pending.iter().any(|e| {
                    e.status == PendingStatus::Approved
                        && e.ref_name == c.ref_name
                        && e.side == c.side
                        && e.expected_sha == c.expected_sha
                })
            };
            plan.candidates.iter().filter(approved).count()
        }
        DeletionDecision::Nothing | DeletionDecision::Blocked(_) => 0,
    };
    let resolved = ResolvedRepo {
        uid: uid.clone(),
        remote: repo,
    };
    let spent = u32::try_from(spent).unwrap_or(u32::MAX);
    let releases = releases::preview_deletions(ctx, &resolved, &mirror, spent, &pending).await?;
    Ok(DeletionPreview {
        plan,
        releases,
        pending,
        first_run,
        archived: false,
    })
}
