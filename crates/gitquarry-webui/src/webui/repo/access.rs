//! Whether the current request may see, name or change a repo.

use crate::auth::web::login;
use crate::webui::AppError;
use anyhow::Result;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;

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

/// Whether the current request may go on to change the repo `config` is of, or
/// copy it: what every handler of such a write calls before looking at grants.
///
/// # Errors
///
/// 404 when it can't see the repo ([`can_view_repo`]): a refused write must not
/// confirm that a private one exists. 400 when the repo is soft-deleted, which
/// only an admin gets to hear: they see its page to restore or purge it, and
/// anything else written meanwhile would come back with it unannounced.
pub(crate) async fn require_writable_repo(
    ctx: &AppContext,
    headers: &HeaderMap,
    name: &str,
    config: &RepoConfig,
    locale: gitquarry_i18n::Locale,
) -> Result<(), AppError> {
    if !can_view_repo(ctx, headers, name, config).await? {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found(locale, name)
        )));
    }
    if config.deleted_at.is_some() {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_is_deleted(locale, name)
        )));
    }
    Ok(())
}

/// Refuses, with 403, a change to a ref, a release or a merge request of the
/// archived repo `config` is of. Called after [`require_writable_repo`], so only whoever
/// can see the repo hears that it is archived.
pub(crate) fn require_unarchived(config: &RepoConfig, locale: gitquarry_i18n::Locale) -> Result<(), AppError> {
    if config.archived {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_is_archived(locale)
        )));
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
