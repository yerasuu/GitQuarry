//! What a mirror's next run would delete, for the mirror tab (§7.5 of
//! `docs/external-mirror-concept.md`).

use super::pending::{PendingDeletion, list_pending};
use super::plan::{DeletionPlan, ProtectedRefs, plan_deletions};
use crate::access;
use anyhow::{Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::storage::uid::Uid;
use std::collections::HashMap;

#[derive(Debug)]
pub struct DeletionPreview {
    pub plan: DeletionPlan,
    /// The queue as it stands, which the plan would reconcile on a real run.
    pub pending: Vec<PendingDeletion>,
}

/// Plans `mirror_id`'s deletions against both sides as they are now and
/// returns the plan with the current queue. Writes nothing to the bucket or
/// to the local mirror on disk: the local side is read from the repo's
/// manifest, the remote side with one `ls-remote`, under the same host
/// allowlist the sync checks.
///
/// The answer can differ from what the next run does: either side may move
/// in between, which is why every deletion is applied with a lease.
///
/// # Errors
///
/// No such mirror; a host the instance doesn't allow; the remote can't be
/// listed (the error carries no credential); a bucket error.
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
    let (Manifest { refs, head }, _etag) = repo.get_manifest().await?;
    let remote_refs = crate::git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose())
        .await
        .map_err(|e| {
            anyhow::anyhow!(crate::git_remote::redact_secrets(
                &format!("{e:#}"),
                &[mirror.token.expose()]
            ))
        })?;

    let released_tags = super::apply::released_tags(&repo).await?;
    let local_refs: HashMap<String, String> = refs.into_iter().collect();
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
    Ok(DeletionPreview { plan, pending })
}
