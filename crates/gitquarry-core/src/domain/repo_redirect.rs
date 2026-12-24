//! Where a repo that was moved went: the read side of the redirects
//! [`super::repo::rename`] leaves under a repo's former names
//! (`storage::settings::repo_redirect`).
//!
//! Only for reading. A caller answers with the new name, or serves a fetch
//! under it, once it has checked that whoever asks may see the repo *under
//! that name*: permissions follow from the namespace in a name, and the one in
//! the former name is the previous owner's. Anyone else gets what a name
//! nobody ever had gets, or the redirect would say that a private repo exists
//! and what it is called now.

use crate::app::{AppContext, ResolvedRepo};
use crate::storage::entities::RepoConfig;
use crate::storage::settings;
use anyhow::Result;

/// The repo a former name redirects to.
pub struct Moved {
    /// What the repo is called now.
    pub full_name: String,
    pub resolved: ResolvedRepo,
    pub config: RepoConfig,
}

/// The repo that was called `former` before a move, if `former` still stands
/// for it: `None` once another repo or a group holds the name, even if the
/// redirect outlived that, and for a repo that is back under it, soft-deleted,
/// purged, or that its current name doesn't lead to.
///
/// Doesn't say whether the caller may see the repo; see the module.
///
/// # Errors
///
/// The redirect, a name claim or the repo's config couldn't be read.
pub async fn moved(ctx: &AppContext, former: &str) -> Result<Option<Moved>> {
    let backend = ctx.backend();
    let Some(uid) = settings::repo_redirect(backend.as_ref(), &ctx.cipher, former).await? else {
        return Ok(None);
    };
    // The repo's own claim is the one a move couldn't release, which opens
    // nothing (`settings::resolve_repo_name`).
    let holder = settings::repo_name_claim(backend.as_ref(), &ctx.cipher, former).await?;
    if holder.is_some_and(|holder| holder != uid)
        || crate::auth::access::namespace_reserved(backend.as_ref(), &ctx.cipher, former).await?
    {
        return Ok(None);
    }
    let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await? else {
        return Ok(None);
    };
    if config.full_name.is_empty() || config.full_name == former || config.deleted_at.is_some() {
        return Ok(None);
    }
    let Some(resolved) = ctx.resolve_repo(&config.full_name).await? else {
        return Ok(None);
    };
    if resolved.uid != uid {
        return Ok(None);
    }
    Ok(Some(Moved {
        full_name: config.full_name.clone(),
        resolved,
        config,
    }))
}
