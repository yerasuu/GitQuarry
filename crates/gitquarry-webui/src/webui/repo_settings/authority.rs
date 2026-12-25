//! Who may submit a settings action, and what a soft-deleted repo hides.

use super::RepoConfForm;
use crate::auth::web::login;
use crate::webui::{AppError, effective_locale, url_encode};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::entities::RepoConfig;

/// Whether `form`'s action needs `Owner`-tier authority (delete/transfer,
/// or granting `Maintainer`+ to someone else) or just `Maintainer` (every
/// other settings action, including granting a tier below `Maintainer`).
pub(super) fn needs_owner_tier(form: &RepoConfForm) -> bool {
    match form.action.as_str() {
        "delete_repo" | "restore_repo" | "move_repo" => true,
        // A mirror ships this repo's contents to a third party and stores a
        // credential for it — the same ownership-level decision as handing
        // the repo to someone else, not an everyday setting like a
        // description or a protected branch. `sync_mirror_now` is in here
        // too: it's the one action that reaches the external side
        // immediately, without waiting for a sweep.
        "add_mirror" | "edit_mirror" | "delete_mirror" | "sync_mirror_now" | "approve_deletions"
        | "discard_deletions" | "restore_deletion" | "preview_deletions" => true,
        // Irreversible, unlike a restore, which only puts back what a delete
        // took and so stays at the settings tier.
        "purge_release_trash" => true,
        // Read-only, but it makes the server reach the forge with the
        // mirror's token and shows what the remote holds.
        "view_mirror_diff" => true,
        // Overwrites one side's history: the preview reaches the forge like
        // the difference view, the apply and the restore rewrite a ref.
        "preview_mirror_force" | "apply_mirror_force" | "restore_mirror_force" => true,
        // Same decision one step further: what of this repo becomes public.
        // The preview is included because it renders the repo's whole file
        // list and its secret-scan findings, "publish now" because it pushes.
        "add_publish_mirror"
        | "edit_publish_mirror"
        | "delete_publish_mirror"
        | "preview_publish_mirror"
        | "publish_mirror_now" => true,
        "set_perm" => matches!(form.perm.as_str(), "maintainer" | "owner"),
        _ => false,
    }
}

/// `None` if this request may proceed with the authority `form`'s action
/// needs on `repo` ([`access::can_manage_repo_members_for`] or
/// [`access::can_manage_repo_settings_for`], per [`needs_owner_tier`]), or
/// for a `form` of `None` (a GET of a section `Maintainer` may open) the
/// settings tier; `Some(response)` is what to return instead. Global admins always
/// qualify — folded into those two calls already, same as
/// `crate::settings::web::require_admin`. This is what lets a `Maintainer`/
/// `Owner` grant on THIS repo manage it without needing `is_admin`. Same
/// "no login configured leaves admin pages open" and "session but not
/// entitled" split as that shared gate, just scoped to one repo's tier
/// instead of the global flag.
pub(crate) async fn require_repo_authority(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    repo: &str,
    form: Option<&RepoConfForm>,
) -> Result<Option<Response>, AppError> {
    let login_configured = login::login_enforced(ctx).await;
    if !login_configured {
        // Same first-boot handling as `settings::web::require_admin`: the
        // startup token, exchanged at `/_bootstrap`, is what stands in for
        // the session that can't exist yet.
        if crate::webui::bootstrap::holds_grant(ctx, headers) {
            return Ok(None);
        }
        let locale = effective_locale(ctx, headers).await;
        return Ok(Some(
            AppError::forbidden(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::settings::bootstrap_grant_required(locale)
            ))
            .into_response(),
        ));
    }
    let Some(user) = login::current_user(ctx, headers).await else {
        return Ok(Some(
            Redirect::to(&format!("/_login?return_to={}", url_encode(&format!("/{repo}")))).into_response(),
        ));
    };
    let allowed = if form.is_some_and(|form| form.action == "purge_repo") {
        // Stricter than `needs_owner_tier`: skipping the grace window
        // entirely is an instance-admin call, not something a repo's own
        // Owner tier grants — see `domain::repo::purge`'s doc comment.
        user.is_admin
    } else if form.is_some_and(needs_owner_tier) {
        access::can_manage_repo_members_for(ctx.backend().as_ref(), &ctx.cipher, &user.username, repo).await?
    } else {
        access::can_manage_repo_settings_for(ctx.backend().as_ref(), &ctx.cipher, &user.username, repo).await?
    };
    if allowed {
        return Ok(None);
    }
    let locale = effective_locale(ctx, headers).await;
    Ok(Some(
        AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::insufficient_repo_permission(locale)
        ))
        .into_response(),
    ))
}

/// Whether `config`'s repo is soft-deleted and so out of reach for `me`, who
/// already passed [`require_repo_authority`]: the grants outlive the deletion
/// for a restore, but only an admin opens the repo's settings before it.
/// `None` is the bootstrap-grant holder, who acts as one.
pub(crate) fn hidden_by_deletion(config: &RepoConfig, me: Option<&User>) -> bool {
    config.deleted_at.is_some() && me.is_some_and(|user| !user.is_admin)
}
