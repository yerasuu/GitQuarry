//! Refs an earlier version pulled into the served mirror and never stored in
//! the bucket. Only that mirror, at the state it was left in, tells them from
//! refs deleted here, and the next write to the repo ends that. The writes that
//! go through the server keep them first
//! ([`AppContext::keep_unsaved_refs`]); these two cover the writes that don't:
//! an operator command, which works on the bucket alone, and those of other
//! instances.

use crate::instance_lock::InstanceLock;
use crate::mirror_sync::MirrorExternalHook;
use anyhow::{Context, Result};
use gitquarry_core::app::{AppContext, ResolvedRepo, default_mirrors_root};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_wire::without_contents;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::warn;

/// Keeps what the mirror this host serves of `resolved` has and the bucket
/// doesn't, for a command about to write to the repo. The mirrors directory is
/// the server's, unless that one gets it from a `--mirrors-dir` flag, which a
/// command can't know.
///
/// Nothing is done while a server uses the directory: that one kept them when
/// it started. A failure is only logged and the command goes on, as a push
/// does.
pub async fn keep_before_command(ctx: &mut AppContext, resolved: &ResolvedRepo) {
    if let Err(e) = keep_in_served(ctx, resolved).await {
        warn!(repo = %resolved.uid, error = %without_contents(&e), "couldn't look for refs pulled earlier and never stored");
    }
}

async fn keep_in_served(ctx: &mut AppContext, resolved: &ResolvedRepo) -> Result<()> {
    let served = served_mirrors(ctx).await?;
    if !is_repo(&served.join(resolved.uid.as_str())) {
        return Ok(());
    }
    let served = served
        .canonicalize()
        .with_context(|| format!("resolving {}", served.display()))?;
    let Some(_lock) = InstanceLock::try_mirrors(&served)? else {
        return Ok(());
    };
    let own_root = std::mem::replace(&mut ctx.mirrors_root, served);
    let own_hook = ctx.mirror_sync.replace(Arc::new(MirrorExternalHook::default()));
    ctx.keep_unsaved_refs(resolved).await;
    ctx.mirrors_root = own_root;
    ctx.mirror_sync = own_hook;
    Ok(())
}

/// Where a server of this bucket on this host keeps its mirrors.
async fn served_mirrors(ctx: &AppContext) -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("GITQUARRY_MIRRORS_DIR").filter(|dir| !dir.is_empty()) {
        return Ok(dir.into());
    }
    let (stored, _etag) = settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    Ok(stored
        .mirrors_dir
        .map_or_else(|| default_mirrors_root(&ctx.bucket), PathBuf::from))
}

fn is_repo(mirror: &Path) -> bool {
    mirror.join("HEAD").exists()
}

/// [`AppContext::keep_unsaved_refs`] for every repo with a mirror on disk, once,
/// when the server starts: afterwards a command or another instance may write to
/// any of them.
pub(crate) async fn keep_at_startup(ctx: Arc<AppContext>) {
    let mut entries = match tokio::fs::read_dir(&ctx.mirrors_root).await {
        Ok(entries) => entries,
        Err(e) => {
            warn!(error = %e, "couldn't list the mirrors to look for refs never stored");
            return;
        }
    };
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => return,
            Err(e) => {
                warn!(error = %e, "couldn't list every mirror to look for refs never stored");
                return;
            }
        };
        if ctx.shutdown.is_draining() {
            return;
        }
        // Peer mirrors sit deeper, under `_remote/`, and have nothing in this
        // bucket; a dot starts the name of a scratch directory.
        let Some(uid) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if uid.starts_with('.') || !is_repo(&entry.path()) {
            continue;
        }
        let uid = Uid::from(uid);
        let resolved = ResolvedRepo {
            remote: ctx.remote_for_uid(&uid),
            uid,
        };
        ctx.keep_unsaved_refs(&resolved).await;
    }
}
