//! The half of a repo's creation that `create`, `fork`, `create_from_template`
//! ([`super::repo`]) and [`super::remote_fork`] share: what
//! [`AppContext::create_repo`] only reserved becomes a repo, or nothing of it
//! stays.

use crate::app::{AppContext, ResolvedRepo};
use crate::storage::entities::RepoConfig;
use crate::storage::remote::Manifest;
use crate::storage::{Cas, settings};
use anyhow::{Result, bail};

/// Runs `upload` (whatever of the repo's contents `manifest` needs), then
/// stores `config` and `manifest`, and adds the repo to the owner and
/// visibility indexes. `false` if another create took `config.full_name`
/// over first; then, as on an error, what was written of `dest` is removed.
///
/// `dest` must come from [`AppContext::create_repo`] for `config.full_name`,
/// with nothing written to it yet.
///
/// # Errors
///
/// `upload` or a write failed.
pub(super) async fn store(
    ctx: &AppContext,
    dest: &ResolvedRepo,
    config: &RepoConfig,
    manifest: &Manifest,
    locale: gitquarry_i18n::Locale,
    upload: impl Future<Output = Result<()>>,
) -> Result<bool> {
    let stored = async {
        upload.await?;
        store_identity(ctx, dest, config, manifest, locale).await
    }
    .await;
    if !matches!(stored, Ok(true)) {
        discard(ctx, dest, &config.full_name).await;
        return stored;
    }
    let backend = ctx.backend();
    if let Some(owner) = &config.owner {
        settings::add_owner_index(backend.as_ref(), &ctx.cipher, owner, &dest.uid).await;
    }
    settings::set_visible_index(backend.as_ref(), &ctx.cipher, &dest.uid, config.visibility.is_listed()).await;
    Ok(true)
}

/// The manifest goes after the config: it is what makes a repo exist, and one
/// without its config reads as a live, public repo with no owner. The name is
/// confirmed after both, because until the manifest is there another create
/// may take it for a dead claim.
async fn store_identity(
    ctx: &AppContext,
    dest: &ResolvedRepo,
    config: &RepoConfig,
    manifest: &Manifest,
    locale: gitquarry_i18n::Locale,
) -> Result<bool> {
    // Both create-only: `dest` was minted for this repo, so anything already
    // there isn't its own.
    let backend = ctx.backend();
    if settings::put_repo_config(backend.as_ref(), dest.uid.as_str(), config, None, &ctx.cipher).await? == Cas::Conflict
        || dest.remote.put_manifest(manifest, None).await? == Cas::Conflict
    {
        bail!("{}", gitquarry_i18n::shared::repo::copy_seems_to_have_failed(locale));
    }
    settings::confirm_repo_name(backend.as_ref(), &ctx.cipher, &config.full_name, &dest.uid).await
}

/// Best-effort: the caller reports what stopped the creation, not this.
async fn discard(ctx: &AppContext, dest: &ResolvedRepo, full_name: &str) {
    if let Err(e) = dest.remote.delete_all().await {
        tracing::warn!(target: "gitquarry::repo", repo = %dest.uid, error = %format!("{e:#}"),
            "couldn't remove what an unfinished repo creation wrote");
        return;
    }
    if let Err(e) = settings::release_repo_name_of(ctx.backend().as_ref(), &ctx.cipher, full_name, &dest.uid).await {
        tracing::warn!(target: "gitquarry::repo", repo = %dest.uid, error = %format!("{e:#}"),
            "couldn't free the name of an unfinished repo creation");
    }
}
