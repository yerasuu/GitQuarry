//! `POST` of the settings forms: dispatches each `action` to the module that saves it.

use super::authority::{Authority, hidden_by_deletion, require_repo_authority};
use super::move_repo::MoveTargets;
use super::required_reviewers::fetch_reviewers_without_grant;
use super::section::{OpenSections, mirrors_on_replica, render_settings_section, section_for_action};
use super::{FlashOutcome, FormChrome, Namespaces, PageChrome, RepoConfForm, RepoState, section_url};
use crate::auth::web::{login, reauth};
use crate::webui::bootstrap;
use crate::webui::guards::{Tier, While, guarded_while};
use crate::webui::repo::{Opened, Purpose, open_repo};
use crate::webui::repo_link;
use crate::webui::{
    AppError, Flash, State_, csrf_field, effective_density, effective_locale, effective_theme, layout,
    owner_is_linkable, render_repo_action_buttons, require_csrf, tracker_ui_active, url_encode,
};
use axum::extract::{Form, Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::domain::issue_fields::IssueField;
use gitquarry_core::domain::repo_lookup::NamedRepo;
use gitquarry_core::validate;

/// Who may still send `form`, and to a repo in what state, as what it changes is
/// written; `None` for an action that only shows something or starts a run. A
/// sync of a mirror writes refs as well, but on the server's own account: the
/// next sweep would do the same.
fn written_by(form: &RepoConfForm) -> Option<(Tier, While)> {
    let lasting = match form.action.as_str() {
        "view_mirror_diff"
        | "preview_mirror_force"
        | "preview_deletions"
        | "preview_publish_mirror"
        | "sync_mirror_now"
        | "publish_mirror_now" => return None,
        "set_default_branch"
        | "restore_deletion"
        | "apply_mirror_force"
        | "restore_mirror_force"
        | "restore_release_trash"
        | "approve_deletions" => While::Writable,
        "restore_repo" | "purge_repo" => While::Stored,
        _ => While::Kept,
    };
    let tier = match Authority::needed_by(form) {
        Authority::Settings => Tier::Settings,
        Authority::Ownership => Tier::Ownership,
        Authority::Instance => Tier::Instance,
    };
    Some((tier, lasting))
}

/// The settings that are a field of the repo's config, and nothing else is
/// written before it.
async fn save_config(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    me: Option<&User>,
    locale: gitquarry_i18n::Locale,
) -> Result<FlashOutcome, AppError> {
    let actor = me.map_or("", |me| me.username.as_str());
    match form.action.as_str() {
        "set_protected_branches" => {
            super::protected_branches::save_protected_branches(ctx, resolved, name, form, actor, locale).await
        }
        "set_protected_tags" => {
            super::protected_tags::save_protected_tags(ctx, resolved, name, form, actor, locale).await
        }
        "set_require_signed_commits" => {
            super::require_signed_commits::save_require_signed_commits(ctx, resolved, name, form, actor, locale).await
        }
        "set_topics" => super::topics::save_topics(ctx, resolved, name, form, actor, locale).await,
        "set_required_reviewers" => {
            super::required_reviewers::save_required_reviewers(ctx, resolved, name, form, actor, locale).await
        }
        "set_close_issues_on" => {
            super::close_issues::save_close_issues_on(ctx, resolved, name, form, actor, locale).await
        }
        "set_labels" => super::labels::save_labels(ctx, resolved, name, form, actor, locale).await,
        "set_workflow_states" => super::workflow::save_workflow(ctx, resolved, name, form, me, locale).await,
        "set_issue_priorities" => {
            super::issue_fields::save_issue_field(ctx, resolved, name, form, me, IssueField::Priority, locale).await
        }
        "set_issue_kinds" => {
            super::issue_fields::save_issue_field(ctx, resolved, name, form, me, IssueField::Kind, locale).await
        }
        "set_lfs_max_blob_size" => {
            super::lfs_limit::save_lfs_max_blob_size(ctx, resolved, name, form, actor, locale).await
        }
        other => Ok(FlashOutcome::Invalid(gitquarry_i18n::shared::unknown_action(
            locale, other,
        ))),
    }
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
    let is_operator = me.is_none() && bootstrap::holds_grant(&ctx, &headers);
    let needed = Authority::needed_by(&form);
    // Told by the session alone, whatever the repo is.
    if me.is_none()
        && !is_operator
        && let Some(resp) = require_repo_authority(&ctx, &headers, &name, needed).await?
    {
        return Ok(resp);
    }
    let not_found = || {
        AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &name)
        ))
    };
    // Before the authority, whose refusal would take longer for a repo that exists.
    let Opened::Repo(repo) = open_repo(&ctx, &headers, &name, Purpose::Settings).await? else {
        return Err(not_found());
    };
    if let Some(resp) = require_repo_authority(&ctx, &headers, &name, needed).await? {
        return Ok(resp);
    }
    let NamedRepo { resolved, config, .. } = *repo;
    let resolved = match (&me, written_by(&form)) {
        (Some(me), Some((tier, lasting))) => guarded_while(&ctx, &headers, me, resolved, tier, lasting),
        _ => resolved,
    };
    let guard = resolved.remote.write_guard();
    let refused_by_deletion =
        config.deleted_at.is_some() && !matches!(form.action.as_str(), "restore_repo" | "purge_repo");
    if refused_by_deletion && hidden_by_deletion(&config, me.as_ref()) {
        return Err(not_found());
    }
    // A repo can't go to an account that can't be read.
    let users = access::list_all_users(&ctx.backend(), &ctx.cipher).await?.items;
    let group_names = access::list_group_names(ctx.backend().as_ref()).await?;
    let move_targets = MoveTargets::for_actor(&ctx, me.as_ref(), (&name, &resolved.uid), &users, &group_names).await?;
    let actor = me.as_ref().map_or("", |u| u.username.as_str());
    let is_admin = me.as_ref().is_none_or(|u| u.is_admin);

    let mut shown_preview = None;
    let mut shown_diff = None;
    let mut shown_force = None;
    let mut shown_delete = None;
    let mut shown_secret = None;
    let outcome = match form.action.as_str() {
        _ if refused_by_deletion => FlashOutcome::Invalid(gitquarry_i18n::shared::repo::repo_is_deleted(locale, &name)),
        "delete_repo" => {
            match super::danger_zone::delete_repo(&ctx, &headers, &resolved, &name, &form, actor, locale).await? {
                Err(refused) => refused,
                Ok(()) => return Ok(Redirect::to("/").into_response()),
            }
        }
        "purge_repo" => {
            match super::danger_zone::purge_repo(&ctx, &headers, &resolved, &name, &form, actor, locale).await? {
                Err(refused) => refused,
                Ok(()) => return Ok(Redirect::to("/").into_response()),
            }
        }
        "restore_repo" => {
            match super::danger_zone::restore_repo(&ctx, &headers, &resolved, &name, &form, actor, locale).await? {
                Err(refused) => refused,
                Ok(()) => {
                    // To an owner its settings open on the form that deletes it.
                    let page = if is_admin { "settings" } else { "about" };
                    return Ok(Redirect::to(&repo_link(&name, page, "").to_string()).into_response());
                }
            }
        }
        "move_repo" => {
            match super::move_repo::move_repo(&ctx, &headers, me.as_ref(), &resolved, &name, &form, locale).await? {
                Err(msg) => FlashOutcome::Invalid(msg),
                Ok(new_name) => return Ok(Redirect::to(&format!("/{}", url_encode(&new_name))).into_response()),
            }
        }
        "set_perm" => {
            super::permissions::save_perm(&ctx, &headers, &resolved, &name, &form, me.as_ref(), locale).await?
        }
        "set_default_branch" => {
            crate::webui::repo::require_unarchived(&config, locale)?;
            super::default_branch::save_default_branch(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "set_protected_branches"
        | "set_protected_tags"
        | "set_require_signed_commits"
        | "set_topics"
        | "set_required_reviewers"
        | "set_close_issues_on"
        | "set_labels"
        | "set_workflow_states"
        | "set_issue_priorities"
        | "set_issue_kinds"
        | "set_lfs_max_blob_size" => {
            let save = save_config(&ctx, &resolved, &name, &form, me.as_ref(), locale);
            ctx.while_allowed(guard, save).await??
        }
        "add_mirror" | "edit_mirror" | "sync_mirror_now" => {
            super::mirrors::save_mirror(&ctx, &headers, &resolved, &name, &form, actor, locale).await?
        }
        "delete_mirror" => {
            let delete = super::mirrors::delete_mirror(&ctx, &resolved, &name, &form, actor, locale);
            let (outcome, confirm) = ctx.while_allowed(guard, delete).await??;
            shown_delete = confirm;
            outcome
        }
        "approve_deletions" | "discard_deletions" => {
            let decide = super::mirror_deletions::save_deletions(&ctx, &resolved, &name, &form, actor, locale);
            ctx.while_allowed(guard, decide).await??
        }
        "restore_deletion" | "preview_deletions" => {
            super::mirror_deletions::save_deletions(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "restore_release_trash" | "purge_release_trash" => {
            super::release_trash::save_release_trash(&ctx, &resolved, &name, &form, actor, locale).await?
        }
        "view_mirror_diff" => {
            let (outcome, diff) = super::mirror_diff::view_diff(&ctx, &resolved, &form, locale).await?;
            shown_diff = diff;
            outcome
        }
        "preview_mirror_force" | "apply_mirror_force" | "restore_mirror_force" => {
            let (outcome, force) =
                super::mirror_force::save_force(&ctx, &headers, &resolved, &form, actor, locale).await?;
            shown_force = force;
            outcome
        }
        "add_publish_mirror"
        | "edit_publish_mirror"
        | "delete_publish_mirror"
        | "preview_publish_mirror"
        | "publish_mirror_now" => {
            let (outcome, preview) =
                super::publish_mirrors::save_publish_mirror(&ctx, &headers, &resolved, &name, &form, actor, locale)
                    .await?;
            shown_preview = preview;
            outcome
        }
        "add_webhook" | "edit_webhook" | "rotate_webhook_secret" | "delete_webhook" => {
            let (outcome, secret) =
                super::webhooks::save_webhook(&ctx, &headers, &resolved, &name, &form, actor, locale).await?;
            shown_secret = secret;
            outcome
        }
        "redeliver_webhook" => {
            super::webhooks::redeliver(&ctx, &headers, &resolved, &name, &form, actor, locale).await?
        }
        _ => super::general::save_conf(&ctx, &headers, &resolved, &name, &form, actor, locale).await?,
    };
    let is_async = headers.contains_key(crate::webui::ASYNC_HEADER);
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
    let mr_links_by_mirror = super::mirrors::fetch_mr_links_by_mirror(&ctx, &resolved.uid, &mirrors_list).await?;
    let deletion_records = super::mirror_deletions::fetch_deletion_records(&ctx, &resolved.uid, &mirrors_list).await?;
    let forced_records = super::mirror_force::fetch_forced_records(&ctx, &resolved.uid, &mirrors_list).await?;
    let release_links = super::release_status::fetch_release_links(&ctx, &resolved.uid, &mirrors_list).await?;
    let release_trash = super::release_trash::fetch_release_trash(&resolved).await?;
    let publish_mirrors_list = super::publish_mirrors::list_publish_mirrors(&ctx, &resolved.uid).await?;
    let on_replica = mirrors_on_replica(&ctx, section_for_action(&form.action)).await?;
    let webhooks_list = gitquarry_core::domain::webhook::list(&ctx, &resolved.uid).await?;
    let delivery_log = if form.action == "redeliver_webhook" {
        super::webhooks::fetch_delivery_log(&ctx, &resolved.uid, &form.webhook_id).await?
    } else {
        None
    };
    let open = OpenSections::to(&ctx, me.as_ref(), &name, &config).await?;
    let page = section_url(&name, section_for_action(&form.action), delivery_log.as_ref());
    let confirm = reauth::Control::for_access_change(&ctx, &headers, page).await;
    // Async (`data-async-target="#mirrors-section"`, see `crate::webui::ASYNC_HEADER`'s
    // own doc comment): `sync_mirror_now`/`delete_mirror` only ever change
    // this one section, and everything `render_mirrors_section` needs is
    // already fetched above regardless of which action fired -- no extra
    // query for this path.
    if is_async && matches!(form.action.as_str(), "sync_mirror_now" | "delete_mirror") {
        return Ok(axum::response::Html(
            super::mirrors::render_mirrors_section(
                &name,
                &mirrors_list,
                &unfinished_deletions,
                super::mirrors::MirrorRows {
                    archived: config.archived,
                    mr_links: &mr_links_by_mirror,
                    deletion_records: &deletion_records,
                    forced_records: &forced_records,
                    release_links: &release_links,
                },
                shown_delete.as_ref(),
                None,
                FormChrome {
                    csrf: &csrf_field(&headers),
                    confirm: &confirm,
                    locale,
                },
            )
            .into_string(),
        )
        .into_response());
    }
    // Async (`data-async-target="#perm-grid"`, see `crate::webui::ASYNC_HEADER`'s
    // own doc comment): `set_perm` (row save or the add-access form) only
    // ever changes this one grid, and `granted` is already fetched above
    // regardless of which action fired.
    if is_async && form.action == "set_perm" {
        return Ok(axum::response::Html(
            super::permissions::render_perm_grid_fragment(
                &name,
                &granted.items,
                &csrf_field(&headers),
                &confirm,
                None,
                locale,
            )
            .into_string(),
        )
        .into_response());
    }
    let header_extras = crate::webui::HeaderExtras {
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
    };
    // Async, every other action (general/topics/labels/protected-branches/
    // protected-tags/signed-commits/reviewers/lfs-limit/move/danger-zone's
    // own name-mismatch retry — everything not already handled by the two
    // narrower targets above): `render_settings_section` re-renders the
    // one active section, wrapped in `#repo-settings-body` (see that fn's
    // own doc comment) so `data-async-target="#repo-settings-body"` has
    // something to swap. The general form changes what the title bar shows
    // too, so its answer carries that bar for `data-async-extra-target`.
    if is_async {
        let section = section_for_action(&form.action);
        let title_bar =
            (section == "settings").then(|| crate::webui::repo_title_bar(&name, "", "settings", &header_extras));
        let body = render_settings_section(
            section,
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
                confirm: &confirm,
                may_purge: is_admin,
                open,
                retry: retry_form,
                locale,
            },
        );
        return Ok(one_time(
            shown_secret.is_some(),
            axum::response::Html(
                maud::html! { (body) @if let Some(title_bar) = title_bar { (title_bar) } }.into_string(),
            ),
        ));
    }
    let density = effective_density(&ctx, &headers).await;
    let header = crate::webui::header_bar(&name, "", "settings", header_extras);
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
            confirm: &confirm,
            may_purge: is_admin,
            open,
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
