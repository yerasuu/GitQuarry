//! The sync engine.

mod conflict_policy;
mod deleted_repo;
mod deletion_pending;
mod deletion_plan;
mod deletion_preview;
mod deletion_restore;
mod divergence;
mod engine;
mod engine_deletions;
mod engine_fetch;
mod engine_pull_batch;
mod engine_tags;
mod engine_tags_e2e;
mod force;
mod force_repack_race;
mod fork_isolation;
mod git_remote;
mod mr_sync;
mod object_format;

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_mirror_external::access::ExternalMirror;

async fn store(ctx: &AppContext, repo: &ResolvedRepo, mirror: &ExternalMirror) {
    gitquarry_test_support::store_mirror(ctx, &repo.uid, &mirror.id, mirror).await;
}

/// The mirror as stored, once its record points at the local repo `target`.
async fn point_at(ctx: &AppContext, repo: &ResolvedRepo, mirror_id: &str, target: &std::path::Path) -> ExternalMirror {
    let stored = gitquarry_mirror_external::domain::get(ctx, &repo.uid, mirror_id).await;
    let (mut mirror, _etag) = stored.unwrap().unwrap();
    mirror.remote_url = target.to_string_lossy().into_owned();
    store(ctx, repo, &mirror).await;
    mirror
}
