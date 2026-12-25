//! `gitquarry repos reconcile-usage`: set each repo's `lfs_bytes` counter to
//! what its LFS objects hold. Uploads only ever add to the counter, so an
//! upload counted before it landed, or an object deleted out of band, leaves
//! drift that charges the owner's quota for bytes nobody stores. Release
//! assets have no counter to reconcile: the quota reads their sizes from the
//! release metadata and trash records each time it sums.

use anyhow::Result;
use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo_select::RepoRow;
use gitquarry_core::maintenance::lfs::lfs_stats;
use gitquarry_core::storage::settings::{get_repo_config, put_repo_config};
use gitquarry_core::storage::{self, Cas};
use gitquarry_wire::without_contents;

/// Attempts at one repo before a config that keeps changing is reported as a
/// conflict instead of waited on.
const MAX_ATTEMPTS: u32 = 5;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum State {
    /// The counter already matches.
    InSync,
    /// Dry-run only: `--apply` would write `actual`.
    Drifted,
    Corrected,
    /// A purge has claimed the repo; its config is not touched.
    Purging,
    /// The config changed on every attempt; nothing was written.
    Conflict,
    Failed(String),
}

pub(super) struct Entry {
    pub row: RepoRow,
    pub recorded: u64,
    pub actual: u64,
    pub state: State,
}

impl Entry {
    pub fn delta(&self) -> i64 {
        let delta = i128::from(self.actual) - i128::from(self.recorded);
        i64::try_from(delta).unwrap_or(if delta < 0 { i64::MIN } else { i64::MAX })
    }

    /// A repo whose counter could not be brought to the measured value.
    pub fn unresolved(&self) -> bool {
        matches!(self.state, State::Conflict | State::Failed(_))
    }
}

pub(super) async fn run(ctx: &AppContext, rows: Vec<RepoRow>, apply: bool, actor: &str) -> Vec<Entry> {
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let entry = match reconcile_one(ctx, &row, apply, actor).await {
            Ok((recorded, actual, state)) => Entry {
                row,
                recorded,
                actual,
                state,
            },
            Err(e) => Entry {
                recorded: row.lfs_bytes,
                actual: row.lfs_bytes,
                row,
                state: State::Failed(without_contents(&e)),
            },
        };
        entries.push(entry);
    }
    entries
}

/// Every attempt re-reads the config and re-measures, so the value written is
/// never older than the etag it is written at: an upload landing in between
/// changes the etag and the write conflicts instead of dropping its bytes.
async fn reconcile_one(ctx: &AppContext, row: &RepoRow, apply: bool, actor: &str) -> Result<(u64, u64, State)> {
    let backend = ctx.backend();
    let mut last = (row.lfs_bytes, row.lfs_bytes);
    for attempt in 1..=MAX_ATTEMPTS {
        let (mut config, etag) = get_repo_config(backend.as_ref(), row.uid.as_str(), &ctx.cipher).await?;
        if config.purge_started_at.is_some() {
            return Ok((config.lfs_bytes, config.lfs_bytes, State::Purging));
        }
        let actual = lfs_stats(backend.as_ref(), &row.uid).await?.bytes;
        let recorded = config.lfs_bytes;
        last = (recorded, actual);
        if recorded == actual {
            return Ok((recorded, actual, State::InSync));
        }
        if !apply {
            return Ok((recorded, actual, State::Drifted));
        }
        config.lfs_bytes = actual;
        match put_repo_config(
            backend.as_ref(),
            row.uid.as_str(),
            &config,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await?
        {
            Cas::Ok => {
                let detail = format!("uid={} lfs_bytes={recorded}->{actual}", row.uid);
                storage::audit::record(
                    backend.as_ref(),
                    &ctx.cipher,
                    actor,
                    "repo.reconcile_usage",
                    &row.full_name,
                    Some(detail),
                )
                .await;
                return Ok((recorded, actual, State::Corrected));
            }
            Cas::Conflict => storage::cas_retry_backoff(attempt).await,
        }
    }
    Ok((last.0, last.1, State::Conflict))
}
