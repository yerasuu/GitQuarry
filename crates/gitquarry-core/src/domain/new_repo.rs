//! The half of a repo's creation that `create`, `fork`, `create_from_template`
//! ([`super::repo`]) and [`super::remote_fork`] share: what
//! [`AppContext::create_repo`] only reserved becomes a repo, or nothing of it
//! stays.

use crate::app::{AppContext, ResolvedRepo};
use crate::storage::entities::RepoConfig;
use crate::storage::remote::Manifest;
use crate::storage::{Cas, settings};
use anyhow::{Result, bail};
use gitquarry_wire::without_contents;

/// Runs `upload`, which stores the repo's contents and answers with the manifest
/// they are complete for, then stores `config` and that manifest, and adds the
/// repo to the owner and visibility indexes. `false` if another create took `config.full_name`
/// over first; then, as on an error before the repo exists, what was written
/// of `dest` is removed.
///
/// `dest` must come from [`AppContext::create_repo`] for `config.full_name`,
/// with nothing written to it yet.
///
/// # Errors
///
/// `upload` or a write failed. The repo stays if only its name couldn't be
/// confirmed: it is whole by then, and the name most likely its own.
pub(super) async fn store(
    ctx: &AppContext,
    dest: &ResolvedRepo,
    config: &RepoConfig,
    locale: gitquarry_i18n::Locale,
    upload: impl Future<Output = Result<Manifest>>,
) -> Result<bool> {
    let stored = async {
        let manifest = upload.await?;
        store_identity(ctx, dest, config, &manifest, locale).await
    }
    .await;
    if let Err(e) = stored {
        discard(ctx, dest, &config.full_name).await;
        return Err(e);
    }
    let backend = ctx.backend();
    // After the manifest, because until it is there another create may take the
    // name for a dead claim.
    let confirmed = settings::confirm_repo_name(backend.as_ref(), &ctx.cipher, &config.full_name, &dest.uid).await;
    if matches!(confirmed, Ok(false)) {
        discard(ctx, dest, &config.full_name).await;
        return confirmed;
    }
    // The name is this repo's from here on, not the one that moved away from it.
    settings::try_drop_repo_redirect(backend.as_ref(), &config.full_name).await;
    // Anybody may have found the repo and pushed to it since the manifest
    // landed, so one whose name couldn't be confirmed is kept, and listed.
    if let Some(owner) = &config.owner {
        settings::add_owner_index(backend.as_ref(), &ctx.cipher, owner, &dest.uid).await;
    }
    settings::set_visible_index(backend.as_ref(), &ctx.cipher, &dest.uid, config.visibility.is_listed()).await;
    confirmed
}

/// The manifest goes after the config: it is what makes a repo exist, and one
/// without its config reads as a live, public repo with no owner.
async fn store_identity(
    ctx: &AppContext,
    dest: &ResolvedRepo,
    config: &RepoConfig,
    manifest: &Manifest,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    // Both create-only: `dest` was minted for this repo, so anything already
    // there isn't its own.
    let backend = ctx.backend();
    if settings::put_repo_config(backend.as_ref(), dest.uid.as_str(), config, None, &ctx.cipher).await? == Cas::Conflict
        || dest.remote.put_manifest(manifest, None).await? == Cas::Conflict
    {
        bail!("{}", gitquarry_i18n::shared::repo::copy_seems_to_have_failed(locale));
    }
    Ok(())
}

/// Best-effort: the caller reports what stopped the creation, not this.
async fn discard(ctx: &AppContext, dest: &ResolvedRepo, full_name: &str) {
    if let Err(e) = dest.remote.delete_all().await {
        tracing::warn!(target: "gitquarry::repo", repo = %dest.uid, error = %without_contents(&e),
            "couldn't remove what an unfinished repo creation wrote");
        return;
    }
    if let Err(e) = settings::release_repo_name(ctx.backend().as_ref(), &ctx.cipher, full_name, &dest.uid).await {
        tracing::warn!(target: "gitquarry::repo", repo = %dest.uid, error = %without_contents(&e),
            "couldn't free the name of an unfinished repo creation");
    }
}
