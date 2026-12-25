//! A single repo's "settings" tab:
//! - description/visibility (`<repo>/.conf/config.json` — `owner` lives in
//!   the same object but isn't editable here: it's always derived from the
//!   repo's own namespace, see [`general::save_conf`]. Actually changing who
//!   a repo belongs to means moving it, see [`move_repo::move_repo`]).
//! - default branch (`Manifest::head`, not `RepoConfig` — see
//!   [`default_branch::save_default_branch`]).
//! - per-user ssh:// permissions — a Pijul-Nest-style grid, adapted to what
//!   git actually has: no discussions/channels/tags, no "everybody" row
//!   (ssh:// always requires an authorized pubkey), just the five
//!   [`gitquarry_core::auth::entities::Permission`] tiers per user, same enum
//!   [`gitquarry_core::auth::access`] already uses.
//! - deleting the repo outright (irreversible, gated by typing the repo's
//!   full name — see [`danger_zone::render_delete_repo_form`]).
//!
//! Split out of [`crate::settings`] (server-wide settings) because it's a
//! per-repo concern with its own gate call ([`require_repo_authority`],
//! which — unlike [`crate::settings::web::require_admin`] — also lets a
//! `Maintainer`/`Owner`-tier grant on this one repo through, not just
//! global admins) despite living behind the same `POST /{repo}` route as
//! the rest of [`super::repo`]'s views.
//!
//! One file per sub-form (mirrors the layout `gitquarry_core::git::browse`
//! uses for its own per-concern split), each its own `?view=settings_<id>`
//! page (`settings_sections`, the sidebar in [`render_settings_section`]) —
//! the general/description
//! section alone keeps the bare `?view=settings` id, both because it's the
//! first tab and because it's also `header_bar`'s own top-level "Settings"
//! tab target. All wired together by [`handler_repo_conf_post`] (the single
//! `POST` dispatcher every sub-form still shares — one route, same as
//! before, only the *response* narrowed from all 13 sections to whichever
//! one owns the action that just posted) and [`render_settings_section`]
//! (assembles one section's sub-nav + markup, called by both that POST
//! handler and `repo::handler_repo`'s own GET dispatch).

mod close_issues;
mod danger_zone;
mod default_branch;
mod general;
mod issue_fields;
mod labels;
mod lfs_limit;
mod mirror_deletions;
mod mirror_diff;
mod mirror_force;
mod mirror_notice;
mod mirrors;
mod move_repo;
pub(crate) use move_repo::MoveTargets;
mod permissions;
mod protected_branches;
mod protected_tags;
mod publish_mirrors;
mod release_status;
mod release_trash;
mod require_signed_commits;
mod required_reviewers;
mod topics;
mod webhooks;
mod workflow;

use super::{
    AppError, Flash, State_, csrf_field, effective_density, effective_locale, effective_theme, layout,
    owner_is_linkable, render_flash, render_repo_action_buttons, require_csrf, tracker_ui_active, url_encode,
};
use crate::auth::web::login;
use crate::webui::repo_link;
use axum::extract::{Form, Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::domain::issue_fields::IssueField;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::validate;
use maud::{Markup, PreEscaped, html};

/// What each `save_*` helper below reports back, instead of a
/// `Flash<'static>` directly: locale-resolved messages (the CAS conflict,
/// a translated success) are *owned* `String`s, which can't fit `Flash`'s
/// borrowed `&str` — so the actual `Flash` is only built once, in
/// [`handler_repo_conf_post`], where those strings already live long
/// enough to be borrowed from.
enum FlashOutcome {
    Ok(String),
    Conflict,
    Invalid(String),
}

/// Whether `form`'s action needs `Owner`-tier authority (delete/transfer,
/// or granting `Maintainer`+ to someone else) or just `Maintainer` (every
/// other settings action, including granting a tier below `Maintainer`).
fn needs_owner_tier(form: &RepoConfForm) -> bool {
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
/// `super::settings::require_admin`. This is what lets a `Maintainer`/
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

pub(crate) async fn handler_repo_conf_post(
    State(ctx): State_,
    Path(raw_repo): Path<String>,
    headers: HeaderMap,
    Form(form): Form<RepoConfForm>,
) -> Result<Response, AppError> {
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let name = validate::sanitize_path(&raw_repo).map_err(AppError::bad_request)?;
    // `None` only for the bootstrap-grant holder, who acts as the operator
    // before any login exists (see `require_repo_authority`). Read before that
    // gate: a session that ends after it would pass for the operator.
    let me = login::current_user(&ctx, &headers).await;
    if let Some(resp) = require_repo_authority(&ctx, &headers, &name, Some(&form)).await? {
        return Ok(resp);
    }
    let not_found = || {
        AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &name)
        ))
    };
    let Some(resolved) = ctx.resolve_repo(&name).await? else {
        return Err(not_found());
    };
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let refused_by_deletion =
        config.deleted_at.is_some() && !matches!(form.action.as_str(), "restore_repo" | "purge_repo");
    if refused_by_deletion && hidden_by_deletion(&config, me.as_ref()) {
        return Err(not_found());
    }
    // A repo can't go to an account that can't be read.
    let users = access::list_all_users(&ctx.backend(), &ctx.cipher).await?.items;
    let group_names = access::list_group_names(ctx.backend().as_ref()).await?;
    let move_targets = MoveTargets::for_actor(&ctx, me.as_ref(), &name, &users, &group_names).await?;
    let actor = me.as_ref().map_or("", |u| u.username.as_str());

    let mut shown_preview = None;
    let mut shown_diff = None;
    let mut shown_force = None;
    let mut shown_delete = None;
    let mut shown_secret = None;
    let outcome = match form.action.as_str() {
        _ if refused_by_deletion => FlashOutcome::Invalid(gitquarry_i18n::shared::repo::repo_is_deleted(locale, &name)),
        "delete_repo" if form.confirm_name.trim() != name => FlashOutcome::Invalid(
            gitquarry_i18n::shared::repo::type_name_to_confirm_deletion(locale, &name),
        ),
        "delete_repo" => {
            gitquarry_core::domain::repo::delete(&ctx, &resolved, &name).await?;
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                "repo.delete",
                &name,
                None,
            )
            .await;
            return Ok(Redirect::to("/").into_response());
        }
        "purge_repo" if form.confirm_name.trim() != name => FlashOutcome::Invalid(
            gitquarry_i18n::shared::repo::type_name_to_confirm_deletion(locale, &name),
        ),
        "purge_repo" => {
            // Audited before the wipe too, as `gitquarry repos purge` does: a wipe that fails half-way
            // or a process killed during one still leaves a record that it began.
            let backend = ctx.backend();
            let audit = |action: &'static str, detail: Option<String>| {
                gitquarry_core::storage::audit::record(backend.as_ref(), &ctx.cipher, actor, action, &name, detail)
            };
            let plan = format!("uid={}", resolved.uid);
            audit("repo.purge.start", Some(plan.clone())).await;
            match gitquarry_core::domain::repo::purge(&ctx, &resolved, &name).await {
                Ok(()) => audit("repo.purge", Some(plan)).await,
                Err(e) => {
                    audit("repo.purge.failed", Some(format!("{plan} error={e:#}"))).await;
                    return Err(e.into());
                }
            }
            return Ok(Redirect::to("/").into_response());
        }
        "restore_repo" => {
            gitquarry_core::domain::repo::restore(&ctx, &resolved).await?;
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                "repo.restore",
                &name,
                None,
            )
            .await;
            return Ok(Redirect::to(&repo_link(&name, "settings", "").to_string()).into_response());
        }
        "move_repo" => match move_repo::move_repo(&ctx, me.as_ref(), &resolved, &name, &form, locale).await? {
            Err(msg) => FlashOutcome::Invalid(msg),
            Ok(new_name) => return Ok(Redirect::to(&format!("/{}", url_encode(&new_name))).into_response()),
        },
        "set_perm" => permissions::save_perm(&ctx, &resolved, &name, &form, me.as_ref(), locale).await?,
        "set_default_branch" => {
            default_branch::save_default_branch(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "set_protected_branches" => {
            protected_branches::save_protected_branches(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "set_protected_tags" => {
            protected_tags::save_protected_tags(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "set_require_signed_commits" => {
            require_signed_commits::save_require_signed_commits(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "set_topics" => topics::save_topics(&ctx, &resolved, &name, &form, actor, locale).await?,
        "set_required_reviewers" => {
            required_reviewers::save_required_reviewers(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "set_close_issues_on" => {
            close_issues::save_close_issues_on(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "set_labels" => labels::save_labels(&ctx, &resolved, &name, &form, actor, locale).await?,
        "set_workflow_states" => workflow::save_workflow(&ctx, &resolved, &name, &form, actor, locale).await?,
        "set_issue_priorities" => {
            issue_fields::save_issue_field(&ctx, &resolved, &name, &form, actor, IssueField::Priority, locale).await?
        }
        "set_issue_kinds" => {
            issue_fields::save_issue_field(&ctx, &resolved, &name, &form, actor, IssueField::Kind, locale).await?
        }
        "set_lfs_max_blob_size" => {
            lfs_limit::save_lfs_max_blob_size(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "add_mirror" | "edit_mirror" | "sync_mirror_now" => {
            mirrors::save_mirror(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "delete_mirror" => {
            let (outcome, confirm) = mirrors::delete_mirror(&ctx, &resolved, &name, &form, actor, locale).await?;
            shown_delete = confirm;
            outcome
        }
        "approve_deletions" | "discard_deletions" | "restore_deletion" | "preview_deletions" => {
            mirror_deletions::save_deletions(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "restore_release_trash" | "purge_release_trash" => {
            release_trash::save_release_trash(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "view_mirror_diff" => {
            let (outcome, diff) = mirror_diff::view_diff(&ctx, &resolved, &form, locale).await?;
            shown_diff = diff;
            outcome
        }
        "preview_mirror_force" | "apply_mirror_force" | "restore_mirror_force" => {
            let (outcome, force) = mirror_force::save_force(&ctx, &resolved, &form, actor, locale).await?;
            shown_force = force;
            outcome
        }
        "add_publish_mirror"
        | "edit_publish_mirror"
        | "delete_publish_mirror"
        | "preview_publish_mirror"
        | "publish_mirror_now" => {
            let (outcome, preview) =
                publish_mirrors::save_publish_mirror(&ctx, &resolved, &name, &form, actor, locale).await?;
            shown_preview = preview;
            outcome
        }
        "add_webhook" | "edit_webhook" | "rotate_webhook_secret" | "delete_webhook" => {
            let (outcome, secret) = webhooks::save_webhook(&ctx, &resolved, &name, &form, actor, locale).await?;
            shown_secret = secret;
            outcome
        }
        "redeliver_webhook" => webhooks::redeliver(&ctx, &resolved, &name, &form, actor, locale).await,
        _ => general::save_conf(&ctx, &resolved, &name, &form, actor, locale).await?,
    };
    let is_async = headers.contains_key(super::ASYNC_HEADER);
    let cas_conflict_msg = gitquarry_i18n::shared::cas_conflict(locale);
    // Async is different from the plain fallback below: none of this page's
    // three async targets (`#mirrors-section`, `#perm-grid`, and every
    // other action's `#repo-settings-section-body` — see
    // `render_settings_section`'s own doc comment) is guaranteed to
    // contain a flash banner (the first two don't), so a rejected/
    // conflicted save goes through `AppError` here instead: a real non-2xx
    // status, picked up by `extractFlashMessage`/`showErrorToast` the same
    // way any other failed `data-async` request already is — same
    // reasoning `keys::handler_keys_post`'s own doc comment gives for its
    // `fail!`. Checked before any of `save_conf`/`save_topics`/etc.'s
    // success paths below, so it also covers the two narrow fragments that
    // were already async (`sync_mirror_now`/`delete_mirror`/`set_perm`)
    // and previously had this same gap. A deletion refused for confirmation
    // is the exception: its answer is the confirmation panel, swapped in
    // below like any other mirrors-section response.
    if is_async && shown_delete.is_none() {
        match &outcome {
            FlashOutcome::Conflict => return Err(AppError::bad_request(anyhow::anyhow!("{}", cas_conflict_msg))),
            FlashOutcome::Invalid(msg) => return Err(AppError::bad_request(anyhow::anyhow!("{msg}"))),
            FlashOutcome::Ok(_) => {}
        }
    }
    let flash = match &outcome {
        FlashOutcome::Ok(msg) => Flash::Ok(msg),
        FlashOutcome::Conflict => Flash::Err(&cas_conflict_msg),
        FlashOutcome::Invalid(msg) => Flash::Err(msg),
    };
    // `Some(&form)` only on a rejected/conflicted save — every sub-form
    // below re-renders from freshly-refetched `config`/`manifest` regardless
    // of outcome, so without this a failed submit would silently discard
    // whatever the user just typed and show the old stored value instead.
    let retry_form: Option<&RepoConfForm> =
        matches!(outcome, FlashOutcome::Conflict | FlashOutcome::Invalid(_)).then_some(&form);

    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let (manifest, _etag) = resolved.remote.get_manifest().await?;
    let actions = render_repo_action_buttons(&ctx, &name, &resolved.uid, &headers).await;
    let owner_display =
        access::resolve_owner_display(ctx.backend().as_ref(), &ctx.cipher, config.owner.as_ref()).await?;
    let granted = access::list_repo_permissions(&ctx.backend(), &ctx.cipher, &resolved.uid).await?;
    let reviewers_without_grant =
        fetch_reviewers_without_grant(&ctx, &resolved.uid, &config, section_for_action(&form.action)).await?;
    let mirrors_list = gitquarry_mirror_external::domain::list_with_etags(&ctx, &resolved.uid).await?;
    let unfinished_deletions = gitquarry_mirror_external::domain::unfinished_deletions(&ctx, &resolved.uid).await?;
    let mr_links_by_mirror = mirrors::fetch_mr_links_by_mirror(&ctx, &resolved.uid, &mirrors_list).await?;
    let deletion_records = mirror_deletions::fetch_deletion_records(&ctx, &resolved.uid, &mirrors_list).await?;
    let forced_records = mirror_force::fetch_forced_records(&ctx, &resolved.uid, &mirrors_list).await?;
    let release_links = release_status::fetch_release_links(&ctx, &resolved.uid, &mirrors_list).await?;
    let release_trash = release_trash::fetch_release_trash(&resolved).await?;
    let publish_mirrors_list = publish_mirrors::list_publish_mirrors(&ctx, &resolved.uid).await?;
    let on_replica = mirrors_on_replica(&ctx, section_for_action(&form.action)).await?;
    let webhooks_list = gitquarry_core::domain::webhook::list(&ctx, &resolved.uid).await?;
    let delivery_log = if form.action == "redeliver_webhook" {
        webhooks::fetch_delivery_log(&ctx, &resolved.uid, &form.webhook_id).await?
    } else {
        None
    };
    // Async (`data-async-target="#mirrors-section"`, see `super::ASYNC_HEADER`'s
    // own doc comment): `sync_mirror_now`/`delete_mirror` only ever change
    // this one section, and everything `render_mirrors_section` needs is
    // already fetched above regardless of which action fired -- no extra
    // query for this path.
    if is_async && matches!(form.action.as_str(), "sync_mirror_now" | "delete_mirror") {
        return Ok(axum::response::Html(
            mirrors::render_mirrors_section(
                &name,
                &mirrors_list,
                &unfinished_deletions,
                mirrors::MirrorRows {
                    mr_links: &mr_links_by_mirror,
                    deletion_records: &deletion_records,
                    forced_records: &forced_records,
                    release_links: &release_links,
                },
                shown_delete.as_ref(),
                &csrf_field(&headers),
                locale,
            )
            .into_string(),
        )
        .into_response());
    }
    // Async (`data-async-target="#perm-grid"`, see `super::ASYNC_HEADER`'s
    // own doc comment): `set_perm` (row save or the add-access form) only
    // ever changes this one grid, and `granted` is already fetched above
    // regardless of which action fired.
    if is_async && form.action == "set_perm" {
        return Ok(axum::response::Html(
            permissions::render_perm_grid_fragment(&name, &granted.items, &csrf_field(&headers), locale).into_string(),
        )
        .into_response());
    }
    // Async, every other action (general/topics/labels/protected-branches/
    // protected-tags/signed-commits/reviewers/lfs-limit/move/danger-zone's
    // own name-mismatch retry — everything not already handled by the two
    // narrower targets above): `render_settings_section` re-renders the
    // one active section, wrapped in `#repo-settings-body` (see that fn's
    // own doc comment) so `data-async-target="#repo-settings-body"` has
    // something to swap.
    if is_async {
        return Ok(one_time(
            shown_secret.is_some(),
            axum::response::Html(
                render_settings_section(
                    section_for_action(&form.action),
                    &name,
                    &config,
                    owner_display.as_deref().unwrap_or(""),
                    Namespaces {
                        move_targets: &move_targets,
                    },
                    RepoState {
                        manifest: &manifest,
                        granted: &granted,
                        reviewers_without_grant: &reviewers_without_grant,
                        mirrors: &mirrors_list,
                        unfinished_mirror_deletions: &unfinished_deletions,
                        mr_links: &mr_links_by_mirror,
                        deletion_records: &deletion_records,
                        forced_records: &forced_records,
                        release_links: &release_links,
                        release_trash: &release_trash,
                        publish_mirrors: &publish_mirrors_list,
                        on_replica,
                        webhooks: &webhooks_list,
                        webhook_deliveries: delivery_log.as_ref(),
                    },
                    PageChrome {
                        csrf: &csrf_field(&headers),
                        message: Some(flash),
                        publish_preview: shown_preview.as_ref(),
                        mirror_diff: shown_diff.as_ref(),
                        mirror_force: shown_force.as_ref(),
                        mirror_delete: shown_delete.as_ref(),
                        webhook_secret: shown_secret.as_ref(),
                        retry: retry_form,
                        locale,
                    },
                )
                .into_string(),
            ),
        ));
    }
    let density = effective_density(&ctx, &headers).await;
    let header = super::header_bar(
        &name,
        "",
        "settings",
        super::HeaderExtras {
            description: config.description.as_deref(),
            display_name: config.display_name.as_deref(),
            archived: config.archived,
            visibility: config.visibility,
            branches: &[],
            menu_extra: &actions,
            below_header: "",
            sub_tabs: "",
            tracker_active: tracker_ui_active(&ctx),
            owner_linked: owner_is_linkable(&ctx, &headers, &name).await,
            locale,
        },
    );
    let topnav = login::topnav(&ctx, &headers).await;
    let body = render_settings_section(
        section_for_action(&form.action),
        &name,
        &config,
        owner_display.as_deref().unwrap_or(""),
        Namespaces {
            move_targets: &move_targets,
        },
        RepoState {
            manifest: &manifest,
            granted: &granted,
            reviewers_without_grant: &reviewers_without_grant,
            mirrors: &mirrors_list,
            unfinished_mirror_deletions: &unfinished_deletions,
            mr_links: &mr_links_by_mirror,
            deletion_records: &deletion_records,
            forced_records: &forced_records,
            release_links: &release_links,
            release_trash: &release_trash,
            publish_mirrors: &publish_mirrors_list,
            on_replica,
            webhooks: &webhooks_list,
            webhook_deliveries: delivery_log.as_ref(),
        },
        PageChrome {
            csrf: &csrf_field(&headers),
            message: Some(flash),
            publish_preview: shown_preview.as_ref(),
            mirror_diff: shown_diff.as_ref(),
            mirror_force: shown_force.as_ref(),
            mirror_delete: shown_delete.as_ref(),
            webhook_secret: shown_secret.as_ref(),
            retry: retry_form,
            locale,
        },
    )
    .into_string();
    Ok(one_time(
        shown_secret.is_some(),
        axum::response::Html(layout(
            &name,
            &header,
            &body,
            &topnav,
            effective_theme(&ctx, &headers).await,
            density,
            locale,
        )),
    ))
}

/// A failure to ask the tracker which entries issues use.
#[cfg(feature = "tracker")]
fn tracker_error(e: anyhow::Error) -> AppError {
    crate::webui::tracker_client::app_error(e)
}

#[cfg(not(feature = "tracker"))]
fn tracker_error(e: anyhow::Error) -> AppError {
    AppError::from(e)
}

/// A response showing a webhook secret is `no-store` whoever asked for it:
/// the session-keyed default (`webui::security_headers`) doesn't cover a
/// first-boot bootstrap grant, and nothing may keep the secret around.
fn one_time(secret_shown: bool, page: axum::response::Html<String>) -> Response {
    let mut resp = page.into_response();
    if secret_shown {
        resp.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
    }
    resp
}

#[derive(serde::Deserialize)]
pub(crate) struct RepoConfForm {
    /// `"save_conf"` (default — the description/visibility form below
    /// doesn't send this field at all) or one of `set_perm`/`set_topics`/
    /// `delete_repo`/... (every other sub-form on this page). One
    /// `POST /{repo}` handles all of them so the settings tab stays a
    /// single route, same convention `/_users` uses for its own actions.
    ///
    /// Wire name `conf_action`, not `action`: `permissions.rs`'s `set_perm`
    /// forms and `mirrors.rs`'s `sync_mirror_now`/`delete_mirror` forms are
    /// `data-async` -- `HTMLFormElement` is `[OverrideBuiltins]`, so a
    /// control literally named `action` shadows the form's own `.action`
    /// IDL property, and `style/app.js`'s `fetchFragment(form.action, ...)`
    /// got the `<input>` element instead of the URL, 404-ing. Every sub-form
    /// under `repo_settings/` shares this one struct/field, so the rename
    /// applies even to the plain (non-`data-async`) ones for consistency.
    #[serde(default, rename = "conf_action")]
    action: String,
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    visibility: String,
    /// Only read by `save_conf` — checkbox, present ("1") only if checked.
    #[serde(default)]
    archived: String,
    /// Only read by `save_conf` — checkbox, present ("1") only if checked.
    #[serde(default)]
    is_template: String,
    /// Only read by `set_perm`.
    #[serde(default)]
    username: String,
    /// Only read by `set_perm`: one of the five `Permission` tier names, or
    /// `"none"` (clears the explicit entry — falls back to that user's own
    /// `*` default, if any, same as any other repo they haven't listed).
    #[serde(default)]
    perm: String,
    /// A branch name (no `refs/heads/` prefix) — only read by
    /// `set_default_branch`.
    #[serde(default)]
    branch: String,
    /// Comma-separated branch names — only read by `set_protected_branches`.
    #[serde(default)]
    protected: String,
    /// Comma-separated tag names — only read by `set_protected_tags`.
    #[serde(default)]
    protected_tags: String,
    /// Comma-separated branch names — only read by `set_require_signed_commits`.
    #[serde(default)]
    signed_required: String,
    /// Comma-separated topic labels — only read by `set_topics`.
    #[serde(default)]
    topics: String,
    /// Comma-separated usernames — only read by `set_required_reviewers`.
    #[serde(default)]
    required_reviewers: String,
    /// `default_branch` or `any_branch` — only read by `set_close_issues_on`.
    #[serde(default)]
    close_issues_on: String,
    /// `"name:#color, name:#color, ..."` — only read by `set_labels`.
    #[serde(default)]
    labels: String,
    /// One `id | name` or `id | name | terminal` line per state — only read
    /// by `set_workflow_states`.
    #[serde(default)]
    workflow_states: String,
    /// One `id | name` line per entry — only read by `set_issue_priorities`.
    #[serde(default)]
    issue_priorities: String,
    /// One `id | name` line per entry — only read by `set_issue_kinds`.
    #[serde(default)]
    issue_kinds: String,
    /// `gitquarry_core::mirror::gc::parse_size` syntax (`"50M"`) — only read by
    /// `set_lfs_max_blob_size`. Empty clears it (feature off for this repo).
    #[serde(default)]
    lfs_max_blob_size: String,
    /// Only read by `delete_repo`/`purge_repo`/`move_repo`: has to equal the
    /// repo's full (pre-move) name exactly, or the action is refused —
    /// typing it out is the only friction between clicking a button and an
    /// irreversible `DeleteObjects`, or every existing clone URL breaking.
    #[serde(default)]
    confirm_name: String,
    /// Only read by `move_repo`: the destination's namespace (an existing
    /// username or group — same rule as `owner`) and the repo-local part
    /// of its new name.
    #[serde(default)]
    new_namespace: String,
    #[serde(default)]
    new_local_name: String,
    /// Only read by `move_repo`: checkbox, present ("1") only if checked.
    #[serde(default)]
    drop_grants: String,
    /// Only read by `edit_mirror`/`delete_mirror`/`sync_mirror_now` and the
    /// deletion actions (`approve_deletions`, `discard_deletions`,
    /// `restore_deletion`, `preview_deletions`).
    #[serde(default)]
    mirror_id: String,
    /// Only read by `approve_deletions`/`discard_deletions`: one
    /// `<side> <sha> <ref>` line per queued deletion the page showed.
    #[serde(default)]
    deletion_entries: String,
    /// Only read by `restore_deletion` and `restore_mirror_force`: the side,
    /// ref and sha of the record the clicked row showed.
    #[serde(default)]
    restore_side: String,
    #[serde(default)]
    restore_ref: String,
    #[serde(default)]
    restore_sha: String,
    /// Only read by `restore_deletion`: the name to restore under, empty for
    /// the record's own.
    #[serde(default)]
    restore_as: String,
    /// Only read by `restore_release_trash`/`purge_release_trash`: the trash
    /// record's id, and for a purge the same id typed back.
    #[serde(default)]
    trash_id: String,
    #[serde(default)]
    trash_confirm: String,
    /// Only read by `view_mirror_diff`: the full ref name, the two shas a
    /// panel already showed (empty on the first view), each side's commit
    /// page offset, and the side and path of one file's diff.
    #[serde(default)]
    diff_ref: String,
    #[serde(default)]
    diff_local_sha: String,
    #[serde(default)]
    diff_remote_sha: String,
    #[serde(default)]
    diff_local_offset: String,
    #[serde(default)]
    diff_remote_offset: String,
    #[serde(default)]
    diff_side: String,
    #[serde(default)]
    diff_path: String,
    /// Only read by `preview_mirror_force`/`apply_mirror_force`: the full ref
    /// name, `local_wins` or `remote_wins`, and the two shas the difference
    /// panel showed.
    #[serde(default)]
    force_ref: String,
    #[serde(default)]
    force_direction: String,
    #[serde(default)]
    force_local_sha: String,
    #[serde(default)]
    force_remote_sha: String,
    /// Only read by `apply_mirror_force`: the ref name as the user typed it,
    /// and the default branch's own confirmation (checkbox, "1" if checked).
    #[serde(default)]
    force_confirm_ref: String,
    #[serde(default)]
    force_confirm_head: String,
    /// Only read by `delete_mirror`: "1" from the confirmation panel, the
    /// user's consent to purge records that can still restore a ref.
    #[serde(default)]
    confirm_purge: String,
    /// Only read by `edit_mirror` — CAS guard, same role `confirm_name`
    /// plays for delete/move but for concurrency instead of confirmation.
    #[serde(default)]
    mirror_etag: String,
    /// Only read by `add_mirror`/`edit_mirror`.
    #[serde(default)]
    remote_url: String,
    /// Only read by `add_mirror`/`edit_mirror` — empty on an edit means
    /// "keep the currently stored token", never "clear it" (there's no way
    /// to have an enabled mirror with no token at all).
    #[serde(default)]
    token: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    direction: String,
    #[serde(default)]
    label: String,
    /// Only read by `add_mirror`/`edit_mirror` — checkbox, present ("1")
    /// only if checked.
    #[serde(default)]
    mirror_enabled: String,
    /// Only read by `add_mirror`/`edit_mirror` — checkbox, present ("1")
    /// only if checked. Track B opt-in, see `ExternalMirror::sync_merge_requests`.
    #[serde(default)]
    sync_merge_requests: String,
    /// Only read by `add_mirror`/`edit_mirror` — checkbox, present ("1")
    /// only if checked. Release-phase opt-in, see `ExternalMirror::sync_releases`.
    #[serde(default)]
    sync_releases: String,
    /// Only read by `add_mirror`/`edit_mirror` — comma-separated, same
    /// convention as the repo-settings protected-branches field. See
    /// `ExternalMirror::branch_patterns`.
    #[serde(default)]
    branch_patterns: String,
    /// The fields below up to `on_diverge_assets` are only read by
    /// `add_mirror`/`edit_mirror`; see the `ExternalMirror` field of the same
    /// name. Comma-separated, like `branch_patterns`.
    #[serde(default)]
    tag_patterns: String,
    /// `off`/`confirm`/`auto`; anything else, or absent, is `off`.
    #[serde(default)]
    deletions: String,
    /// Checkbox, present ("1") only if checked.
    #[serde(default)]
    move_tags: String,
    /// Empty means the default cap.
    #[serde(default)]
    max_deletions_per_run: String,
    /// Empty means the default of 30 days.
    #[serde(default)]
    applied_retention_days: String,
    /// Empty means the default of 30 days, 0 never. Absent keeps what the
    /// mirror has: read as empty, a page loaded before the field existed
    /// would turn on the purge of a mirror set to never.
    #[serde(default)]
    release_trash_retention_days: Option<String>,
    /// Empty means the default priority.
    #[serde(default)]
    sync_priority: String,
    /// `manual`/`local_wins`/`remote_wins`/`newest_wins`; anything else, or
    /// absent, is `manual`.
    #[serde(default)]
    on_diverge_branches: String,
    #[serde(default)]
    on_diverge_tags: String,
    #[serde(default)]
    on_diverge_releases: String,
    #[serde(default)]
    on_diverge_assets: String,
    /// Only read by `edit_publish_mirror`/`delete_publish_mirror`/
    /// `preview_publish_mirror`/`publish_mirror_now`.
    #[serde(default)]
    publish_mirror_id: String,
    /// Only read by `edit_publish_mirror` — its CAS guard.
    #[serde(default)]
    publish_mirror_etag: String,
    /// The fields below are only read by `add_publish_mirror`/
    /// `edit_publish_mirror` (`label`/`remote_url` above are shared with the
    /// external-mirror form). Multi-line ones take one entry per line.
    #[serde(default)]
    publish_mode: String,
    #[serde(default)]
    publish_include: String,
    #[serde(default)]
    publish_exclude: String,
    /// Checkbox, present ("1") only if checked.
    #[serde(default)]
    publish_exclude_submodules: String,
    /// Checkbox, present ("1") only if checked.
    #[serde(default)]
    publish_strip_empty_dirs: String,
    /// Comma-separated.
    #[serde(default)]
    publish_branches: String,
    /// Comma-separated.
    #[serde(default)]
    publish_tags: String,
    /// `private public [name]` per line.
    #[serde(default)]
    publish_identities: String,
    #[serde(default)]
    publish_unmapped: String,
    #[serde(default)]
    publish_spdx: String,
    /// `sha [path]` per line.
    #[serde(default)]
    publish_secret_allowlist: String,
    /// `PublishMirror::mode`; `publish_mode` above is the filter's.
    #[serde(default)]
    publish_run_mode: String,
    #[serde(default)]
    publish_publisher_name: String,
    #[serde(default)]
    publish_publisher_email: String,
    /// Checkbox, present ("1") only if checked: bumps
    /// `PublishMirror::filter_epoch`, the confirmation a change to a
    /// history mirror's output needs.
    #[serde(default)]
    publish_confirm_epoch_bump: String,
    /// Only read by `edit_webhook`/`rotate_webhook_secret`/`delete_webhook`/
    /// `redeliver_webhook`.
    #[serde(default)]
    webhook_id: String,
    /// Only read by `redeliver_webhook`.
    #[serde(default)]
    delivery_id: String,
    /// The fields below are only read by `add_webhook`/`edit_webhook`. One
    /// checkbox per event, present ("1") only if checked: a urlencoded form
    /// can't carry a list into one field here.
    #[serde(default)]
    webhook_url: String,
    #[serde(default)]
    webhook_push: String,
    #[serde(default)]
    webhook_issue: String,
    #[serde(default)]
    webhook_merge_request: String,
    #[serde(default)]
    webhook_merge_request_updated: String,
    #[serde(default)]
    webhook_merge_request_comment: String,
    #[serde(default)]
    webhook_merge_request_review: String,
    /// Only read by `edit_webhook`. Checkbox, present ("1") only if checked.
    #[serde(default)]
    webhook_active: String,
    /// Only read by `add_webhook`; empty generates one.
    #[serde(default)]
    webhook_secret: String,
}

/// Namespace choices the settings forms offer; see [`MoveTargets`].
pub(crate) struct Namespaces<'a> {
    pub move_targets: &'a MoveTargets,
}

/// Re-exported so `webui::repo`'s own GET handler (a sibling module, not a
/// descendant of this one) can fetch the same data
/// [`handler_repo_conf_post`] does without `mirrors` itself needing to be
/// anything but private — same "cross into a submodule only through a
/// `pub(crate)` item right here" convention every other name reaching
/// outside this module already follows.
pub(crate) use mirror_deletions::fetch_deletion_records;
pub(crate) use mirror_force::fetch_forced_records;
pub(crate) use mirrors::fetch_mr_links_by_mirror;
pub(crate) use publish_mirrors::list_publish_mirrors;
pub(crate) use release_status::{fetch_release_links, render_linked_mirrors};
pub(crate) use release_trash::fetch_release_trash;
pub(crate) use required_reviewers::fetch_reviewers_without_grant;
pub(crate) use webhooks::{DeliveryLog, fetch_delivery_log};

/// Whether `section` is one of the two that list mirrors and the bucket is a
/// backup's replica, where none of them syncs on its own
/// (`gitquarry_core::backup::replica_mark`).
///
/// # Errors
///
/// The replica mark can't be read.
pub(crate) async fn mirrors_on_replica(ctx: &gitquarry_core::app::AppContext, section: &str) -> anyhow::Result<bool> {
    match section {
        "settings_mirrors" | "settings_publish" => replica_mark::is_replica(ctx.backend().as_ref()).await,
        _ => Ok(false),
    }
}

/// `manifest`/`granted` always travel together into [`render_settings_section`]
/// too — this repo's own live branch list and its own permission grants —
/// bundled for the same reason [`Namespaces`] is: one struct slot instead of
/// two more positional params clippy's `too_many_arguments` would flag.
pub(crate) struct RepoState<'a> {
    pub manifest: &'a Manifest,
    pub granted: &'a gitquarry_wire::PartialListing<(User, Permission)>,
    /// See `required_reviewers::fetch_reviewers_without_grant`.
    pub reviewers_without_grant: &'a std::collections::BTreeSet<String>,
    /// Each mirror with its current etag — the edit form's CAS guard, see
    /// `mirrors::render_mirror_form`.
    pub mirrors: &'a [(gitquarry_mirror_external::access::ExternalMirror, String)],
    /// `gitquarry_mirror_external::domain::unfinished_deletions`.
    pub unfinished_mirror_deletions: &'a std::collections::BTreeSet<String>,
    /// Track B: every mirror's linked MRs, keyed by mirror id — see
    /// `mirrors::fetch_mr_links_by_mirror`.
    pub mr_links: &'a std::collections::HashMap<String, Vec<gitquarry_mirror_external::access::ExternalPrLink>>,
    /// Every mirror's deletion queue and applied history, keyed by mirror
    /// id — see `mirror_deletions::fetch_deletion_records`.
    pub deletion_records:
        &'a std::collections::HashMap<String, Vec<gitquarry_mirror_external::deletion::PendingDeletion>>,
    /// Every mirror's forced overwrites, keyed by mirror id — see
    /// `mirror_force::fetch_forced_records`.
    pub forced_records: &'a std::collections::HashMap<String, Vec<gitquarry_mirror_external::force::ForcedOverwrite>>,
    /// Every release-syncing mirror's release links, keyed by mirror id --
    /// see `release_status::fetch_release_links`.
    pub release_links:
        &'a std::collections::HashMap<String, Vec<gitquarry_mirror_external::release_link::ExternalReleaseLink>>,
    /// The repo's release trash, newest records included: it belongs to the
    /// repo, not to a mirror, but is the mirrors' release deletions that fill it.
    pub release_trash: &'a [gitquarry_core::storage::remote::TrashEntry],
    /// Each publish mirror with its etag, the edit form's CAS guard.
    pub publish_mirrors: &'a publish_mirrors::ListedPublishMirrors,
    /// See [`mirrors_on_replica`].
    pub on_replica: bool,
    pub webhooks: &'a [gitquarry_core::webhooks::Webhook],
    /// Set on a webhook's deliveries page, which the webhooks section then
    /// shows instead of its list.
    pub webhook_deliveries: Option<&'a DeliveryLog>,
}

/// `csrf`/`message`/`locale` bundled so [`render_settings_section`] doesn't
/// cross clippy's `too_many_arguments` now that `locale` (needed once its
/// sub-forms became locale-aware) would have been the 8th positional param —
/// same reasoning as [`Namespaces`]/[`RepoState`] and `groups::PageChrome`.
pub(crate) struct PageChrome<'a> {
    pub csrf: &'a str,
    pub(crate) message: Option<Flash<'a>>,
    /// The preview a `preview_publish_mirror` click just computed, shown in
    /// that one response only: it is never stored.
    pub(crate) publish_preview: Option<&'a publish_mirrors::ShownPreview>,
    /// The difference a `view_mirror_diff` click just computed, shown in that
    /// one response only, like `publish_preview`.
    pub(crate) mirror_diff: Option<&'a mirror_diff::ShownDiff>,
    /// The forced-sync preview a `preview_mirror_force` click just computed,
    /// shown in that one response only, like `mirror_diff`.
    pub(crate) mirror_force: Option<&'a mirror_force::ShownForce>,
    /// The confirmation a refused `delete_mirror` asks for, shown in that one
    /// response only, like `mirror_force`.
    pub(crate) mirror_delete: Option<&'a mirrors::ShownMirrorDelete>,
    /// The secret an `add_webhook` or `rotate_webhook_secret` just
    /// generated, shown in that one response only and never again.
    pub(crate) webhook_secret: Option<&'a webhooks::ShownSecret>,
    /// `Some(&form)` only when the just-submitted action was rejected or
    /// hit a CAS conflict — lets whichever single sub-form actually failed
    /// re-render the user's own typed values instead of the stale stored
    /// ones. See [`handler_repo_conf_post`]'s own comment on why this can't
    /// just always be `Some`.
    pub retry: Option<&'a RepoConfForm>,
    pub locale: gitquarry_i18n::Locale,
}

/// Which of [`settings_sections`]' ids owns a given `RepoConfForm::action` —
/// [`handler_repo_conf_post`] uses this to know which single section to
/// re-render after a save, same job `RepoConfForm`'s own doc comment
/// describes for `action` itself, just inverted (action → owning page
/// instead of page → accepted actions). Falls back to `"settings"` (general)
/// for `""`/anything unrecognized, matching [`render_settings_section`]'s own
/// fallback arm.
fn section_for_action(action: &str) -> &'static str {
    match action {
        "set_default_branch" => "settings_default_branch",
        "set_protected_branches" => "settings_protected_branches",
        "set_protected_tags" => "settings_protected_tags",
        "set_require_signed_commits" => "settings_signed_commits",
        "set_topics" => "settings_topics",
        "set_required_reviewers" | "set_close_issues_on" => "settings_reviewers",
        "set_labels" => "settings_labels",
        "set_workflow_states" => "settings_workflow",
        "set_issue_priorities" | "set_issue_kinds" => "settings_issue_fields",
        "set_lfs_max_blob_size" => "settings_lfs",
        "set_perm" => "settings_permissions",
        "add_mirror"
        | "edit_mirror"
        | "delete_mirror"
        | "sync_mirror_now"
        | "approve_deletions"
        | "discard_deletions"
        | "restore_deletion"
        | "preview_deletions"
        | "view_mirror_diff"
        | "preview_mirror_force"
        | "apply_mirror_force"
        | "restore_mirror_force"
        | "restore_release_trash"
        | "purge_release_trash" => "settings_mirrors",
        "add_publish_mirror"
        | "edit_publish_mirror"
        | "delete_publish_mirror"
        | "preview_publish_mirror"
        | "publish_mirror_now" => "settings_publish",
        "add_webhook" | "edit_webhook" | "rotate_webhook_secret" | "delete_webhook" | "redeliver_webhook" => {
            "settings_webhooks"
        }
        "move_repo" => "settings_move",
        "delete_repo" | "purge_repo" => "settings_danger_zone",
        _ => "settings",
    }
}

/// Section ids/hrefs/labels for [`render_settings_section`]'s own sidebar —
/// same "id, href, label" shape [`super::account_sections`] uses for the
/// account settings sidebar (this one's `.settings-sidebar`/
/// `.settings-layout` too — same CSS, a second instance). Used to render as
/// `project_subnav`'s horizontal tab row instead, which read fine for
/// account settings' 6 entries but wrapped badly (or forced `table.tabs`'s
/// own horizontal scroll) at this page's 17.
/// `"settings"`, not `"settings_general"`: it's also `header_bar`'s
/// top-level "Settings" tab target, so a bare `?view=settings` link (the
/// tab itself, [`handler_repo_conf_post`]'s `restore_repo` redirect) lands
/// on a real section instead of a dead end that'd need its own
/// default-redirect.
fn settings_sections(repo_name: &str, locale: gitquarry_i18n::Locale) -> [(&'static str, String, String); 17] {
    use gitquarry_i18n::web::repo_settings as t;
    let link = |view: &str| repo_link(repo_name, view, "").to_string();
    [
        ("settings", link("settings"), t::repo_conf_heading(locale)),
        (
            "settings_default_branch",
            link("settings_default_branch"),
            t::default_branch_heading(locale),
        ),
        (
            "settings_protected_branches",
            link("settings_protected_branches"),
            t::protected_branches_heading(locale),
        ),
        (
            "settings_protected_tags",
            link("settings_protected_tags"),
            t::protected_tags_heading(locale),
        ),
        (
            "settings_signed_commits",
            link("settings_signed_commits"),
            t::require_signed_commits_heading(locale),
        ),
        ("settings_topics", link("settings_topics"), t::topics_heading(locale)),
        (
            "settings_reviewers",
            link("settings_reviewers"),
            t::required_reviewers_heading(locale),
        ),
        ("settings_labels", link("settings_labels"), t::labels_heading(locale)),
        (
            "settings_workflow",
            link("settings_workflow"),
            t::workflow_heading(locale),
        ),
        (
            "settings_issue_fields",
            link("settings_issue_fields"),
            t::issue_fields_heading(locale),
        ),
        ("settings_lfs", link("settings_lfs"), t::lfs_limit_heading(locale)),
        (
            "settings_permissions",
            link("settings_permissions"),
            t::permissions_heading(locale),
        ),
        ("settings_mirrors", link("settings_mirrors"), t::mirrors_heading(locale)),
        (
            "settings_publish",
            link("settings_publish"),
            gitquarry_i18n::web::publish_mirrors::heading(locale),
        ),
        (
            "settings_webhooks",
            link("settings_webhooks"),
            gitquarry_i18n::web::webhooks::heading(locale),
        ),
        ("settings_move", link("settings_move"), t::move_repo_heading(locale)),
        (
            "settings_danger_zone",
            link("settings_danger_zone"),
            t::delete_repo_label(locale),
        ),
    ]
}

/// `section` is one of [`settings_sections`]'s ids — everything else this
/// page's data (`?view=`-dispatched on the GET side, [`section_for_action`]
/// -dispatched after a POST) is still fetched unconditionally by both
/// callers, same as before this split, when one call here rendered all 13
/// sections at once: splitting *what's shown* from *what's fetched* would
/// trade a bigger diff across both call sites for a per-tab fetch saving
/// neither caller asked for. Only the assembly changed — a sidebar row per
/// [`settings_sections`] entry plus exactly one sub-form's markup instead
/// of all 13 stacked.
///
/// The whole thing (sidebar, flash, and the one active section) is wrapped
/// in `#repo-settings-body` — every sub-form under `repo_settings/` other
/// than the mirrors/permissions sections (which have their own narrower
/// `#mirrors-section`/`#perm-grid` targets) is `data-async
/// data-async-target="#repo-settings-body"`, so a save re-renders in
/// place instead of leaving the browser's "confirm resubmission" dialog
/// for a later F5.
pub(crate) fn render_settings_section(
    section: &str,
    repo_name: &str,
    config: &RepoConfig,
    current_owner: &str,
    namespaces: Namespaces<'_>,
    state: RepoState<'_>,
    chrome: PageChrome<'_>,
) -> Markup {
    let Namespaces { move_targets } = namespaces;
    let RepoState {
        manifest,
        granted,
        reviewers_without_grant,
        mirrors,
        unfinished_mirror_deletions,
        mr_links,
        deletion_records,
        forced_records,
        release_links,
        release_trash,
        publish_mirrors,
        on_replica,
        webhooks: webhooks_list,
        webhook_deliveries,
    } = state;
    let PageChrome {
        csrf,
        message,
        publish_preview,
        mirror_diff,
        mirror_force,
        mirror_delete,
        webhook_secret,
        retry,
        locale,
    } = chrome;
    // Scopes `retry` (only ever the one action that just failed, if any)
    // down to the single sub-form it actually belongs to — every other
    // sub-form gets `None` and falls back to its own stored value, same as
    // a plain page load.
    let retry_for = |action: &str| retry.filter(|f| f.action == action);
    let sections = settings_sections(repo_name, locale);
    let tabs: Vec<(&str, String, String)> = sections
        .iter()
        .map(|(id, href, label)| (*id, href.clone(), label.clone()))
        .collect();
    // Normalized once, up front, rather than matched separately by the
    // sub-nav below and the `content` dispatch further down: an
    // unrecognized `section` (a stale bookmark, a typo'd `?view=`) falls
    // back to general content either way (`content`'s own `_` arm), so the
    // sub-nav needs the same fallback id to highlight the tab that actually
    // matches what's showing — highlighting nothing while general's content
    // renders anyway would be its own small "which tab am I on" bug.
    let active = sections
        .iter()
        .find(|(id, _, _)| *id == section)
        .map_or("settings", |(id, _, _)| id);
    let content = match active {
        "settings_default_branch" => default_branch::render_default_branch_form(
            repo_name,
            manifest,
            csrf,
            retry_for("set_default_branch"),
            locale,
        ),
        "settings_protected_branches" => protected_branches::render_protected_branches_form(
            repo_name,
            config,
            manifest,
            csrf,
            retry_for("set_protected_branches"),
            locale,
        ),
        "settings_protected_tags" => protected_tags::render_protected_tags_form(
            repo_name,
            config,
            manifest,
            csrf,
            retry_for("set_protected_tags"),
            locale,
        ),
        "settings_signed_commits" => require_signed_commits::render_require_signed_commits_form(
            repo_name,
            config,
            manifest,
            csrf,
            retry_for("set_require_signed_commits"),
            locale,
        ),
        "settings_topics" => topics::render_topics_form(repo_name, config, csrf, retry_for("set_topics"), locale),
        "settings_reviewers" => html! {
            (required_reviewers::render_required_reviewers_form(
                repo_name,
                config,
                reviewers_without_grant,
                csrf,
                retry_for("set_required_reviewers"),
                locale,
            ))
            (close_issues::render_close_issues_form(repo_name, config, csrf, retry_for("set_close_issues_on"), locale))
        },
        "settings_labels" => labels::render_labels_form(repo_name, config, csrf, retry_for("set_labels"), locale),
        "settings_workflow" => {
            workflow::render_workflow_form(repo_name, config, csrf, retry_for("set_workflow_states"), locale)
        }
        "settings_issue_fields" => issue_fields::render_issue_fields_form(repo_name, config, csrf, retry, locale),
        "settings_lfs" => {
            lfs_limit::render_lfs_limit_form(repo_name, config, csrf, retry_for("set_lfs_max_blob_size"), locale)
        }
        "settings_permissions" => crate::webui::settings_section(
            &gitquarry_i18n::web::repo_settings::permissions_heading(locale),
            None,
            html! {
                (super::repo::components::unreadable_notice(
                    granted.unreadable,
                    gitquarry_i18n::web::repo_settings::unreadable_grants_warning,
                    locale,
                ))
                (permissions::render_perm_grid(repo_name, &granted.items, csrf, locale))
            },
        ),
        "settings_mirrors" => html! {
            @if let Some(shown) = mirror_force {
                (mirror_force::render_panel(repo_name, shown, csrf, locale))
            }
            @if let Some(shown) = mirror_diff {
                (mirror_diff::render_panel(repo_name, shown, csrf, locale))
            }
            (mirrors::render_mirrors_section(
                repo_name,
                mirrors,
                unfinished_mirror_deletions,
                mirrors::MirrorRows { mr_links, deletion_records, forced_records, release_links },
                mirror_delete,
                csrf,
                locale,
            ))
            (release_trash::render_release_trash(repo_name, release_trash, csrf, locale))
        },
        "settings_publish" => publish_mirrors::render_publish_mirrors_section(
            repo_name,
            publish_mirrors,
            publish_preview,
            retry,
            csrf,
            locale,
        ),
        "settings_webhooks" => webhooks::render_webhooks_section(
            repo_name,
            webhooks_list,
            webhook_deliveries,
            webhook_secret,
            retry,
            csrf,
            locale,
        ),
        "settings_move" => {
            move_repo::render_move_repo_form(repo_name, move_targets, csrf, retry_for("move_repo"), locale)
        }
        "settings_danger_zone" => danger_zone::render_delete_repo_form(
            repo_name,
            config.deleted_at,
            csrf,
            retry_for("delete_repo"),
            retry_for("purge_repo"),
            locale,
        ),
        // "settings" (general) falls in here too, alongside any unrecognized
        // `?view=` value — same "unknown view, show the first tab" fallback
        // every other repo view already has via `handler_repo`'s own
        // `view.get("view").map_or("about", ...)`.
        _ => general::render_repo_conf_form(repo_name, config, current_owner, csrf, None, retry_for(""), locale),
    };
    html! {
      div id="repo-settings-body" {
        // Vertical sidebar instead of `project_subnav`'s horizontal tab
        // row — same `.settings-layout`/`.settings-sidebar`/
        // `.settings-content` `account_settings_page` already uses for its
        // own 6-section nav, reused as-is rather than a new look: 14
        // sections is too many for one horizontal row on anything but a
        // wide viewport without either wrapping badly or forcing
        // `table.tabs`'s own horizontal scroll just to reach "delete repo".
        div class="settings-layout" {
            nav class="settings-sidebar" aria-label=(gitquarry_i18n::web::chrome::repo_settings_sidebar_nav_label(locale)) {
                ul {
                    @for (id, href, label) in &tabs {
                        li {
                            a class=[(active == *id).then_some("active")] aria-current=[(active == *id).then_some("page")] href=(href) { (label) }
                        }
                    }
                }
            }
            div class="settings-content" {
                (PreEscaped(render_flash(message, locale)))
                @if on_replica {
                    div class="flash flash-warn" role="status" {
                        (gitquarry_i18n::web::repo_settings::mirrors_on_replica(locale))
                    }
                }
                (content)
            }
        }
      }
    }
}
