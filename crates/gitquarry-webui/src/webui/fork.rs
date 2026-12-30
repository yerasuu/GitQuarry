//! `POST /_fork`: copies a whole repo (every object under its S3 prefix —
//! manifest, config, every pack) to a new one under the caller's own
//! username or a group they own, server-side via
//! [`gitquarry_core::storage::remote::Remote::copy_all_to`] — same primitive
//! `webui::repo_settings`'s "move repo" uses, just to a namespace the caller
//! doesn't have to be an admin for. Open to any logged-in user, as `/_new` is,
//! and the destination is always a namespace the caller already controls,
//! never an arbitrary one: here not even for an admin.
//!
//! Also handles federation layer 2's fork-from-peer (`form.peer` non-empty):
//! same destination-namespace rules, but the source is a linked peer's repo.
//! Core resolves the destination owner itself (it owns `User`/`Group`,
//! federation doesn't), then hands off to `gitquarry-federation` via
//! `POST /_internal-out/fork` (`webui::federation_client::request_fork`),
//! which re-validates the peer link (not banned, at least `BrowseAndFork`)
//! before forwarding back to core's own
//! `POST /_internal/repos/fork-from-remote` for the actual git mechanic.

use super::{AppError, State_, effective_locale, layout_for_viewer, require_csrf, require_login, url_encode};
use crate::auth::web::login;
use crate::webui::federation_client;
use crate::webui::guards::session_guard;
use axum::extract::{Form, Path, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::User;
use gitquarry_core::copy_slots::TooManyCopies;
use gitquarry_core::domain;
use gitquarry_core::owner_quota::OverQuota;
use gitquarry_core::repo_quota::{self, TooManyRepos};
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::remote::{AccessLost, WriteGuard};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::validate;
use maud::html;
use std::sync::Arc;

#[derive(serde::Deserialize)]
pub(crate) struct ForkForm {
    /// Full name (`owner/name`) of the repo being forked *on the peer*
    /// (`peer` non-empty) — only used by the fork-from-peer branch. That
    /// form posts to `/_fork/{repo}` too (the only route there is), but the
    /// path there names no local repo, so this field stays the source of
    /// truth for it. The same-bucket fork takes its source from the URL path
    /// (see `handler_fork_post`'s own `Path(source)` param).
    #[serde(default)]
    source: String,
    /// Linked peer's `Peer::name`, or empty for a same-bucket fork — the
    /// only thing that decides which branch below runs.
    #[serde(default)]
    peer: String,
    /// The caller's own username, or a group they can manage — checked
    /// against `access.json`, never trusted as free text (same reasoning
    /// as `repo_new::NewRepoForm::namespace`).
    namespace: String,
    name: String,
    #[serde(default)]
    csrf: String,
}

/// A rejected local fork (bad name, destination already exists, ...)
/// re-renders a small standalone page with this same form — everything
/// the caller typed still filled in, the reason shown above it — instead
/// of losing it to the generic error page. Duplicates (rather than reuses)
/// `webui::repo::summary::render_fork_form`'s markup: that helper is
/// private to `webui::repo`, and this is the one place outside it that
/// needs the same small form. The federation fork-from-peer path (`form.peer`
/// non-empty) doesn't go through this — a separate, more involved UI
/// surface left for its own pass.
async fn fork_error_page(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    me: &gitquarry_core::auth::entities::User,
    source: &str,
    namespace: &str,
    name: &str,
    message: &str,
) -> Result<Response, AppError> {
    let locale = effective_locale(ctx, headers).await;
    // Only the groups `me` actually belongs to (plus their subgroups), read
    // from the `user-group` index — not every group in the bucket, which
    // this used to list just to filter almost all of it back out.
    // A fork can't go to a group that can't be read.
    let groups = gitquarry_core::auth::domain::group::visible_groups(ctx, me)
        .await?
        .items;
    let topnav = login::topnav(ctx, headers).await;
    let body = html! {
        p class="alert alert-err" { (message) }
        form method="post" action=(format!("/_fork/{}", crate::webui::url_encode(source))) class="fork-form" {
            (crate::webui::PreEscaped(crate::webui::csrf_field(headers)))
            select name="namespace" {
                option value=(me.username) selected[namespace == me.username] { (me.username) }
                @for name in crate::auth::web::groups::manageable_group_names(&groups, &me.uid, me.is_admin) {
                    option value=(name) selected[namespace == name] { (name) }
                }
            }
            input name="name" size="20" value=(name);
            button type="submit" class="btn" { (crate::webui::icons::fork()) " " (gitquarry_i18n::web::repo::summary::fork_button(locale)) }
        }
    }
    .into_string();
    Ok(Html(layout_for_viewer(ctx, headers, "fork", "", &body, &topnav, locale).await).into_response())
}

/// Whether `me` still may see `source` and create a repo in `namespace`, owned
/// by `owner`: asked once the copy is made, before the new repo shows it.
pub(super) fn copy_guard(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: &User,
    source: &Uid,
    namespace: &str,
    owner: &OwnerRef,
) -> WriteGuard {
    let asked = Arc::new((headers.clone(), source.clone(), namespace.to_string(), owner.clone()));
    session_guard(ctx, headers, me, move |ctx, me| {
        let asked = Arc::clone(&asked);
        async move {
            let (headers, source, namespace, owner) = asked.as_ref();
            let config = ctx.remote_for_uid(source).find_repo_config().await?;
            let (config, _etag) = config
                .filter(|(config, _etag)| config.deleted_at.is_none())
                .ok_or(AccessLost::Repo)?;
            let seen = super::repo::can_view_repo(&ctx, headers, &config.full_name, &config).await;
            if !seen.map_err(AppError::into_cause)? {
                return Err(AccessLost::Repo.into());
            }
            if domain::repo::fork_owner(&ctx, &me, namespace).await?.as_ref() != Some(owner) {
                return Err(AccessLost::Permission.into());
            }
            Ok(())
        }
    })
}

/// What to tell whoever asked for a repo or a copy that was refused before it
/// started, `None` for a failure.
pub(super) fn copy_refusal(e: &anyhow::Error, locale: gitquarry_i18n::Locale) -> Option<String> {
    if let Some(busy) = e.downcast_ref::<TooManyCopies>() {
        return Some(busy.message(locale));
    }
    if let Some(full) = e.downcast_ref::<TooManyRepos>() {
        return Some(full.message(locale));
    }
    e.downcast_ref::<OverQuota>().map(|full| full.message(locale))
}

/// `GET` on this POST-only mutation target: what a browser asks for when it
/// reloads or backs into the URL a rejected submit left in the address bar.
/// The repo is in the path, so it can land on the repo that was being forked
/// rather than on the router's generic "back to the index" fallback.
pub(crate) async fn handler_mutation_get(Path(repo): Path<String>) -> Response {
    super::guards::repo_mutation_redirect(&repo, "")
}

pub(crate) async fn handler_fork_post(
    State(ctx): State_,
    // The repo being forked: from the URL now, not a hidden field, and
    // still re-validated/re-checked (existence + visibility) below rather
    // than trusted.
    Path(source): Path<String>,
    headers: HeaderMap,
    Form(form): Form<ForkForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, "/").await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let namespace = form.namespace.trim();

    let peer_name = form.peer.trim();
    if !peer_name.is_empty() {
        let source_repo = validate::sanitize_path(&form.source).map_err(AppError::bad_request)?;
        let Some(federation) = ctx.federation.clone() else {
            return Err(AppError::not_found(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::repo::repo_not_found(locale, peer_name)
            )));
        };
        let dest_owner = domain::repo::fork_owner(&ctx, &me, namespace).await?.ok_or_else(|| {
            AppError::bad_request(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::repo::invalid_namespace(locale, namespace)
            ))
        })?;
        let (_, dest) = domain::repo::new_repo_name(namespace, &form.name, locale).map_err(AppError::bad_request)?;
        // Best-effort, never re-fetched after this — same tolerance the
        // pre-split `fork_from_peer` already had for a stale/missing cache
        // entry: worst case the new repo just starts with no description.
        let description = federation_client::peer_repos(&federation)
            .await
            .into_iter()
            .find(|(name, _)| name == peer_name)
            .and_then(|(_, repos)| repos.into_iter().find(|r| r.name == source_repo))
            .and_then(|r| r.description);

        let location = format!("/{}", url_encode(&dest));
        let peer_name = peer_name.to_string();
        // Core finishes the fork even if this browser leaves, and it must
        // reach the audit log then too.
        let shutdown = ctx.shutdown.clone();
        let outcome = shutdown
            .run_to_end(async move {
                let (dest_owner_kind, dest_owner_uid) = match &dest_owner {
                    OwnerRef::User(uid) => ("user", uid),
                    OwnerRef::Group(uid) => ("group", uid),
                };
                let outcome = federation_client::request_fork(
                    &federation,
                    &federation_client::ForkRequest {
                        peer_name: &peer_name,
                        source_repo_name: &source_repo,
                        dest_full_name: &dest,
                        dest_owner_kind,
                        dest_owner_uid,
                        description,
                        acting_username: &me.username,
                    },
                )
                .await;
                if outcome.ok {
                    gitquarry_core::storage::audit::record(
                        ctx.backend().as_ref(),
                        &ctx.cipher,
                        &me.username,
                        "repo.fork",
                        &dest,
                        Some(format!("{peer_name}:{source_repo}")),
                    )
                    .await;
                }
                outcome
            })
            .await?;
        if !outcome.ok {
            return Err(AppError::bad_request(anyhow::anyhow!(
                "{}",
                outcome.reason.unwrap_or_else(|| "fork failed".to_string())
            )));
        }

        return Ok(Redirect::to(&location).into_response());
    }

    let source = validate::sanitize_path(&source).map_err(AppError::bad_request)?;
    let Some(source_resolved) = ctx.resolve_repo(&source).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found(locale, &source)
        )));
    };
    let (source_config, _etag) = source_resolved.remote.get_repo_config().await?;
    // Same visibility check the repo page itself applies: forking can't be
    // a side channel to read a private repo you otherwise couldn't see.
    super::repo::require_writable_repo(&ctx, &headers, &source, &source_config, locale).await?;

    // Re-rendered as a form error rather than an error page, since the
    // namespace field is what led here and the form keeps what was typed.
    let Some(dest_owner) = domain::repo::fork_owner(&ctx, &me, namespace).await? else {
        let msg = gitquarry_i18n::shared::repo::invalid_namespace(locale, namespace);
        return fork_error_page(&ctx, &headers, &me, &source, namespace, &form.name, &msg).await;
    };
    let (dest_display_name, dest) = match domain::repo::new_repo_name(namespace, &form.name, locale) {
        Ok(names) => names,
        Err(e) => return fork_error_page(&ctx, &headers, &me, &source, namespace, &form.name, &e.to_string()).await,
    };
    if dest == source {
        let msg = gitquarry_i18n::shared::repo::destination_is_same_repo(locale);
        return fork_error_page(&ctx, &headers, &me, &source, namespace, &form.name, &msg).await;
    }
    let source_resolved = ResolvedRepo {
        remote: source_resolved.remote.guarded_by(copy_guard(
            &ctx,
            &headers,
            &me,
            &source_resolved.uid,
            namespace,
            &dest_owner,
        )),
        uid: source_resolved.uid,
    };
    let location = format!("/{}", url_encode(&dest));
    // To its end even if this browser leaves: a copy cut half-way leaves
    // objects that nothing removes, and a finished one must be audited.
    let shutdown = ctx.shutdown.clone();
    let forked = shutdown
        .run_to_end({
            let (ctx, me, source, dest) = (Arc::clone(&ctx), me.clone(), source.clone(), dest.clone());
            async move {
                let copy = domain::repo::fork(
                    &ctx,
                    &source_resolved,
                    &dest,
                    Some(dest_display_name),
                    dest_owner,
                    &me.username,
                    locale,
                );
                let forked = repo_quota::exempt_if(me.is_admin, copy).await?;
                if forked.is_some() {
                    gitquarry_core::storage::audit::record(
                        ctx.backend().as_ref(),
                        &ctx.cipher,
                        &me.username,
                        "repo.fork",
                        &dest,
                        Some(source),
                    )
                    .await;
                }
                anyhow::Ok(forked)
            }
        })
        .await?;
    let forked = match forked {
        Ok(forked) => forked,
        Err(e) => {
            let Some(msg) = copy_refusal(&e, locale) else {
                return Err(e.into());
            };
            return fork_error_page(&ctx, &headers, &me, &source, namespace, &form.name, &msg).await;
        }
    };
    if forked.is_none() {
        let msg = gitquarry_i18n::shared::repo::repo_already_exists_at(locale, &dest);
        return fork_error_page(&ctx, &headers, &me, &source, namespace, &form.name, &msg).await;
    }

    Ok(Redirect::to(&location).into_response())
}
