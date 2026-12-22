//! `gitquarry repos purge`: the irreversible half. Wiping is
//! [`repo::purge_over`]; this only decides which repos reach it, and only
//! soft-deleted ones can: the selector arrives with its deleted filter
//! forced, and each repo is wiped only if its config is still the one the
//! reviewed plan showed.

use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo;
use gitquarry_core::domain::repo_select::{RepoRow, Selector, select};
use gitquarry_core::storage::{self, Cas};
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

/// Soft-deleted repos only: `selector` must carry the forced filter.
pub(super) async fn candidates(ctx: &AppContext, selector: &Selector) -> Result<Vec<RepoRow>> {
    if selector.deleted != Some(true) {
        bail!("purge selector must be limited to soft-deleted repos");
    }
    select(ctx, selector).await
}

pub(super) fn digest(rows: &[RepoRow]) -> String {
    let mut hasher = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    field(DIGEST_DOMAIN.as_bytes());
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
            Err(e) => PurgeOutcome::Failed(format!("{e:#}")),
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
