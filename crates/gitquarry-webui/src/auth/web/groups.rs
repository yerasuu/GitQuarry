//! `/_groups`: manage groups — shared namespaces (`<group>/<repo>`,
//! mutually exclusive with usernames — see
//! [`gitquarry_core::auth::access::reserve_namespace`]) whose members each
//! hold one [`Permission`] tier across every repo in the group, GitLab-
//! shaped: no per-repo entry, no intermediate team object (see
//! `gitquarry_core::auth::access`'s `effective_permission_for`).
//!
//! Unlike [`super::users`] (strictly admin-only), this page is reachable by
//! anyone logged in — what they see is filtered to groups they actually
//! belong to: global admins see every group, everyone else sees only the
//! groups they're a member of (or nothing, if none). Editing a group's
//! members needs the `Owner` tier in it (`access::can_manage_group`), so a
//! `Developer` member sees their group listed read-only. Creating/deleting
//! a group outright stays admin-only — reserving or freeing a whole
//! namespace is an operator decision — but a *subgroup* only extends a path
//! its parent already owns, so anyone who may manage that parent may create
//! one under it.
//!
//! Giving somebody a role is confirmed by whoever does it, and so is taking it
//! away, which may leave them with a higher default permission. Deleting a
//! group, which nothing takes back, is confirmed too ([`super::reauth`]).

use super::{login, reauth};
use crate::webui::PreEscaped;
use crate::webui::guards::session_guard;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::{
    AppError, Flash, State_, admin_header, csrf_field, effective_locale, federation_ui_active, layout_for_viewer,
    non_empty, render_flash, require_csrf, url_encode,
};
use axum::extract::{Form, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::group_lookup;
use gitquarry_core::auth::entities::{Group, Permission, User};
use gitquarry_core::storage::remote::{AccessLost, WriteGuard};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, settings};
use gitquarry_core::unwritten::Unwritten;
use gitquarry_core::validate::validate_repo_description;
use maud::{Html, html};
use std::collections::HashMap;
use std::sync::Arc;

const GROUPS_URL: &str = "/_groups";

fn login_redirect() -> Response {
    Redirect::to(&format!("/_login?return_to={}", url_encode(GROUPS_URL))).into_response()
}

pub(crate) async fn handler_groups_get(
    State(ctx): State_,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let Some(me) = login::current_user(&ctx, &headers).await else {
        return Ok(login_redirect());
    };
    let listed = domain::group::visible_groups(&ctx, &me).await?;
    let (mut groups, unreadable_groups) = (listed.items, listed.unreadable);
    let q = params.get("q").cloned().unwrap_or_default();
    let q_lower = q.to_ascii_lowercase();
    groups.retain(|g| q.is_empty() || g.name.to_ascii_lowercase().contains(&q_lower));
    let (names, unreadable_users) = uid_to_username_map(&ctx.backend(), &ctx.cipher).await?;
    let topnav = login::topnav(&ctx, &headers).await;
    let locale = effective_locale(&ctx, &headers).await;
    let body = render_groups_page(
        &me.uid,
        me.is_admin,
        &groups,
        &names,
        &q,
        PageChrome {
            forms: Forms {
                csrf: &csrf_field(&headers),
                confirm: &reauth::Control::of(&ctx, &headers, &me, GROUPS_URL).await,
                typed: None,
                nameless_deleted: unreadable_users == 0,
                locale,
            },
            message: None,
            unreadable_groups,
            unreadable_users,
        },
    )
    .into_string();
    Ok(axum::response::Html(
        layout_for_viewer(
            &ctx,
            &headers,
            "groups",
            &admin_header("groups", federation_ui_active(&ctx), locale),
            &body,
            &topnav,
            locale,
        )
        .await,
    )
    .into_response())
}

/// Every user's `uid -> username`, for rendering [`Group::members`]
/// (uid-keyed) as clickable names instead of raw hex. Full `list_all_users`
/// fan-out, same cost this page already accepts elsewhere
/// (`can_manage_group_for`'s per-action fetch) — `/_groups` is not a
/// hot/high-traffic path, and this mirrors `repo_settings::render_perm_grid`
/// being handed the whole user list for the same reason. Also how many users
/// couldn't be read: the page would call those members deleted.
async fn uid_to_username_map(
    backend: &std::sync::Arc<dyn gitquarry_core::storage::Backend>,
    cipher: &std::sync::Arc<gitquarry_core::crypto::Cipher>,
) -> Result<(HashMap<Uid, String>, usize), AppError> {
    let users = access::list_all_users(backend, cipher).await?;
    let names = users.items.into_iter().map(|u| (u.uid, u.username)).collect();
    Ok((names, users.unreadable))
}

#[derive(serde::Deserialize)]
pub(crate) struct GroupsForm {
    /// Wire name `group_action`, not `action`: `delete_group`/
    /// `remove_member` are `data-async` -- `HTMLFormElement` is
    /// `[OverrideBuiltins]`, so a control literally named `action` shadows
    /// the form's own `.action` IDL property, and `style/app.js`'s
    /// `fetchFragment(form.action, ...)` got the `<input>` element instead
    /// of the URL, 404-ing. Every form on this page shares this one
    /// struct/field, so the rename applies even to the plain ones too.
    #[serde(rename = "group_action")]
    action: String,
    #[serde(default)]
    csrf: String,
    /// The group's name — every action names one.
    #[serde(default)]
    name: String,
    /// For `set_member`/`remove_member`.
    #[serde(default)]
    username: String,
    /// For `remove_member`, in place of `username`: the entry a deleted user
    /// left in the group, which no name leads to any more.
    #[serde(default)]
    member_uid: String,
    /// One of the five `Permission` tier names — only read by `set_member`,
    /// which both adds a new member and changes an existing one's tier.
    #[serde(default)]
    perm: String,
    /// Read by `add_group` (initial value) and `set_description` (the only
    /// way to change it afterward).
    #[serde(default)]
    description: String,
    /// Only read by `add_group`: the full path of an existing group to nest
    /// the new one under, or empty for a top-level group. A `<select>` in the
    /// rendered form, never trusted as-is — `apply_groups_action` re-checks
    /// that the submitter may manage whatever it names.
    #[serde(default)]
    parent: String,
    /// `mirror::gc::parse_size` syntax (e.g. `"5G"`) — only read by
    /// `set_storage_quota`. Empty clears the limit (unlimited).
    #[serde(default)]
    storage_quota: String,
    /// What [`reauth::confirm_credential_change`] checks before `set_member`,
    /// `remove_member` and `delete_group`. The change outlives the session.
    #[serde(default)]
    reauth: String,
}

pub(crate) async fn handler_groups_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<GroupsForm>,
) -> Result<Response, AppError> {
    let Some(me) = login::current_user(&ctx, &headers).await else {
        return Ok(login_redirect());
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let audit_detail = match form.action.as_str() {
        "set_member" => Some(format!("{}: {}", form.username, form.perm)),
        "remove_member" if !form.member_uid.is_empty() => Some(form.member_uid.clone()),
        "remove_member" => Some(form.username.clone()),
        _ => None,
    };

    let action_result = apply_groups_action(&ctx, &headers, &me, &form, locale).await?;
    let is_async = headers.contains_key(crate::webui::ASYNC_HEADER);

    // Async is different from the plain fallback below: every form on this
    // page targets `#groups-list` (see `render_groups_list`'s own doc
    // comment), which never contains a flash banner
    // (`render_groups_page`'s own shell has it, above the list) — a
    // page-level fragment swapped into it would corrupt the DOM (`style/
    // app.js`'s `target.replaceWith` taking the whole `<html>` as the
    // replacement). A rejected action goes through `AppError` instead on
    // this path: a real non-2xx status, picked up by
    // `extractFlashMessage`/`showErrorToast` the same way any other failed
    // `data-async` request already is — same reasoning
    // `keys::handler_keys_post`'s own doc comment gives for its `fail!`.
    let cas_conflict_msg = gitquarry_i18n::shared::cas_conflict(locale);
    let saved_msg = gitquarry_i18n::shared::saved_to_bucket(locale);
    let invalid_msg;
    let flash = match &action_result {
        Ok(Cas::Ok) => {
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &me.username,
                &format!("group.{}", form.action),
                &form.name,
                audit_detail,
            )
            .await;
            Flash::Ok(&saved_msg)
        }
        Ok(Cas::Conflict) => {
            if is_async {
                return Err(AppError::bad_request(anyhow::anyhow!("{}", cas_conflict_msg)));
            }
            Flash::Err(&cas_conflict_msg)
        }
        Err(msg) => {
            if is_async {
                return Err(AppError::bad_request(anyhow::anyhow!("{msg}")));
            }
            invalid_msg = msg.clone();
            Flash::Err(&invalid_msg)
        }
    };
    let listed = domain::group::visible_groups(&ctx, &me).await?;
    let (mut groups, unreadable_groups) = (listed.items, listed.unreadable);
    // A group this same request just created may not show up in the LIST
    // above yet — `create`'s own transaction already returned `Cas::Ok`
    // (the object write landed), but the object-store backend's LIST
    // consistency isn't guaranteed to catch up in the same round trip
    // (varies by provider). Every other action here mutates a group
    // already in `groups`, so this only ever matters for `add_group`:
    // synthesize the row we already know we just wrote instead of trusting
    // the LIST to have it, so the new group never *looks* like creating it
    // silently failed.
    if form.action == "add_group"
        && !groups
            .iter()
            .any(|g| g.name == full_group_path(&form.parent, &form.name))
    {
        groups.push(Group {
            uid: Uid::new(),
            name: full_group_path(&form.parent, &form.name),
            description: non_empty(form.description.clone()),
            members: std::collections::BTreeMap::from([(me.uid.clone(), Permission::Owner)]),
            parent: None,
            storage_quota_bytes: None,
            legacy_owners: std::collections::BTreeSet::new(),
            legacy_teams: Vec::new(),
        });
        groups.sort_by(|a, b| a.name.cmp(&b.name));
    }
    let (names, unreadable_users) = uid_to_username_map(&ctx.backend(), &ctx.cipher).await?;
    let csrf = csrf_field(&headers);
    let confirm = reauth::Control::of(&ctx, &headers, &me, GROUPS_URL).await;
    let forms = Forms {
        csrf: &csrf,
        confirm: &confirm,
        typed: (!matches!(action_result, Ok(Cas::Ok))).then_some(&form),
        nameless_deleted: unreadable_users == 0,
        locale,
    };
    // `action_result` is `Ok` on the async path past this point (both error
    // arms above already returned) — every successful action refreshes the whole
    // `#groups-list` fragment from a fresh fetch rather than trying to
    // patch just the one card/row that changed.
    if is_async {
        return Ok(axum::response::Html(
            render_groups_list(&me.uid, me.is_admin, &groups, &names, forms).into_string(),
        )
        .into_response());
    }
    let topnav = login::topnav(&ctx, &headers).await;
    let body = render_groups_page(
        &me.uid,
        me.is_admin,
        &groups,
        &names,
        "",
        PageChrome {
            forms,
            message: Some(flash),
            unreadable_groups,
            unreadable_users,
        },
    )
    .into_string();
    Ok(axum::response::Html(
        layout_for_viewer(
            &ctx,
            &headers,
            "groups",
            &admin_header("groups", federation_ui_active(&ctx), locale),
            &body,
            &topnav,
            locale,
        )
        .await,
    )
    .into_response())
}

/// One group's worth of read-modify-write, per action — replaces the old
/// single whole-blob CAS: `add_group`/`delete_group` touch only the named
/// group's own object (plus the shared namespace reservation); the rest
/// touch only the one group `form.name` already names.
/// `Ok(Err(msg))` for a rejected action (bad name, unknown group, bad quota
/// string, ...) — the caller folds that into `Flash::Err` and re-renders
/// the groups page instead of losing it to the generic error page.
/// `Err(AppError)` stays reserved for real authorization failures
/// (`forbidden`) and truly exceptional errors (backend/storage via bare
/// `?`) — those two classes are never something a retry on this same page
/// can fix, so they keep the full-page treatment.
async fn apply_groups_action(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: &User,
    form: &GroupsForm,
    locale: gitquarry_i18n::Locale,
) -> Result<Result<Cas, String>, AppError> {
    match form.action.as_str() {
        "add_group" => {
            // A top-level group reserves a brand-new namespace, which stays
            // an operator decision; a subgroup only extends a path its
            // parent already holds, so managing that parent is enough.
            let parent = match non_empty(form.parent.trim().to_string()) {
                Some(parent_name) => {
                    if !manages(ctx, me, &parent_name).await? {
                        return Err(AppError::forbidden(anyhow::anyhow!(
                            "{}",
                            gitquarry_i18n::shared::auth::you_dont_manage_group(locale, &parent_name)
                        )));
                    }
                    match access::get_group(ctx.backend().as_ref(), &ctx.cipher, &parent_name)
                        .await?
                        .0
                    {
                        Some(parent) => Some(parent),
                        None => {
                            return Ok(Err(gitquarry_i18n::shared::auth::group_not_found(locale, &parent_name)));
                        }
                    }
                }
                None => {
                    if !me.is_admin {
                        return Err(AppError::forbidden(anyhow::anyhow!(
                            "{}",
                            gitquarry_i18n::shared::auth::only_admin_creates_groups(locale)
                        )));
                    }
                    None
                }
            };
            let segment = form.name.trim();
            let description = match validate_repo_description(&form.description) {
                Ok(description) => description,
                Err(e) => return Ok(Err(e.to_string())),
            };
            let guard = group_guard(ctx, headers, me, parent.as_ref().map(|parent| parent.name.as_str()));
            let create = domain::group::create(ctx, segment, description, me.uid.clone(), parent.as_ref(), locale);
            let cas = match ctx.while_allowed(Some(&guard), create).await? {
                Ok(cas) => cas,
                Err(e) => return Ok(Err(e.to_string())),
            };
            let path = full_group_path(&form.parent, &form.name);
            if let Some(cas) = cas {
                return Ok(Ok(cas));
            }
            let backend = ctx.backend();
            Ok(Err(
                if !access::namespace_reserved(backend.as_ref(), &ctx.cipher, &path).await?
                    && settings::repos_left_under(backend.as_ref(), &ctx.cipher, &path).await?
                {
                    gitquarry_i18n::shared::auth::repos_left_under_name(locale, &path)
                } else {
                    gitquarry_i18n::shared::auth::name_already_taken(locale, &path)
                },
            ))
        }
        "delete_group" => {
            if !me.is_admin {
                return Err(AppError::forbidden(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::auth::only_admin_deletes_groups(locale)
                )));
            }
            let confirmed = match reauth::confirm_credential_change(ctx, headers, me, &form.reauth, locale).await {
                Ok(confirmed) => confirmed,
                Err(message) => return Ok(Err(message)),
            };
            let guard = group_guard(ctx, headers, me, None);
            let delete = domain::group::delete(ctx, &form.name, locale);
            if let Err(e) = ctx.while_allowed(Some(&guard), delete).await? {
                confirmed.give_back_if(ctx, e.is::<Unwritten>()).await;
                return Ok(Err(e.to_string()));
            }
            Ok(Ok(Cas::Ok))
        }
        // Admin-only, unlike the owner-manageable actions below: a group's
        // own owner shouldn't be able to self-raise the storage allowance
        // an admin set for them, the same reason a user can't set their own
        // quota either (`auth::web::users`'s whole route is admin-only
        // already).
        "set_storage_quota" => {
            if !me.is_admin {
                return Err(AppError::forbidden(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::auth::only_admin_sets_storage_quota(locale)
                )));
            }
            let (group, etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, &form.name).await?;
            let Some(mut group) = group else {
                return Ok(Err(gitquarry_i18n::shared::auth::group_not_found(locale, &form.name)));
            };
            let raw = form.storage_quota.trim();
            let quota_bytes = if raw.is_empty() {
                None
            } else {
                match gitquarry_core::mirror::gc::parse_size(raw) {
                    Ok(bytes) => Some(bytes),
                    Err(e) => return Ok(Err(e.to_string())),
                }
            };
            domain::group::set_storage_quota(&mut group, quota_bytes);
            let guard = group_guard(ctx, headers, me, None);
            let put = async { access::put_group(ctx.backend().as_ref(), &ctx.cipher, &group, etag.as_deref()).await };
            Ok(Ok(ctx.while_allowed(Some(&guard), put).await??))
        }
        "set_description" | "set_member" | "remove_member" => {
            if !manages(ctx, me, &form.name).await? {
                return Err(AppError::forbidden(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::auth::you_dont_manage_group(locale, &form.name)
                )));
            }
            let (group, etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, &form.name).await?;
            let Some(mut group) = group else {
                return Ok(Err(gitquarry_i18n::shared::auth::group_not_found(locale, &form.name)));
            };
            let mut confirmed = reauth::Confirmed::default();
            let member = match apply_group_action(ctx, headers, me, &mut group, form, &mut confirmed, locale).await {
                Ok(member) => member,
                Err(msg) => {
                    // Only reads can fail before the group is saved below.
                    confirmed.give_back(ctx).await;
                    return Ok(Err(msg));
                }
            };
            let etag = etag.as_deref();
            let guard = group_guard(ctx, headers, me, Some(&form.name));
            let put = async {
                match member {
                    Some(member) => domain::group::put_member_change(ctx, &group, etag, &member).await,
                    None => access::put_group(ctx.backend().as_ref(), &ctx.cipher, &group, etag).await,
                }
            };
            let saved = ctx.while_allowed(Some(&guard), put).await?;
            confirmed.give_back_on_conflict(ctx, &saved).await;
            Ok(Ok(saved?))
        }
        other => Ok(Err(gitquarry_i18n::shared::unknown_action(locale, other))),
    }
}

/// The three actions [`apply_groups_action`] already confirmed `me` may run
/// on this group (`Owner` member or global admin) — split out so that
/// permission check has exactly one call site to get right, not one per
/// action arm. Answers the member whose tier changed, if anyone's did, and
/// leaves in `confirmed` what the confirmation cost, also when it is refused
/// afterwards.
async fn apply_group_action(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    group: &mut Group,
    form: &GroupsForm,
    confirmed: &mut reauth::Confirmed,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<Uid>, String> {
    match form.action.as_str() {
        "set_description" => {
            let description = validate_repo_description(&form.description).map_err(|e| e.to_string())?;
            domain::group::set_description(group, description);
            Ok(None)
        }
        "set_member" => {
            domain::user::check_named_user(ctx, me, &form.username, locale)
                .await
                .map_err(|e| e.to_string())?;
            *confirmed = reauth::confirm_credential_change(ctx, headers, me, &form.reauth, locale).await?;
            domain::group::set_member(ctx, group, &form.username, &form.perm, locale)
                .await
                .map(Some)
                .map_err(|e| e.to_string())
        }
        "remove_member" if !form.member_uid.is_empty() => {
            let members = group.effective_members();
            let Some(uid) = members.keys().find(|uid| uid.as_str() == form.member_uid) else {
                return Err(gitquarry_i18n::shared::cas_conflict(locale));
            };
            *confirmed = reauth::confirm_credential_change(ctx, headers, me, &form.reauth, locale).await?;
            domain::group::drop_member(group, uid);
            Ok(Some(uid.clone()))
        }
        "remove_member" => {
            *confirmed = reauth::confirm_credential_change(ctx, headers, me, &form.reauth, locale).await?;
            domain::group::remove_member(ctx, group, &form.username)
                .await
                .map_err(|e| e.to_string())
        }
        _ => unreachable!("caller already matched on these three actions"),
    }
}

/// What the forms of the page are drawn with.
#[derive(Clone, Copy)]
struct Forms<'a> {
    csrf: &'a str,
    confirm: &'a reauth::Control,
    /// The form just refused, to be shown as it was filled in.
    typed: Option<&'a GroupsForm>,
    /// Whether a member without a name is one whose user was deleted, and not
    /// one whose record can't be read, who still has their role.
    nameless_deleted: bool,
    locale: gitquarry_i18n::Locale,
}

impl<'a> Forms<'a> {
    /// The refused form, if it is the one of `action` on `group`'s card.
    fn typed(&self, action: &str, group: &str) -> Option<&'a GroupsForm> {
        self.typed.filter(|form| form.action == action && form.name == group)
    }
}

/// What [`render_groups_page`] shows around the groups.
struct PageChrome<'a> {
    forms: Forms<'a>,
    message: Option<Flash<'a>>,
    /// Groups missing from the page because their records can't be parsed.
    unreadable_groups: usize,
    /// Users whose names are missing for the same reason.
    unreadable_users: usize,
}

fn render_groups_page(
    viewer: &Uid,
    is_admin: bool,
    groups: &[Group],
    names: &HashMap<Uid, String>,
    q: &str,
    chrome: PageChrome<'_>,
) -> Html {
    let PageChrome {
        forms,
        message,
        unreadable_groups,
        unreadable_users,
    } = chrome;
    let Forms {
        csrf, typed, locale, ..
    } = forms;
    let new = typed.filter(|form| form.action == "add_group");
    // Every group this viewer may nest a subgroup under. Full paths, so the
    // `<option>` value is exactly what `full_group_path` prepends.
    let manageable = manageable_group_names(groups, viewer, is_admin);
    html! {
        p class="muted" {
            (gitquarry_i18n::web::auth::groups::groups_prose_stored_in(locale)) code { ".conf/groups/<name>.json" }
            (gitquarry_i18n::web::auth::groups::groups_prose_inside_bucket(locale)) code { "<group>/<repo>" }
            (gitquarry_i18n::web::auth::groups::groups_prose_same_shape_as(locale)) code { "<user>/<repo>" }
            (gitquarry_i18n::web::auth::groups::groups_prose_access_via_members(locale))
            @for (i, p) in PERMISSION_TIERS.iter().enumerate() {
                @if i > 0 { "/" }
                code { (crate::webui::permission_label(*p, locale)) }
            }
            (gitquarry_i18n::web::auth::groups::groups_prose_role_applies_to_every_repo(locale))
        }
        (PreEscaped(render_flash(message, locale)))
        (unreadable_notice(unreadable_groups, gitquarry_i18n::web::auth::groups::unreadable_groups_warning, locale))
        (unreadable_notice(unreadable_users, gitquarry_i18n::web::auth::users::unreadable_users_warning, locale))
        form method="get" action="/_groups" {
            input name="q" value=(q) placeholder=(gitquarry_i18n::web::auth::groups::groups_search_placeholder(locale));
            button type="submit" { (gitquarry_i18n::web::auth::groups::groups_search_button(locale)) }
        }

        (render_groups_list(viewer, is_admin, groups, names, forms))

        // A non-admin still gets this form as long as they own at least one
        // group to nest under — the `<select>` below is what decides whether
        // there's anywhere they may create.
        @if is_admin || !manageable.is_empty() {
            div class="card card-pad add-user-card" {
            h4 { (gitquarry_i18n::web::auth::groups::groups_create_heading(locale)) }
            form method="post" action="/_groups" class="form-grid" data-async data-async-target="#groups-list" {
                (PreEscaped(csrf))
                input type="hidden" name="group_action" value="add_group";
                select name="parent" {
                    @if is_admin {
                        option value="" { (gitquarry_i18n::web::auth::groups::groups_parent_none(locale)) }
                    }
                    @for name in &manageable {
                        option value=(name) selected[new.is_some_and(|form| form.parent == **name)] { (name) "/" }
                    }
                }
                input name="name" size="30" value=[new.map(|form| &form.name)] placeholder=(gitquarry_i18n::web::auth::groups::groups_name_placeholder(locale));
                input class="wide" name="description" size="40" value=[new.map(|form| &form.description)] placeholder=(gitquarry_i18n::web::auth::groups::groups_description_placeholder(locale));
                p class="wide" { button type="submit" { (gitquarry_i18n::web::auth::groups::groups_create_button(locale)) } }
            }
            }
        }
    }
}

/// Every group in `groups` the viewer may create inside — a new subgroup, a
/// new repo, a fork's destination. That is `Permission::Owner` in the group
/// itself *or* in any group it is nested under, since
/// `access::can_manage_group` (which the POST handlers actually enforce)
/// walks the same chain: an `Owner` of `acme` runs `acme/team` too.
///
/// Chain membership is read off the names rather than fetched: a group's
/// name is its full path, so an ancestor of `acme/team` is exactly a group
/// whose name is a `/`-boundary prefix of it. `groups` is what
/// `domain::group::visible_groups` returned, which already contains every ancestor the
/// viewer belongs to.
pub(crate) fn manageable_group_names<'a>(groups: &'a [Group], viewer: &Uid, is_admin: bool) -> Vec<&'a str> {
    let owned: Vec<&str> = groups
        .iter()
        .filter(|g| g.role_of(viewer) >= Some(Permission::Owner))
        .map(|g| g.name.as_str())
        .collect();
    groups
        .iter()
        .filter(|g| {
            is_admin
                || owned
                    .iter()
                    .any(|owned| g.name == *owned || g.name.starts_with(&format!("{owned}/")))
        })
        .map(|g| g.name.as_str())
        .collect()
}

/// The path `add_group` is about to claim: a group's stored `name` is its
/// full path, so a subgroup's is its parent's plus the submitted segment.
/// Used for the optimistically-synthesized row and the "name already taken"
/// message, both of which have to name the same thing
/// `domain::group::create` did.
fn full_group_path(parent: &str, segment: &str) -> String {
    let (parent, segment) = (parent.trim(), segment.trim());
    if parent.is_empty() {
        segment.to_string()
    } else {
        format!("{parent}/{segment}")
    }
}

/// A uid-keyed [`Group::members`] entry resolved through `names` for display
/// — `None` means the uid no longer resolves (its user was deleted), which
/// gets a plain "(user deleted)" label and a removal form that names the uid,
/// since there's no username left to resolve back to one.
fn resolve_name<'a>(names: &'a HashMap<Uid, String>, uid: &Uid) -> Option<&'a str> {
    names.get(uid).map(String::as_str)
}

/// The visible group cards alone, wrapped in a stable `id` — every action
/// on this page (`data-async-target="#groups-list"`, see
/// `crate::webui::ASYNC_HEADER`'s own doc comment) swaps just this fragment
/// instead of re-rendering the whole page.
///
/// Membership, not ownership, is what puts a group on this list: a
/// `Developer` in a group sees it here (that's how they find the group at
/// all), just without the member-editing forms `render_group` gates on
/// `can_manage`.
fn render_groups_list(
    viewer: &Uid,
    is_admin: bool,
    groups: &[Group],
    names: &HashMap<Uid, String>,
    forms: Forms<'_>,
) -> Html {
    // No membership filter here: `domain::group::visible_groups` already decided what this
    // viewer may see, and a subgroup they reach through a parent's
    // membership has no member entry of its own to test.
    let visible: Vec<&Group> = groups.iter().collect();
    html! {
        div id="groups-list" {
            @if visible.is_empty() {
                div class="empty-state" { div class="empty-state-title" { (gitquarry_i18n::web::auth::groups::groups_empty_hint(forms.locale)) } }
            }
            @for group in &visible {
                (render_group(group, viewer, is_admin, names, forms))
            }
        }
    }
}

fn render_group(group: &Group, viewer: &Uid, is_admin: bool, names: &HashMap<Uid, String>, forms: Forms<'_>) -> Html {
    let Forms {
        csrf, confirm, locale, ..
    } = forms;
    // Same rule `access::can_manage_group` applies, re-derived here from the
    // group already in hand rather than refetched: rendering has no reason
    // to disagree with what the POST handler will accept.
    let can_manage = is_admin || group.role_of(viewer) >= Some(Permission::Owner);
    let members = group.effective_members();
    let typed = |action: &str| forms.typed(action, &group.name);
    // One about somebody who is a member already is shown in their row.
    let adding = typed("set_member").filter(|form| {
        !members
            .keys()
            .any(|uid| resolve_name(names, uid) == Some(form.username.as_str()))
    });
    let new_role = adding.map_or(permission_value(Permission::Developer), |form| form.perm.as_str());
    html! {
        div class="card card-pad user-card" {
            h4 { (group.name) }

            @if !group.legacy_owners.is_empty() || !group.legacy_teams.is_empty() {
                p class="muted" { (gitquarry_i18n::web::auth::groups::groups_legacy_pending_warning(locale)) }
            }

            form method="post" action="/_groups" data-async data-async-target="#groups-list" {
                (PreEscaped(csrf))
                input type="hidden" name="group_action" value="set_description";
                input type="hidden" name="name" value=(group.name);
                input name="description" value=(typed("set_description").map_or(group.description.as_deref().unwrap_or(""), |form| &form.description)) size="60"
                    placeholder=(gitquarry_i18n::web::auth::groups::groups_description_placeholder(locale));
                button type="submit" { (gitquarry_i18n::web::auth::groups::groups_save_button(locale)) }
            }

            @if is_admin {
                form method="post" action="/_groups" data-async data-async-target="#groups-list" {
                    (PreEscaped(csrf))
                    input type="hidden" name="group_action" value="set_storage_quota";
                    input type="hidden" name="name" value=(group.name);
                    input name="storage_quota" size="12" value=[typed("set_storage_quota").map(|form| &form.storage_quota)] placeholder=(gitquarry_i18n::web::auth::users::storage_quota_placeholder(locale));
                    @if let Some(bytes) = group.storage_quota_bytes {
                        span class="muted" { (gitquarry_i18n::web::auth::users::storage_quota_current_prefix(locale)) (gitquarry_domain::commands::repack::human_bytes(bytes)) }
                    }
                    button type="submit" { (gitquarry_i18n::web::auth::users::set_storage_quota_button(locale)) }
                }
            }

            h4 class="no-rule" { (gitquarry_i18n::web::auth::groups::groups_members_heading(locale)) }
            table class="list" {
                tr {
                    th { (gitquarry_i18n::web::auth::groups::groups_member_column(locale)) }
                    th { (gitquarry_i18n::web::auth::groups::groups_role_column(locale)) }
                    th {}
                }
                @if members.is_empty() {
                    tr { td colspan="3" { em { (gitquarry_i18n::web::auth::groups::groups_no_members_hint(locale)) } } }
                }
                @for (uid, perm) in &members {
                    @match resolve_name(names, uid) {
                        Some(username) => (member_row(&group.name, username, *perm, can_manage, forms)),
                        None => (deleted_member_row(&group.name, uid, *perm, can_manage, forms)),
                    }
                }
            }
            @if can_manage {
                form method="post" action="/_groups" data-async data-async-target="#groups-list" {
                    (PreEscaped(csrf))
                    input type="hidden" name="group_action" value="set_member";
                    input type="hidden" name="name" value=(group.name);
                    input name="username" size="30" value=[adding.map(|form| &form.username)] placeholder=(gitquarry_i18n::web::auth::groups::groups_username_placeholder(locale));
                    (permission_select(new_role, locale))
                    (confirm.inline(locale))
                    button type="submit" { (gitquarry_i18n::web::auth::groups::groups_add_member_button(locale)) }
                }
            }

            @if is_admin {
                form method="post" action="/_groups" class="inline-form" data-async data-async-target="#groups-list" data-confirm=(gitquarry_i18n::web::auth::groups::groups_delete_group_confirm(locale, &group.name)) {
                    (PreEscaped(csrf))
                    input type="hidden" name="group_action" value="delete_group";
                    input type="hidden" name="name" value=(group.name);
                    (confirm.inline(locale))
                    button type="submit" { (gitquarry_i18n::web::auth::groups::groups_delete_group_button(locale)) }
                }
            }
        }
    }
}

/// Every [`Permission`] tier, low to high — shared by the intro prose (lists
/// them all), the add-member `<select>` and each existing member's own
/// change-role `<select>`.
const PERMISSION_TIERS: [Permission; 5] = [
    Permission::Guest,
    Permission::Reporter,
    Permission::Developer,
    Permission::Maintainer,
    Permission::Owner,
];

/// The `perm` field's wire value — the same five lowercase tier names
/// `domain::group::set_member` parses back. Deliberately not
/// `crate::webui::permission_label`, which is translated and would stop round-tripping
/// the moment the page renders in Spanish.
fn permission_value(perm: Permission) -> &'static str {
    match perm {
        Permission::Guest => "guest",
        Permission::Reporter => "reporter",
        Permission::Developer => "developer",
        Permission::Maintainer => "maintainer",
        Permission::Owner => "owner",
    }
}

/// `selected` is a wire value, as [`permission_value`] gives it.
fn permission_select(selected: &str, locale: gitquarry_i18n::Locale) -> Html {
    html! {
        select name="perm" {
            @for tier in PERMISSION_TIERS {
                option value=(permission_value(tier)) selected[permission_value(tier) == selected] { (crate::webui::permission_label(tier, locale)) }
            }
        }
    }
}

/// One member's row: their name, their current tier, and — only for a
/// viewer who may manage the group — a change-role `<select>` and a removal
/// button. `set_member` doubles as the change-role action: it overwrites the
/// map entry, so there's no separate "edit" state for this form to get
/// wrong.
fn member_row(group_name: &str, username: &str, perm: Permission, can_manage: bool, forms: Forms<'_>) -> Html {
    let Forms {
        csrf, confirm, locale, ..
    } = forms;
    let role = forms
        .typed("set_member", group_name)
        .filter(|form| form.username == username)
        .map_or(permission_value(perm), |form| form.perm.as_str());
    html! {
        tr {
            td { (username) }
            td {
                @if can_manage {
                    form method="post" action="/_groups" class="inline-form" data-async data-async-target="#groups-list" {
                        (PreEscaped(csrf))
                        input type="hidden" name="group_action" value="set_member";
                        input type="hidden" name="name" value=(group_name);
                        input type="hidden" name="username" value=(username);
                        (permission_select(role, locale))
                        (confirm.inline(locale))
                        button type="submit" { (gitquarry_i18n::web::auth::groups::groups_set_role_button(locale)) }
                    }
                } @else {
                    span class=(crate::webui::permission_badge_class(perm)) { (crate::webui::permission_label(perm, locale)) }
                }
            }
            td {
                @if can_manage {
                    form method="post" action="/_groups" class="inline-form" data-async data-async-target="#groups-list" data-confirm=(gitquarry_i18n::web::auth::groups::groups_remove_member_confirm(locale, username)) {
                        (PreEscaped(csrf))
                        input type="hidden" name="group_action" value="remove_member";
                        input type="hidden" name="name" value=(group_name);
                        input type="hidden" name="username" value=(username);
                        (confirm.inline(locale))
                        button type="submit" { (gitquarry_i18n::web::auth::groups::groups_remove_button(locale)) }
                    }
                }
            }
        }
    }
}

/// The row of an entry whose user is gone: nothing left to change its role for,
/// only to remove it.
fn deleted_member_row(group_name: &str, uid: &Uid, perm: Permission, can_manage: bool, forms: Forms<'_>) -> Html {
    let Forms {
        csrf, confirm, locale, ..
    } = forms;
    let label = gitquarry_i18n::shared::auth::user_deleted(locale);
    html! {
        tr {
            td { em { (label) } }
            td { span class=(crate::webui::permission_badge_class(perm)) { (crate::webui::permission_label(perm, locale)) } }
            td {
                @if can_manage && forms.nameless_deleted {
                    form method="post" action="/_groups" class="inline-form" data-async data-async-target="#groups-list" data-confirm=(gitquarry_i18n::web::auth::groups::groups_remove_deleted_member_confirm(locale)) {
                        (PreEscaped(csrf))
                        input type="hidden" name="group_action" value="remove_member";
                        input type="hidden" name="name" value=(group_name);
                        input type="hidden" name="member_uid" value=(uid);
                        (confirm.inline(locale))
                        button type="submit" { (gitquarry_i18n::web::auth::groups::groups_remove_button(locale)) }
                    }
                }
            }
        }
    }
}

/// That `me` still manages the group `managed`, or with `None` is still an admin,
/// as a change of theirs is written.
fn group_guard(ctx: &Arc<AppContext>, headers: &HeaderMap, me: &User, managed: Option<&str>) -> WriteGuard {
    let managed = managed.map(str::to_owned);
    session_guard(ctx, headers, me, move |ctx, me| {
        let managed = managed.clone();
        async move {
            let allowed = match managed {
                Some(name) => manages(&ctx, &me, &name).await?,
                None => me.is_admin,
            };
            if allowed {
                Ok(())
            } else {
                Err(AccessLost::Permission.into())
            }
        }
    })
}

/// Whether `me` may manage the group called `name`, by the groups on the way to it. One
/// they don't takes the same reads whether there is such a group or not.
async fn manages(ctx: &AppContext, me: &User, name: &str) -> anyhow::Result<bool> {
    let chain = group_lookup::chain_at(ctx, name, me.is_admin, |chain| {
        access::can_manage_group(Some(me), chain)
    });
    Ok(chain.await?.is_some())
}
