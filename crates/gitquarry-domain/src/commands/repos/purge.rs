//! `gitquarry repos purge`: the irreversible half. Wiping is
//! [`repo::purge_over`]; this only decides which repos reach it, and only
//! soft-deleted ones can: the selector arrives with its deleted filter
//! forced, and each repo is wiped only if its config is still the one the
//! reviewed plan showed.

use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo;
use gitquarry_core::domain::repo_batch::MAX_BATCH_ITEMS;
use gitquarry_core::domain::repo_select::{RepoRow, Selector, select};
use gitquarry_core::storage::{self, Cas};
use gitquarry_wire::without_contents;
use sha2::{Digest, Sha256};
use std::fmt::Write;

/// Prefix of the digest input, so a purge digest can't be mistaken for the
/// digest of a batch action over the same repos.
const DIGEST_DOMAIN: &str = "gitquarry.repo-purge.v1";

/// What [`purge`] did to one repo.
#[derive(Debug)]
pub(super) enum PurgeOutcome {
    Purged,
    /// The config changed after the plan read it (restored, deleted again,
    /// any write); nothing of this repo was deleted.
    Conflict,
    Failed(String),
}

#[derive(Debug)]
pub(super) struct PurgeResult {
    pub row: RepoRow,
    pub outcome: PurgeOutcome,
}

/// Whether [`candidates`] keeps repos still inside their grace window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Grace {
    /// Only repos whose `repo::DELETE_GRACE_SECS` has run out: the ones the
    /// deleted-repo sweep would wipe anyway, sooner.
    Respect,
    /// Every soft-deleted repo, throwing away the recovery window of those
    /// deleted recently, as the web UI's force purge does for one repo.
    Ignore,
}

/// Soft-deleted repos only: `selector` must carry the forced filter.
///
/// # Errors
///
/// Reading the selection failed, or it holds more than
/// [`MAX_BATCH_ITEMS`] repos: refused rather than truncated, as a batch
/// plan is.
pub(super) async fn candidates(ctx: &AppContext, selector: &Selector, grace: Grace) -> Result<Vec<RepoRow>> {
    if selector.deleted != Some(true) {
        bail!("purge selector must be limited to soft-deleted repos");
    }
    let rows: Vec<RepoRow> = select(ctx, selector)
        .await?
        .into_iter()
        .filter(|row| grace == Grace::Ignore || row.deleted_at.is_some_and(|at| repo::grace_seconds_remaining(at) == 0))
        .collect();
    if rows.len() > MAX_BATCH_ITEMS {
        bail!(
            "{} repos selected for purge, more than {MAX_BATCH_ITEMS} at once; narrow the selector",
            rows.len()
        );
    }
    Ok(rows)
}

/// Covers the bucket name too, so a digest reviewed against one bucket can't
/// confirm a purge of another whose repos happen to carry the same uids and
/// etags (a replica, or a bucket restored from a backup).
pub(super) fn digest(bucket: &str, rows: &[RepoRow]) -> String {
    let mut hasher = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    field(DIGEST_DOMAIN.as_bytes());
    field(bucket.as_bytes());
    field(&(rows.len() as u64).to_le_bytes());
    for row in rows {
        field(row.uid.as_str().as_bytes());
        field(row.config_etag.as_bytes());
    }
    hasher.finalize().iter().fold(String::with_capacity(64), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// Wipes each repo, one at a time, continuing past a failure, each only at
/// the etag the reviewed plan read it at (`repo::purge_over`): a repo that
/// changed since is left alone as a conflict, whatever it changed to.
///
/// Every attempt is audited before anything is deleted and again with its
/// outcome, both naming the plan digest: a wipe that fails half-way, or a
/// process killed during one, still leaves a record that it began.
pub(super) async fn purge(ctx: &AppContext, rows: Vec<RepoRow>, digest: &str, actor: &str) -> Vec<PurgeResult> {
    let mut results = Vec::with_capacity(rows.len());
    for row in rows {
        let resolved = ResolvedRepo {
            remote: ctx.remote_for_uid(&row.uid),
            uid: row.uid.clone(),
        };
        let plan = format!("uid={} plan={digest}", row.uid);
        audit(ctx, actor, "repo.purge.start", &row.full_name, plan.clone()).await;
        let outcome = match repo::purge_over(ctx, &resolved, &row.full_name, &row.config_etag).await {
            Ok(Cas::Ok) => PurgeOutcome::Purged,
            Ok(Cas::Conflict) => PurgeOutcome::Conflict,
            Err(e) => PurgeOutcome::Failed(without_contents(&e)),
        };
        let (action, detail) = match &outcome {
            PurgeOutcome::Purged => ("repo.purge", plan),
            PurgeOutcome::Conflict => ("repo.purge.conflict", plan),
            PurgeOutcome::Failed(e) => ("repo.purge.failed", format!("{plan} error={e}")),
        };
        audit(ctx, actor, action, &row.full_name, detail).await;
        results.push(PurgeResult { row, outcome });
    }
    results
}

async fn audit(ctx: &AppContext, actor: &str, action: &str, target: &str, detail: String) {
    storage::audit::record(ctx.backend().as_ref(), &ctx.cipher, actor, action, target, Some(detail)).await;
}
