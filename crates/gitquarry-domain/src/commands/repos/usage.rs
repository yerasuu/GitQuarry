//! `gitquarry repos list --usage`: how much each owner holds against their
//! quota, and the largest repos of the selection. Read-only.

use anyhow::Result;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access::quota_limit;
use gitquarry_core::domain::repo_select::RepoRow;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::settings::sum_owner_repo_bytes;
use std::collections::BTreeMap;

pub(super) struct OwnerUsage {
    pub owner: Option<OwnerRef>,
    /// Repos of this owner inside the selection.
    pub repos: usize,
    /// Pack plus LFS bytes of those repos.
    pub selected_bytes: u64,
    /// What the quota gate counts for the whole owner (selection ignored,
    /// release assets included, live and trashed); `None` for repos with no
    /// owner, which no quota covers.
    pub used: Option<u64>,
    pub limit: Option<u64>,
}

pub(super) struct Usage {
    pub owners: Vec<OwnerUsage>,
    pub top: Vec<RepoRow>,
}

/// Owner totals use the quota gate's own sum and limit
/// (`sum_owner_repo_bytes`, `quota_limit`), so a report never disagrees with
/// the push that gets refused.
pub(super) async fn report(ctx: &AppContext, rows: &[RepoRow], top: usize) -> Result<Usage> {
    let mut by_owner: BTreeMap<Option<String>, (Option<OwnerRef>, usize, u64)> = BTreeMap::new();
    for row in rows {
        let key = row.owner.as_ref().map(|o| format!("{o:?}"));
        let entry = by_owner.entry(key).or_insert_with(|| (row.owner.clone(), 0, 0));
        entry.1 += 1;
        entry.2 = entry.2.saturating_add(row.total_bytes());
    }
    let backend = ctx.backend();
    let mut owners = Vec::with_capacity(by_owner.len());
    for (owner, repos, selected_bytes) in by_owner.into_values() {
        let (used, limit) = match &owner {
            Some(o) => (
                Some(sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, o).await?),
                quota_limit(backend.as_ref(), &ctx.cipher, o).await?,
            ),
            None => (None, None),
        };
        owners.push(OwnerUsage {
            owner,
            repos,
            selected_bytes,
            used,
            limit,
        });
    }
    owners.sort_by_key(|o| std::cmp::Reverse(o.selected_bytes));

    let mut top_rows = rows.to_vec();
    top_rows.sort_by(|a, b| b.total_bytes().cmp(&a.total_bytes()).then_with(|| a.uid.cmp(&b.uid)));
    top_rows.truncate(top);
    Ok(Usage { owners, top: top_rows })
}
