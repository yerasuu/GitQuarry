//! `gitquarry repos purge`: the irreversible half. Wiping is
//! [`repo::purge`] unchanged; this only decides which repos reach it, and
//! only soft-deleted ones can: the selector arrives with its deleted filter
//! forced and each repo is read again right before its wipe.

use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo;
use gitquarry_core::domain::repo_select::{RepoRow, Selector, select};
use gitquarry_core::storage;
use sha2::{Digest, Sha256};
use std::fmt::Write;

/// Prefix of the digest input, so a purge digest can't be mistaken for the
/// digest of a batch action over the same repos.
const DIGEST_DOMAIN: &str = "gitquarry.repo-purge.v1";

/// What [`purge`] did to one repo.
#[derive(Debug)]
pub(super) struct PurgeResult {
    pub row: RepoRow,
    pub error: Option<String>,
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

/// Wipes each repo, one at a time, continuing past a failure. `repo::purge`
/// refuses a repo whose config no longer says deleted, which covers one
/// restored between the digest check and its turn.
pub(super) async fn purge(ctx: &AppContext, rows: Vec<RepoRow>, actor: &str) -> Vec<PurgeResult> {
    let mut results = Vec::with_capacity(rows.len());
    for row in rows {
        let resolved = ResolvedRepo {
            remote: ctx.remote_for_uid(&row.uid),
            uid: row.uid.clone(),
        };
        let error = match repo::purge(ctx, &resolved, &row.full_name).await {
            Ok(()) => {
                storage::audit::record(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    actor,
                    "repo.purge",
                    &row.full_name,
                    None,
                )
                .await;
                None
            }
            Err(e) => Some(format!("{e:#}")),
        };
        results.push(PurgeResult { row, error });
    }
    results
}
