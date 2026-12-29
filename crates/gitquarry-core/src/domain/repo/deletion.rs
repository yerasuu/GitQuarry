//! Soft delete, restore within the grace window, and purge.

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::storage::entities::RepoConfig;
use crate::storage::{self, Cas};
use anyhow::{Context, Result, bail};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;

/// How long a soft-deleted repo (`RepoConfig::deleted_at` set) survives
/// before `mirror::deleted_repo_sweep` calls [`purge`] on it. Fixed rather
/// than configurable — same "not worth a knob" call as the KDF params in
/// `gitquarry.toml`'s encryption section.
pub const DELETE_GRACE_SECS: u64 = 30 * 24 * 60 * 60;

/// Seconds left in the grace window for a repo whose `deleted_at` is
/// `deleted_at` — `0` once expired (the sweep hasn't necessarily run yet,
/// but nothing should present this as "still recoverable").
pub fn grace_seconds_remaining(deleted_at: u64) -> u64 {
    DELETE_GRACE_SECS.saturating_sub(unix_secs().saturating_sub(deleted_at))
}

/// Soft-delete: stamps `deleted_at` and hides the repo from
/// `.conf/index/repo-visible` and `.conf/index/repo-deleted` gains an entry
/// (so `mirror::deleted_repo_sweep` can find it without scanning every repo
/// in the bucket). Everything else — name claim, owner index, permission
/// grants, the git data itself — stays untouched, so [`restore`] is a plain
/// undo and git ssh/http (which both reject any repo with `deleted_at` set,
/// see `git::ssh`/`git::http`) has nothing left to re-derive. The actual
/// irreversible wipe is [`purge`], run only after `DELETE_GRACE_SECS` has
/// elapsed.
pub async fn delete(ctx: &AppContext, resolved: &ResolvedRepo, _full_name: &str) -> Result<()> {
    retry_deleted_at(ctx, resolved, Deletion::Delete).await
}

/// Undoes [`delete`] within the grace window: clears `deleted_at`, drops
/// the repo from `.conf/index/repo-deleted`, and restores
/// `.conf/index/repo-visible` to whatever `visibility` already says (same
/// rule [`create`](super::create())/[`fork`](super::fork) use, not unconditionally visible again).
pub async fn restore(ctx: &AppContext, resolved: &ResolvedRepo) -> Result<()> {
    retry_deleted_at(ctx, resolved, Deletion::Restore).await
}

/// [`delete`] over a config the caller already read at `etag`: a write
/// since that read CAS-fails and leaves every index untouched.
///
/// # Errors
///
/// The repo is already deleted, or the write itself failed.
pub async fn delete_over(ctx: &AppContext, resolved: &ResolvedRepo, current: RepoConfig, etag: &str) -> Result<Cas> {
    set_deleted_at_over(ctx, resolved, current, Some(etag), Deletion::Delete).await
}

/// [`restore`] over a config the caller already read at `etag`, with the
/// same CAS contract as [`delete_over`].
///
/// # Errors
///
/// The repo isn't deleted, or the write itself failed.
pub async fn restore_over(ctx: &AppContext, resolved: &ResolvedRepo, current: RepoConfig, etag: &str) -> Result<Cas> {
    set_deleted_at_over(ctx, resolved, current, Some(etag), Deletion::Restore).await
}

#[derive(Clone, Copy)]
enum Deletion {
    Delete,
    Restore,
}

/// Flips `deleted_at` with a fresh read per attempt. `Err` if the repo is
/// already in the requested state or every attempt lost its CAS race.
async fn retry_deleted_at(ctx: &AppContext, resolved: &ResolvedRepo, deletion: Deletion) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        // A `Conflict` drops the cached copy, so this re-read sees the
        // writer that beat us rather than the same stale etag again.
        let (current, etag) = resolved.remote.get_repo_config().await?;
        match set_deleted_at_over(ctx, resolved, current, etag.as_deref(), deletion).await? {
            Cas::Ok => return Ok(()),
            Cas::Conflict => storage::cas_retry_backoff(attempt).await,
        }
    }
    bail!("repo config kept changing concurrently; deletion state left unchanged")
}

/// The indexes move only after the config write landed, since an index
/// updated for a write that never happened leaves the repo hidden but not
/// deleted (or out of the sweep's index while `deleted_at` stays set). The
/// exception is the sweep's entry of a repo being deleted: without it nothing
/// purges the repo, and the sweep drops one that turns out to be of a live
/// repo. It is written again afterwards in case the sweep did so in between.
async fn set_deleted_at_over(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current: RepoConfig,
    etag: Option<&str>,
    deletion: Deletion,
) -> Result<Cas> {
    match (deletion, current.deleted_at.is_some()) {
        (Deletion::Delete, true) => bail!("repo already deleted"),
        (Deletion::Restore, false) => bail!("repo isn't deleted"),
        (Deletion::Restore, true) if current.purge_started_at.is_some() => {
            bail!("repo is being purged and can't be restored; run the purge again to finish it")
        }
        _ => {}
    }
    let config = RepoConfig {
        deleted_at: matches!(deletion, Deletion::Delete).then(unix_secs),
        ..current
    };
    let backend = ctx.backend();
    if matches!(deletion, Deletion::Delete) {
        storage::settings::index_deleted(backend.as_ref(), &ctx.cipher, &resolved.uid)
            .await
            .context("repo not deleted: couldn't list it for the purge that follows its grace window")?;
    }
    let cas =
        storage::settings::put_repo_config(backend.as_ref(), resolved.uid.as_str(), &config, etag, &ctx.cipher).await?;
    if cas == Cas::Ok {
        match deletion {
            Deletion::Delete => {
                storage::settings::set_visible_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
                storage::settings::set_deleted_index(backend.as_ref(), &ctx.cipher, &resolved.uid, true).await;
            }
            Deletion::Restore => {
                storage::settings::set_deleted_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
                storage::settings::set_visible_index(
                    backend.as_ref(),
                    &ctx.cipher,
                    &resolved.uid,
                    config.visibility.is_listed(),
                )
                .await;
                crate::webhooks::delivery::queues_released();
            }
        }
    }
    Ok(cas)
}

/// Irreversible: wipes every object under the repo's uid prefix and
/// releases its name claim, unless another repo took it meanwhile, so a
/// future `create` under the same name doesn't pay a degraded
/// conflict-then-reclaim round trip. Normally only
/// reached once a soft-[`delete`]'s grace window has actually elapsed
/// (`mirror::deleted_repo_sweep`) — or, skipping that wait, an instance
/// admin's "force purge now" (`webui::repo_settings`'s `purge_repo` action,
/// gated on `User::is_admin` since it throws away the recovery window
/// [`delete`] exists to provide). Wipes whatever the config says when it is
/// read here; a caller that checked the repo first (its grace, a reviewed
/// plan) wants [`purge_over`] instead.
///
/// # Errors
///
/// The repo isn't currently soft-deleted — this is never a way to skip
/// [`delete`] itself — the config kept changing under every attempt, or the
/// wipe failed.
pub async fn purge(ctx: &AppContext, resolved: &ResolvedRepo, full_name: &str) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        let (current, etag) = resolved.remote.get_repo_config().await?;
        let Some(etag) = etag else {
            bail!("repo isn't deleted");
        };
        match purge_at(ctx, resolved, full_name, current, &etag).await? {
            Cas::Ok => return Ok(()),
            Cas::Conflict => storage::cas_retry_backoff(attempt).await,
        }
    }
    bail!("repo config kept changing concurrently; nothing was purged")
}

/// [`purge`] only if the config is still the one the caller read at `etag`
/// (to check its grace, or to show it in a reviewed plan). `Conflict` means
/// it changed since — restored, deleted again, written in any way — and
/// nothing was deleted. Before the first object goes, the config is
/// claimed by CAS at `etag` (`RepoConfig::purge_started_at`), and
/// [`restore`] refuses a claimed repo: a restore racing the wipe either
/// lands first and turns this into `Conflict`, or fails.
///
/// # Errors
///
/// The repo isn't soft-deleted, or the wipe failed (some objects may be
/// gone; the claim stays, so the repo can only be purged again).
pub async fn purge_over(ctx: &AppContext, resolved: &ResolvedRepo, full_name: &str, etag: &str) -> Result<Cas> {
    let found = resolved.remote.find_repo_config().await?;
    let Some((current, _etag)) = found.filter(|(_, current_etag)| current_etag == etag) else {
        return Ok(Cas::Conflict);
    };
    purge_at(ctx, resolved, full_name, current, etag).await
}

async fn purge_at(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    full_name: &str,
    current: RepoConfig,
    etag: &str,
) -> Result<Cas> {
    if current.deleted_at.is_none() {
        bail!("repo isn't deleted");
    }
    let claimed = RepoConfig {
        purge_started_at: current.purge_started_at.or_else(|| Some(unix_secs())),
        ..current
    };
    let backend = ctx.backend();
    if storage::settings::put_repo_config(
        backend.as_ref(),
        resolved.uid.as_str(),
        &claimed,
        Some(etag),
        &ctx.cipher,
    )
    .await?
        == Cas::Conflict
    {
        return Ok(Cas::Conflict);
    }
    // While the name can still only be this repo's: later on, the redirect may
    // be one that whoever takes the name next has left.
    match storage::settings::repo_name_claim(backend.as_ref(), &ctx.cipher, full_name).await {
        Ok(holder) if holder.as_ref() == Some(&resolved.uid) => {
            storage::settings::try_drop_repo_redirect(backend.as_ref(), full_name).await;
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(target: "gitquarry::repo", repo = %resolved.uid, error = %without_contents(&e),
            "couldn't tell whether a repo being purged holds its name, so a redirect from it may be left"),
    }
    resolved.remote.delete_all().await?;
    // A create may take the name from the moment the manifest is gone, and the
    // claim is then its own. A leftover claim leads to no repo, so the next
    // create of that name takes it over.
    if let Err(e) = storage::settings::release_repo_name(backend.as_ref(), &ctx.cipher, full_name, &resolved.uid).await
    {
        tracing::warn!(target: "gitquarry::repo", repo = %resolved.uid, error = %without_contents(&e),
            "couldn't free a purged repo's name");
    }
    if let Some(owner) = &claimed.owner {
        storage::settings::remove_owner_index(backend.as_ref(), &ctx.cipher, owner, &resolved.uid).await;
    }
    storage::settings::set_visible_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
    storage::settings::set_deleted_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
    // `delete_all` above took the repo's own `mirrors/` objects with it, but
    // this index lives outside the repo prefix: left behind, it makes the
    // external-mirror sweep resolve and list a uid that no longer exists,
    // once per tick, forever — one leaked entry per purged repo.
    let _ = storage::settings::set_mirrors_enabled_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
    // The data is gone by now, so a failure here can't be reported as a
    // failed purge: the caller would audit a wipe that happened as one that
    // didn't. A leftover grant entry names a uid nothing resolves.
    if let Err(e) = access::clear_repo_permission_index(backend.as_ref(), &ctx.cipher, &resolved.uid).await {
        tracing::warn!(target: "gitquarry::repo", repo = %resolved.uid, error = %without_contents(&e),
            "couldn't clear a purged repo's permission index");
    }
    if let Err(e) = storage::settings::drop_repo_redirects_to(backend.as_ref(), &ctx.cipher, &resolved.uid).await {
        tracing::warn!(target: "gitquarry::repo", repo = %resolved.uid, error = %without_contents(&e),
            "couldn't remove every redirect to a purged repo");
    }
    // Outside the repo prefix too, like the mirrors index above.
    if let Err(e) = crate::webhooks::delivery::unmark_repo(ctx, &resolved.uid).await {
        tracing::warn!(target: "gitquarry::webhooks", repo = %resolved.uid, error = %without_contents(&e),
            "couldn't remove a purged repo from the webhook queue index");
    }
    Ok(Cas::Ok)
}
