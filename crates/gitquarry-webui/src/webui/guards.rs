//! Shared auth guard: "is anyone logged in", and what makes it ask again.

use super::escaping::url_encode;
use crate::auth::web::login::CURRENT_USER_MEMO;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, REQUEST_BACKEND, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::storage::remote::{AccessLost, WriteGuard};
use std::cell::RefCell;
use std::sync::Arc;

/// `Ok(user)` for any logged-in session, admin or not — shared by every
/// `/_account/*` self-service section ([`crate::auth::web::security`],
/// [`crate::auth::web::favorites`], [`crate::auth::web::appearance`], ...)
/// that needs an identity to scope its action to, unlike
/// `crate::settings::web::require_admin` there's no "login not configured ->
/// stay open" exemption: self-service inherently needs a session.
/// `return_to_page` is the page to bounce back to after `/_login` (e.g.
/// `/_account/security`) — each caller's own path, not a client-submitted
/// one. No separate "is this the caller's own profile" guard exists
/// anymore: none of these URLs carry a `{username}` segment to check
/// against in the first place — see `crate::webui::account_settings_page`'s
/// own doc comment for why.
pub(crate) async fn require_login(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    return_to_page: &str,
) -> Result<User, Box<Response>> {
    match crate::auth::web::login::current_user(ctx, headers).await {
        Some(user) => Ok(user),
        None => Err(Box::new(
            Redirect::to(&format!("/_login?return_to={}", url_encode(return_to_page))).into_response(),
        )),
    }
}

/// Runs `work` with nothing remembered of what the request has read so far, the
/// session's account included. For what comes after a body: its sender decides
/// how long it takes, and what let the request in may have been taken away
/// meanwhile. `work` has to check all of it itself, [`require_login`] first.
pub(crate) async fn by_what_is_stored_now<T>(ctx: &AppContext, work: impl Future<Output = T>) -> T {
    let work = REQUEST_BACKEND.scope(ctx.latest_backend(), work);
    CURRENT_USER_MEMO.scope(RefCell::new(None), work).await
}

/// Who a web write still has to be allowed to.
#[derive(Clone, Copy)]
pub(crate) enum Tier {
    Developer,
    /// Who may change the repo's settings.
    Settings,
    /// Who may delete the repo or hand it over.
    Ownership,
    /// An instance admin's alone.
    Instance,
}

/// In what state a repo still takes a write.
#[derive(Clone, Copy)]
pub(crate) enum While {
    /// Neither archived nor deleted.
    Writable,
    /// Archived or not: its settings change all the same.
    Kept,
    /// Deleted too, for what is written over the config it was decided on.
    Stored,
}

/// `resolved` for a write of `me`'s to what the repo holds, which takes `tier`:
/// each publication asks again whether their session, account and grants still
/// allow it and the repo isn't archived. Packing and uploading what it needs
/// first can take hours.
pub(crate) fn guarded(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: &User,
    resolved: ResolvedRepo,
    tier: Tier,
) -> ResolvedRepo {
    guarded_while(ctx, headers, me, resolved, tier, While::Writable)
}

/// [`guarded`] for a write that a repo in the state `lasting` takes.
pub(crate) fn guarded_while(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: &User,
    resolved: ResolvedRepo,
    tier: Tier,
    lasting: While,
) -> ResolvedRepo {
    let uid = resolved.uid.clone();
    let guard = session_guard(ctx, headers, me, move |ctx, me| {
        let uid = uid.clone();
        async move {
            let config = ctx.remote_for_uid(&uid).find_repo_config().await?;
            let (config, _etag) = config
                .filter(|(config, _etag)| config.deleted_at.is_none() || matches!(lasting, While::Stored))
                .ok_or(AccessLost::Repo)?;
            let (backend, cipher, name) = (ctx.backend(), &ctx.cipher, &config.full_name);
            let allowed = match tier {
                Tier::Developer => {
                    access::effective_permission_for_user(backend.as_ref(), cipher, &me, name).await?
                        >= Some(Permission::Developer)
                }
                Tier::Settings => {
                    access::can_manage_repo_settings_for(backend.as_ref(), cipher, &me.username, name).await?
                }
                Tier::Ownership => {
                    access::can_manage_repo_members_for(backend.as_ref(), cipher, &me.username, name).await?
                }
                Tier::Instance => me.is_admin,
            };
            if !allowed {
                return Err(AccessLost::Permission.into());
            }
            if config.archived && matches!(lasting, While::Writable) {
                return Err(AccessLost::Archived.into());
            }
            Ok(())
        }
    });
    ResolvedRepo {
        uid: resolved.uid,
        remote: resolved.remote.guarded_by(guard),
    }
}

/// A guard that `me`'s session still is one, and then that `allowed` holds for
/// them as they are stored now. Nothing is remembered from the request.
pub(crate) fn session_guard<F>(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: &User,
    allowed: impl Fn(Arc<AppContext>, User) -> F + Send + Sync + 'static,
) -> WriteGuard
where
    F: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let asked = Arc::new((Arc::clone(ctx), headers.clone(), me.uid.clone(), allowed));
    WriteGuard::new(move || {
        let asked = Arc::clone(&asked);
        async move {
            let (ctx, headers, uid, allowed) = asked.as_ref();
            by_what_is_stored_now(ctx, async {
                let me = crate::auth::web::login::current_user(ctx, headers).await;
                let me = me.filter(|me| me.uid == *uid).ok_or(AccessLost::Credential)?;
                allowed(Arc::clone(ctx), me).await
            })
            .await
        }
    })
}

/// The `GET` fallback of a POST-only `/_<target>/{*repo}` route: back to the
/// repo the path names, with `query` (`""` or `?view=...`) appended.
///
/// The wildcard arrives percent-decoded, so `%2Fevil.com` is `/evil.com` by
/// now and `format!("/{repo}")` would be the protocol-relative `//evil.com`.
/// [`gitquarry_core::validate::sanitize_path`] drops empty segments and
/// rejects the rest of what can't be a repo name; a rejected path lands on
/// the index.
pub(crate) fn repo_mutation_redirect(repo: &str, query: &str) -> Response {
    if let Ok(repo) = gitquarry_core::validate::sanitize_path(repo) {
        Redirect::to(&format!("/{}{query}", url_encode(&repo))).into_response()
    } else {
        Redirect::to("/").into_response()
    }
}
