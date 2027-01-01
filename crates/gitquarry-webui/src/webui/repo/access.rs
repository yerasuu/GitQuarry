//! Whether the current request may see, name or change a repo.

use crate::auth::web::login;
use crate::webui::{AppError, bootstrap};
use anyhow::Result;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo_lookup::{Asker, Named, NamedRepo, RepoLookup};
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use std::collections::BTreeSet;

/// `true` if the current request can see the repo `config` is of. A
/// soft-deleted one is hidden from everyone but an admin, who needs its page
/// to restore it. For any other its visibility decides: `Public` and
/// `Unlisted` always (anyone holding the URL reads an `Unlisted` repo, that
/// tier only changes what gets listed — see [`can_list_repo`]); otherwise the
/// same rule as [`can_list_repo`]. Shared
/// with [`crate::webui::fork`], which needs the same check on the *source* repo
/// before letting anyone copy it.
///
/// An `Unlisted` repo marks the response `noindex` here ([`crate::webui::robots`]),
/// which is what covers its non-HTML responses (raw files, archives, atom).
pub(crate) async fn can_view_repo(
    ctx: &AppContext,
    headers: &HeaderMap,
    name: &str,
    config: &RepoConfig,
) -> Result<bool, AppError> {
    if config.deleted_at.is_some() {
        return Ok(login::current_user(ctx, headers).await.is_some_and(|u| u.is_admin));
    }
    if config.visibility == Visibility::Unlisted {
        crate::webui::robots::mark_unlisted();
        return Ok(true);
    }
    can_list_repo(ctx, headers, name, config).await
}

/// What the current request gets of the repo it names.
pub(crate) enum Opened {
    Repo(Box<NamedRepo>),
    /// The name is one the repo had before a move, and this is what it is called now.
    /// Only for whoever may see it named by someone else under that name
    /// ([`can_list_repo`]): a redirect would tell anyone else that a private repo
    /// exists and what it is called. An unlisted one is open to whoever has its
    /// address, and a rename is how that address is taken back, so knowing the
    /// former one isn't enough.
    Moved(String),
    /// No such repo, or none the request may know of.
    Hidden,
}

/// What a request opens a repo for, which decides who else gets one that
/// [`can_view_repo`] doesn't let them see.
#[derive(Clone, Copy)]
pub(crate) enum Purpose<'a> {
    View,
    /// Its settings: also for the operator before any login exists, and for an owner
    /// of a soft-deleted repo, who restores it from there.
    Settings,
    /// To take it off a list of the caller's own, which has these: they already know
    /// of a repo in it.
    Listed(&'a BTreeSet<Uid>),
}

/// The repo that this request calls `name`, already sanitized. Every page and form
/// that takes a repo's name finds it here: whatever is [`Opened::Hidden`] took the same
/// reads ([`RepoLookup::refuse`]), and callers must answer it one way.
///
/// # Errors
///
/// Storage failures, and a damaged repo for whoever may see it.
pub(crate) async fn open_repo(
    ctx: &AppContext,
    headers: &HeaderMap,
    name: &str,
    purpose: Purpose<'_>,
) -> Result<Opened, AppError> {
    // Before the lookup, and so for any name.
    let me = login::current_user(ctx, headers).await;
    let is_operator = matches!(purpose, Purpose::Settings)
        && me.is_none()
        && bootstrap::holds_grant(ctx, headers)
        && !login::login_enforced(ctx).await;
    let asker = || me.as_ref().map_or(Asker::Anonymous, Asker::User);
    let (mut lookup, named) = RepoLookup::find(ctx, name).await?;
    match named {
        Named::Repo(repo) => {
            let is_open = is_operator
                || match can_view_repo(ctx, headers, name, &repo.config).await {
                    Ok(is_viewable) => is_viewable,
                    Err(e) => {
                        // A damaged group fails any name in it, and no sooner for a repo.
                        lookup.refuse(asker()).await?;
                        return Err(e);
                    }
                }
                || match (purpose, &me) {
                    (Purpose::Settings, Some(me)) if repo.config.deleted_at.is_some() => {
                        lookup.permission(me, &repo).await? >= Some(Permission::Owner)
                    }
                    (Purpose::Listed(known), _) => known.contains(&repo.resolved.uid),
                    (Purpose::View | Purpose::Settings, _) => false,
                };
            if is_open {
                return Ok(Opened::Repo(Box::new(repo)));
            }
        }
        Named::Former(repo) => {
            let is_listable = match (repo.config.visibility, &me) {
                (Visibility::Public, _) | (Visibility::Limited, Some(_)) => true,
                (_, Some(me)) => me.is_admin || lookup.permission(me, &repo).await? >= Some(Permission::Reporter),
                (_, None) => false,
            };
            if is_listable && lookup.still_leads(&repo).await? {
                return Ok(Opened::Moved(repo.full_name));
            }
        }
        Named::Nothing => {}
    }
    lookup.refuse(asker()).await?;
    Ok(Opened::Hidden)
}

/// The repo `name`, if this request may see it under that name.
///
/// # Errors
///
/// As [`open_repo`].
pub(crate) async fn viewable_repo(
    ctx: &AppContext,
    headers: &HeaderMap,
    name: &str,
) -> Result<Option<NamedRepo>, AppError> {
    Ok(match open_repo(ctx, headers, name, Purpose::View).await? {
        Opened::Repo(repo) => Some(*repo),
        Opened::Moved(_) | Opened::Hidden => None,
    })
}

/// The repo `name`, if the current request may go on to change it or copy it: what
/// every handler of such a write calls before looking at grants.
///
/// # Errors
///
/// 404 when it can't see the repo ([`open_repo`]): a refused write must not
/// confirm that a private one exists. 400 when the repo is soft-deleted, which
/// only an admin gets to hear: they see its page to restore or purge it, and
/// anything else written meanwhile would come back with it unannounced.
pub(crate) async fn writable_repo(
    ctx: &AppContext,
    headers: &HeaderMap,
    name: &str,
    purpose: Purpose<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<NamedRepo, AppError> {
    let Opened::Repo(repo) = open_repo(ctx, headers, name, purpose).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found(locale, name)
        )));
    };
    let is_listed = matches!(purpose, Purpose::Listed(known) if known.contains(&repo.resolved.uid));
    if repo.config.deleted_at.is_some() && !is_listed {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_is_deleted(locale, name)
        )));
    }
    Ok(*repo)
}

/// Refuses, with 403, a change to an archived repo, whose config is `config`:
/// code, releases, merge requests, issues, milestones or board. Called after
/// [`writable_repo`], so only whoever can see the repo hears that it is archived.
pub(crate) fn require_unarchived(config: &RepoConfig, locale: gitquarry_i18n::Locale) -> Result<(), AppError> {
    if config.archived {
        return Err(AppError::archived(locale));
    }
    Ok(())
}

/// `true` if the current request may see this repo *named in a listing*
/// someone else put together (a public favorites list): a soft-deleted one
/// never, not even to an admin; `Public` always; `Limited` needs *a* session, no specific grant on this repo; `Private`
/// and `Unlisted` need `is_admin` (sees everything regardless of
/// `access.json`, same reasoning as the admin-page gate) or at least
/// `Permission::Reporter` from `effective_permission` (not `User::repos`
/// directly, so group/team-inherited access counts too) — a `Guest`-tier
/// grant alone does not unlock browsing.
pub(crate) async fn can_list_repo(
    ctx: &AppContext,
    headers: &HeaderMap,
    name: &str,
    config: &RepoConfig,
) -> Result<bool, AppError> {
    if config.deleted_at.is_some() {
        return Ok(false);
    }
    let visibility = config.visibility;
    if visibility == Visibility::Public {
        return Ok(true);
    }
    Ok(match login::current_user(ctx, headers).await {
        Some(_) if visibility == Visibility::Limited => true,
        Some(u) if u.is_admin => true,
        Some(u) => {
            gitquarry_core::auth::access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, &u, name)
                .await?
                >= Some(Permission::Reporter)
        }
        None => false,
    })
}

/// The config of the repo `uid`, for a page of another repo to name it as its
/// fork source or as where a merge request comes from. `None` if it is gone or
/// this request may not see it listed ([`can_list_repo`]): seeing the page
/// says nothing about the repo it points at.
pub(super) async fn listable_repo(
    ctx: &AppContext,
    headers: &HeaderMap,
    uid: &Uid,
) -> Result<Option<RepoConfig>, AppError> {
    let Some((config, _etag)) = ctx.remote_for_uid(uid).find_repo_config().await? else {
        return Ok(None);
    };
    let listable = can_list_repo(ctx, headers, &config.full_name, &config).await?;
    Ok(listable.then_some(config))
}
