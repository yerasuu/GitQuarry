//! Names a repo no longer goes by and still holds, because the move away from
//! them couldn't release them. The server refuses such a name, but it stays
//! taken and nothing else tells an operator about it.

use anyhow::Result;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::migrations;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::settings::{self, FormerRepoName};
use tracing::warn;

/// Reports every such name and how many there are. Needs the bucket's key only
/// if some name is claimed at all.
pub(super) async fn report(backend: &dyn Backend, bucket: &BucketConfig) -> Result<usize> {
    let claimed = settings::claimed_repo_names(backend).await?;
    if claimed.is_empty() {
        return Ok(0);
    }
    let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
    migrations::ensure_readable(backend, &cipher).await?;
    let mut former = Vec::new();
    for name in claimed {
        former.extend(settings::former_repo_name(backend, &cipher, name).await?);
    }
    if !former.is_empty() {
        warn!(
            "former names a move didn't release (they open nothing; to free one, move the repo back to it and away again):"
        );
    }
    for FormerRepoName { former, uid, now } in &former {
        warn!("  - {former}: repo {uid}, now {now}");
    }
    Ok(former.len())
}
