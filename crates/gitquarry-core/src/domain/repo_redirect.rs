//! Where a repo that was moved went: the read side of the redirects
//! [`super::repo::rename`] leaves under a repo's former names
//! (`storage::settings::repo_redirect`).
//!
//! [`ended`] and [`remove_ended`] are for the entries that outlived their use.
//!
//! [`visibility_of_former`] is for creating a repo under a former name.
//!
//! [`moved`] is only for reading. A caller answers with the new name, or serves a fetch
//! under it, once it has checked that whoever asks may see the repo *under
//! that name*: permissions follow from the namespace in a name, and the one in
//! the former name is the previous owner's. Anyone else gets what a name
//! nobody ever had gets, or the redirect would say that a private repo exists
//! and what it is called now.

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::crypto::Cipher;
use crate::storage::entities::{RepoConfig, Visibility};
use crate::storage::uid::Uid;
use crate::storage::{self, Backend, Cas, REPOS_PREFIX, settings};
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
    let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await? else {
        return Ok(None);
    };
    if config.full_name.is_empty() || config.full_name == former || config.deleted_at.is_some() {
        return Ok(None);
    }
    if !still_leads(ctx, former, &config.full_name, &uid).await? {
        return Ok(None);
    }
    Ok(Some(Moved {
        full_name: config.full_name.clone(),
        resolved: ResolvedRepo {
            remote: ctx.remote_for_uid(&uid),
            uid,
        },
        config,
    }))
}

/// Whether `former`, which has a redirect to the repo `uid`, is free, and `now`,
/// what that repo calls itself, leads to it.
pub(super) async fn still_leads(ctx: &AppContext, former: &str, now: &str, uid: &Uid) -> Result<bool> {
    let backend = ctx.backend();
    // The repo's own claim is the one a move couldn't release, which opens
    // nothing (`settings::resolve_repo_name`).
    let holder = settings::repo_name_claim(backend.as_ref(), &ctx.cipher, former).await?;
    if holder.is_some_and(|holder| holder != *uid)
        || access::namespace_reserved(backend.as_ref(), &ctx.cipher, former).await?
    {
        return Ok(false);
    }
    let named = settings::resolve_repo_name(backend.as_ref(), &ctx.cipher, now).await?;
    Ok(named.as_ref() == Some(uid))
}

/// The visibility of the repo that was called `former` before a move, also
/// where [`moved`] finds none because the repo is soft-deleted or `former` is
/// claimed: clones of it may still push to that name. `None` if no redirect
/// says which repo that was, or its config is gone.
///
/// Whoever is refused by [`moved`]'s rule mustn't be told it.
///
/// # Errors
///
/// The redirect or the repo's config couldn't be read.
pub async fn visibility_of_former(ctx: &AppContext, former: &str) -> Result<Option<Visibility>> {
    let backend = ctx.backend();
    let Some(uid) = settings::repo_redirect(backend.as_ref(), &ctx.cipher, former).await? else {
        return Ok(None);
    };
    let found = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await?;
    Ok(found.map(|(config, _etag)| config.visibility))
}

/// Why a redirect will never be right again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Nothing is left of the repo it leads to.
    RepoGone,
    /// Another repo or a group goes by the former name now. It answers nothing
    /// meanwhile, but would again once that one is gone.
    NameTaken,
}

/// A redirect whose removal failed when it ended.
#[derive(Debug)]
pub struct Ended {
    pub former: String,
    pub uid: Uid,
    pub end: End,
    etag: String,
}

/// Every redirect that has ended and is still stored, by former name. One to a
/// repo that is soft-deleted, or that lost its config, isn't: the repo can come
/// back.
///
/// # Errors
///
/// The redirects couldn't be listed, or one of them, a name claim or a repo's
/// config couldn't be read.
pub async fn ended(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<Ended>> {
    let mut found = Vec::new();
    for former in settings::redirected_repo_names(backend).await? {
        let Some((uid, etag)) = settings::repo_redirect_entry(backend, cipher, &former).await? else {
            continue;
        };
        let end = if is_gone(backend, cipher, &uid).await? {
            End::RepoGone
        } else if is_taken(backend, cipher, &former, &uid).await? {
            End::NameTaken
        } else {
            continue;
        };
        found.push(Ended { former, uid, end, etag });
    }
    Ok(found)
}

/// Deletes the redirect unless it changed since [`ended`] read it, which is
/// the `Conflict`: another repo has left the name, and the entry is its own.
///
/// # Errors
///
/// The bucket refused or failed.
pub async fn remove_ended(backend: &dyn Backend, redirect: &Ended) -> Result<Cas> {
    settings::delete_repo_redirect_at(backend, &redirect.former, &redirect.etag).await
}

async fn is_gone(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<bool> {
    if settings::find_repo_config(backend, uid.as_str(), cipher)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    // A repo that only lost its config still has the rest, and may get it back.
    let left = storage::list_all_keys(backend, &format!("{REPOS_PREFIX}/{uid}/")).await?;
    Ok(left.is_empty())
}

/// Whether something other than `uid` goes by `former`. A claim alone doesn't
/// say so: it may be of a create under way, or left over from one that failed.
pub(crate) async fn is_taken(backend: &dyn Backend, cipher: &Cipher, former: &str, uid: &Uid) -> Result<bool> {
    if access::namespace_reserved(backend, cipher, former).await? {
        return Ok(true);
    }
    let holder = settings::repo_name_claim(backend, cipher, former).await?;
    let Some(holder) = holder.filter(|holder| holder != uid && !holder.is_empty()) else {
        return Ok(false);
    };
    let found = settings::find_repo_config(backend, holder.as_str(), cipher).await?;
    Ok(found.is_some_and(|(config, _etag)| config.full_name == former))
}
