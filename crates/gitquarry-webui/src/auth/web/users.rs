//! `/_users`: the user/role admin page — SSH pubkeys, per-repo [`Permission`]
//! tiers, web password, and the `is_admin` flag, all backed by
//! `.conf/access.json` (see [`gitquarry_core::auth::access`]). Split out of
//! [`crate::settings::web`] because it's a distinct concern from server
//! settings and per-repo config even though all three are ".conf/*.json-backed
//! admin forms" — [`crate::settings::web::require_admin`] is the shared gate
//! all three still go through.
//!
//! What gives access, changes how an account is known or signs in, or deletes
//! it is also confirmed by the admin asking for it ([`super::reauth`]).

use super::{login, reauth};
use crate::settings::web::{admin_guard, require_admin};
use crate::webui::PreEscaped;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::{
    AppError, Flash, State_, admin_header, csrf_field, effective_locale, federation_ui_active, layout_for_viewer,
    non_empty, render_flash, require_csrf,
};
use anyhow::Result;
use axum::extract::{Form, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::EditedBy;
use gitquarry_core::auth::domain::token_revocations;
use gitquarry_core::auth::domain::user::{AdminTokensKept, AlreadyClaimed, ArchivedCredentialsKept, AvatarImageKept};
use gitquarry_core::auth::entities::{Permission, PersonalAccessToken, User};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use maud::{Html, html};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tokio::task::JoinSet;

const USERS_URL: &str = "/_users";

/// What the forms of the page are drawn with.
#[derive(Clone, Copy)]
struct Forms<'a> {
    csrf: &'a str,
    confirm: &'a reauth::Control,
    /// The form just refused, to be shown as it was filled in.
    typed: Option<&'a UsersForm>,
    /// Whose card offers no deletion. `None` is the operator before any login
    /// exists, who has no account here.
    viewer: Option<&'a Uid>,
    locale: gitquarry_i18n::Locale,
}

impl<'a> Forms<'a> {
    /// The refused form, if it is the one of `action` on `username`'s card.
    fn typed(&self, action: &str, username: &str) -> Option<&'a UsersForm> {
        self.typed
            .filter(|form| form.action == action && form.username == username)
    }
}

pub(crate) async fn handler_users_get(
    State(ctx): State_,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_users").await {
        return Ok(resp);
    }
    let listed = access::list_all_users(&ctx.backend(), &ctx.cipher).await?;
    let (mut users, unreadable) = (listed.items, listed.unreadable);
    let q = params.get("q").cloned().unwrap_or_default();
    let q_lower = q.to_ascii_lowercase();
    users.retain(|u| q.is_empty() || u.username.to_ascii_lowercase().contains(&q_lower));
    let repo_names = repo_uid_to_name_map(&ctx, &users).await;
    let topnav = login::topnav(&ctx, &headers).await;
    let locale = effective_locale(&ctx, &headers).await;
    let me = login::current_user(&ctx, &headers).await;
    let forms = Forms {
        csrf: &csrf_field(&headers),
        confirm: &reauth::Control::for_access_change(&ctx, &headers, USERS_URL).await,
        typed: None,
        viewer: me.as_ref().map(|u| &u.uid),
        locale,
    };
    let body = html! {
        (unreadable_notice(unreadable, gitquarry_i18n::web::auth::users::unreadable_users_warning, locale))
        (render_users_page(&users, &repo_names, None, &q, forms))
    }
    .into_string();
    Ok(axum::response::Html(
        layout_for_viewer(
            &ctx,
            &headers,
            "users",
            &admin_header("users", federation_ui_active(&ctx), locale),
            &body,
            &topnav,
            locale,
        )
        .await,
    )
    .into_response())
}

/// Every distinct repo uid referenced across `users`' `repos` maps,
/// resolved to its current `full_name` paired with its display label
/// ([`crate::webui::repo_label::repo_label`]) — for rendering `User::repos`
/// (uid-keyed) as names instead of raw hex. Both halves are needed: the row
/// shows the label, while its remove form still submits the `full_name`,
/// which is the only string `auth::domain::user` can resolve. A repo uid
/// that no longer resolves (deleted) is just absent from the map;
/// `render_user` falls back to "(deleted repo)" for those.
async fn repo_uid_to_name_map(ctx: &gitquarry_core::app::AppContext, users: &[User]) -> HashMap<Uid, (String, String)> {
    let uids: BTreeSet<Uid> = users.iter().flat_map(|u| u.repos.keys().cloned()).collect();
    let mut set = JoinSet::new();
    for uid in uids {
        let backend = ctx.backend();
        let cipher = Arc::clone(&ctx.cipher);
        set.spawn(async move {
            let name = gitquarry_core::storage::settings::get_repo_config(backend.as_ref(), uid.as_str(), &cipher)
                .await
                .ok()
                .map(|(config, _etag)| {
                    let label = crate::webui::repo_label(&config.full_name, config.display_name.as_deref());
                    (config.full_name, label)
                });
            (uid, name)
        });
    }
    let mut map = HashMap::new();
    while let Some(result) = set.join_next().await {
        if let Ok((uid, Some(name))) = result {
            map.insert(uid, name);
        }
    }
    map
}

#[derive(serde::Deserialize)]
pub struct UsersForm {
    /// Wire name `user_action`, not `action`: most forms on this page are
    /// `data-async` -- `HTMLFormElement` is `[OverrideBuiltins]`, so a
    /// control literally named `action` shadows the form's own `.action`
    /// IDL property, and `style/app.js`'s `fetchFragment(form.action, ...)`
    /// got the `<input>` element instead of the URL, 404-ing. Every form on
    /// this page shares this one struct/field, so the rename applies even
    /// to the few plain ones too. Rust field name unchanged -- this only
    /// affects the wire (`Form<UsersForm>`) deserialization.
    #[serde(rename = "user_action")]
    pub action: String,
    #[serde(default)]
    pub csrf: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub pubkey: String,
    /// Bulk `"repo1:write,repo2:read"` field — only `add_user` reads this
    /// (a convenience for seeding perms at creation time). Managing an
    /// existing user's repos afterward goes one entry at a time via
    /// `add_repo_perm`/`remove_repo_perm` instead, same list+add+remove
    /// pattern the pubkeys table already uses.
    #[serde(default)]
    pub repos: String,
    #[serde(default)]
    pub fingerprint: String,
    /// Only read by `add_repo_perm`/`remove_repo_perm`.
    #[serde(default)]
    pub repo: String,
    /// One of the five `Permission` tier names — only read by `add_repo_perm`.
    #[serde(default)]
    pub perm: String,
    /// Plaintext, only ever used to compute a new hash. Empty on `add_user`
    /// means "no password" (SSH/OIDC-only user); empty on `set_password`
    /// means "clear the password" — unlike the ambiguous shared-form problem
    /// `/_settings` has, each user's password form is its own dedicated
    /// submit, so an empty field here is always an explicit choice, not a
    /// side effect of saving something unrelated.
    #[serde(default)]
    pub password: String,
    /// Checkbox (`"1"` when checked, absent/empty otherwise) — only read by
    /// `add_user` and by `toggle_admin`, its own action so an existing user's admin
    /// flag can't be flipped by accident on an unrelated edit. That one takes it as
    /// what the user is to be, whatever they are by now: the card may be old.
    #[serde(default)]
    pub is_admin: String,
    /// `mirror::gc::parse_size` syntax (e.g. `"5G"`) — only read by
    /// `set_storage_quota`. Empty clears the limit (unlimited).
    #[serde(default)]
    pub storage_quota: String,
    /// What [`reauth::confirm_access_change`] checks: the credential of the
    /// admin, unlike `password`.
    #[serde(default)]
    pub reauth: String,
}

/// Whether the admin has to confirm who they are for `action`. The others give
/// nobody more than they had, and can be undone, which a deletion can't. Taking
/// a repo permission away may give more: it may have been what kept the user
/// below their default one. Taking a key away can lock out whoever signs in with
/// nothing else.
fn needs_confirmation(action: &str) -> bool {
    matches!(
        action,
        "add_user"
            | "set_password"
            | "set_email"
            | "disable_totp"
            | "add_pubkey"
            | "remove_pubkey"
            | "toggle_admin"
            | "toggle_federation_moderator"
            | "add_repo_perm"
            | "remove_repo_perm"
            | "delete_user"
    )
}

/// Whether `username` names the account of `me`, also when the bucket finds it
/// under a name spelled otherwise.
async fn is_account_of(ctx: &gitquarry_core::app::AppContext, me: Option<&User>, username: &str) -> bool {
    let Some(me) = me else { return false };
    if me.username == username {
        return true;
    }
    let named = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await;
    matches!(named, Ok((Some(named), _etag)) if named.uid == me.uid)
}

/// What to tell of a delete, or a change of the admin role, that left something
/// behind in the bucket; `None` for any other failure.
fn kept_after_change(e: &AppError, form: &UsersForm, locale: gitquarry_i18n::Locale) -> Option<String> {
    use gitquarry_i18n::web::auth::users as t;
    if e.is::<AvatarImageKept>() {
        Some(t::avatar_image_kept(locale, &form.username))
    } else if e.is::<ArchivedCredentialsKept>() {
        Some(t::archived_credentials_kept(locale, &form.username))
    } else if e.is::<AdminTokensKept>() {
        Some(t::admin_tokens_kept(locale, &form.username))
    } else {
        None
    }
}

pub(crate) async fn handler_users_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<UsersForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_users").await {
        return Ok(resp);
    }
    require_csrf(&headers, &form.csrf)?;
    let me = login::current_user(&ctx, &headers).await;
    let actor = me.as_ref().map(|u| u.username.clone()).unwrap_or_default();
    let locale = effective_locale(&ctx, &headers).await;
    let audit_detail = match form.action.as_str() {
        "add_repo_perm" | "remove_repo_perm" => Some(form.repo.clone()),
        // A new user may come without a key, which has no fingerprint to record.
        "add_pubkey" | "add_user" => access::key_fingerprint(form.pubkey.trim()).ok(),
        "remove_pubkey" => Some(form.fingerprint.clone()),
        "toggle_admin" => Some(format!("is_admin={}", form.is_admin == "1")),
        _ => None,
    };

    let mut revocations = Vec::new();
    let mut revoked = Vec::new();
    let mut by = EditedBy::Session;
    let confirmed = if form.action == "delete_user" && is_account_of(&ctx, me.as_ref(), &form.username).await {
        Err(gitquarry_i18n::web::auth::users::cannot_delete_own_account(locale))
    } else if needs_confirmation(&form.action) {
        reauth::confirm_access_change(&ctx, &headers, &form.reauth, locale).await
    } else {
        Ok(reauth::Confirmed::default())
    };
    let applied = match confirmed {
        Err(message) => Ok(Err(message)),
        Ok(confirmed) => {
            by = confirmed.by();
            let mut unwritten = false;
            let guard = admin_guard(&ctx, &headers).await?;
            let apply = apply_users_action(&ctx, &form, locale, &mut unwritten, &mut revocations, &mut revoked);
            let applied = ctx.while_allowed(guard.as_ref(), apply).await?;
            let unwritten = unwritten || matches!(applied, Ok(Ok(Cas::Conflict)));
            confirmed.give_back_if(&ctx, unwritten).await;
            applied
        }
    };
    for entry in revocations {
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &actor,
            entry.action,
            &entry.target,
            Some(entry.detail),
        )
        .await;
    }
    for token in &revoked {
        domain::pat::record_revoked(&ctx, &actor, token, by).await;
    }
    let action_result = match applied {
        Err(e) => {
            let Some(kept) = kept_after_change(&e, &form, locale) else {
                return Err(e);
            };
            // The user is gone, or no admin, all the same, and the audit log has to say
            // so. One who was to be made an admin is what they were.
            if !(form.action == "toggle_admin" && form.is_admin == "1") {
                gitquarry_core::storage::audit::record(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    &actor,
                    &format!("user.{}", form.action),
                    &form.username,
                    audit_detail.clone(),
                )
                .await;
            }
            Err(kept)
        }
        Ok(applied) => applied,
    };
    let is_async = headers.contains_key(crate::webui::ASYNC_HEADER);

    // Async is different from the plain fallback below: neither target a
    // form on this page can hit (`#user-card-{username}`, `#users-list`)
    // contains a flash banner (`render_users_page`'s own shell has it,
    // above the list) — a page-level fragment swapped into either would
    // corrupt the DOM (`style/app.js`'s `target.replaceWith` taking the
    // whole `<html>` as the replacement). A rejected action goes through
    // `AppError` instead on this path: a real non-2xx status, picked up by
    // `extractFlashMessage`/`showErrorToast` the same way any other failed
    // `data-async` request already is — same reasoning
    // `keys::handler_keys_post`'s own doc comment gives for its `fail!`.
    let cas_conflict_msg = gitquarry_i18n::shared::cas_conflict(locale);
    let invalid_msg;
    let saved_msg = gitquarry_i18n::shared::saved_to_bucket(locale);
    let flash = match &action_result {
        Ok(Cas::Ok) => {
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &actor,
                &format!("user.{}", form.action),
                &form.username,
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
    let csrf = csrf_field(&headers);
    let confirm = reauth::Control::for_access_change(&ctx, &headers, USERS_URL).await;
    let forms = Forms {
        csrf: &csrf,
        confirm: &confirm,
        typed: (!matches!(action_result, Ok(Cas::Ok))).then_some(&form),
        viewer: me.as_ref().map(|u| &u.uid),
        locale,
    };
    // `action_result` is `Ok` on the async path past this point (both error
    // arms above already returned). Two targets, by action: everything whose whole
    // effect stays contained inside one user's own card (`is_admin`/
    // `is_federation_moderator` badge, pubkey/repo-perm tables, email,
    // password, quota, TOTP button) swaps just that card; `add_user`/
    // `delete_user` change *which* cards exist at all, so those swap the
    // whole `#users-list`.
    if is_async
        && matches!(
            form.action.as_str(),
            "toggle_admin"
                | "toggle_federation_moderator"
                | "remove_pubkey"
                | "add_pubkey"
                | "remove_repo_perm"
                | "add_repo_perm"
                | "disable_totp"
                | "set_email"
                | "set_password"
                | "set_storage_quota"
        )
    {
        let (Some(user), _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, &form.username).await? else {
            return Err(AppError::not_found(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::auth::account_no_longer_exists(locale)
            )));
        };
        let repo_names = repo_uid_to_name_map(&ctx, std::slice::from_ref(&user)).await;
        return Ok(axum::response::Html(render_user(&user, &repo_names, forms).into_string()).into_response());
    }
    let listed = access::list_all_users(&ctx.backend(), &ctx.cipher).await?;
    let (users, unreadable) = (listed.items, listed.unreadable);
    let repo_names = repo_uid_to_name_map(&ctx, &users).await;
    if is_async && matches!(form.action.as_str(), "add_user" | "delete_user") {
        return Ok(axum::response::Html(render_users_list(&users, &repo_names, forms).into_string()).into_response());
    }
    let topnav = login::topnav(&ctx, &headers).await;
    let body = html! {
        (unreadable_notice(unreadable, gitquarry_i18n::web::auth::users::unreadable_users_warning, locale))
        (render_users_page(&users, &repo_names, Some(flash), "", forms))
    }
    .into_string();
    Ok(axum::response::Html(
        layout_for_viewer(
            &ctx,
            &headers,
            "users",
            &admin_header("users", federation_ui_active(&ctx), locale),
            &body,
            &topnav,
            locale,
        )
        .await,
    )
    .into_response())
}

/// `error` as this page words it, for an admin editing someone's account.
fn refusal(error: &anyhow::Error, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::auth::users as t;
    match error.downcast_ref::<AlreadyClaimed>() {
        Some(AlreadyClaimed::Email(_)) => t::email_in_use(locale),
        Some(AlreadyClaimed::Key(_)) => t::key_in_use(locale),
        None => error.to_string(),
    }
}

/// Which of the three things [`domain::user::create`] claims was in the way,
/// since it only says that one was. A claim another creation hasn't finished
/// shows no holder, so what is left once the name is free is blamed on the
/// key or the email, never on the name.
async fn taken_refusal(
    ctx: &gitquarry_core::app::AppContext,
    username: &str,
    email: &str,
    pubkey: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<String> {
    use gitquarry_i18n::shared::auth;
    let backend = ctx.backend();
    let backend = backend.as_ref();
    if access::namespace_reserved(backend, &ctx.cipher, username).await?
        || settings::repo_name_claim(backend, &ctx.cipher, username)
            .await?
            .is_some()
    {
        return Ok(auth::name_already_taken(locale, username));
    }
    if settings::repos_left_under(backend, &ctx.cipher, username).await? {
        return Ok(auth::repos_left_under_name(locale, username));
    }
    if let Some(pubkey) = pubkey {
        let fingerprint = access::key_fingerprint(pubkey)?;
        if email.is_empty()
            || access::resolve_by_fingerprint(backend, &ctx.cipher, &fingerprint)
                .await?
                .is_some()
        {
            return Ok(gitquarry_i18n::web::auth::users::key_in_use(locale));
        }
    }
    Ok(if email.is_empty() {
        auth::name_already_taken(locale, username)
    } else {
        gitquarry_i18n::web::auth::users::email_in_use(locale)
    })
}

/// One user's worth of read-modify-write, per action — replaces the old
/// single whole-blob CAS: every branch here touches only the one user
/// object the action names (plus, for `add_user`/`delete_user`/pubkey
/// changes, the namespace/fingerprint index entries that go with it), never
/// the rest of the bucket's users.
/// `Ok(Err(msg))` for a rejected action (bad name, unknown action, bad quota
/// string, missing repo, invalid permission tier, ...) — the caller folds
/// that into `Flash::Err` and re-renders the users page instead of losing
/// it to the generic error page. `Err(AppError)` stays reserved for truly
/// exceptional errors (backend/storage via bare `?`) — this whole route is
/// already admin-gated by the caller, so there's no separate authorization
/// class to keep apart here the way `groups::apply_groups_action` does.
/// Sets `unwritten` if the change it rejects is certain to have written nothing,
/// which a name that is taken doesn't say: the account may have been created and
/// removed again to find out. Adds to `revocations` what a user creation or deletion did to federation
/// tokens, also when it fails, for the caller to audit: a rejected creation
/// comes back as its message alone. So does it to `revoked` the access tokens that a
/// change of the admin role revoked.
pub(crate) async fn apply_users_action(
    ctx: &gitquarry_core::app::AppContext,
    form: &UsersForm,
    locale: gitquarry_i18n::Locale,
    unwritten: &mut bool,
    revocations: &mut Vec<token_revocations::Entry>,
    revoked: &mut Vec<PersonalAccessToken>,
) -> Result<Result<Cas, String>, AppError> {
    Ok(match form.action.as_str() {
        "add_user" => {
            let username = form.username.trim();
            let pubkey = non_empty(form.pubkey.trim().to_string());
            let password = non_empty(form.password.clone());
            let mut revoked = Vec::new();
            let created = domain::user::create(
                ctx,
                domain::user::NewUser {
                    username,
                    email: non_empty(form.email.clone()),
                    pubkey: pubkey.as_deref(),
                    password_plain: password.as_deref(),
                    is_admin: form.is_admin == "1",
                    repos_field: &form.repos,
                    locale,
                },
                &mut revoked,
            )
            .await;
            revocations.extend(token_revocations::to_audit(username, &revoked, created.as_ref().err()));
            let cas = match created {
                Ok(cas) => cas,
                Err(e) => {
                    *unwritten = domain::user::refused_unwritten(&e);
                    return Ok(Err(refusal(&e, locale)));
                }
            };
            match cas {
                Some(cas) => Ok(cas),
                None => Err(taken_refusal(ctx, username, &form.email, pubkey.as_deref(), locale).await?),
            }
        }
        "delete_user" => {
            domain::user::delete(ctx, &form.username).await.inspect_err(|e| {
                revocations.extend(token_revocations::to_audit(&form.username, &[], Some(e)));
            })?;
            Ok(Cas::Ok)
        }
        "set_password" => {
            let password = non_empty(form.password.clone());
            domain::user::set_password(ctx, &form.username, password.as_deref(), locale)
                .await
                .map_err(|e| e.to_string())
        }
        "set_email" => domain::user::set_email(ctx, &form.username, non_empty(form.email.clone()).as_deref(), locale)
            .await
            .inspect_err(|e| *unwritten = domain::user::refused_unwritten(e))
            .map_err(|e| refusal(&e, locale)),
        "set_storage_quota" => {
            let raw = form.storage_quota.trim();
            let quota_bytes = if raw.is_empty() {
                None
            } else {
                match gitquarry_core::mirror::gc::parse_size(raw) {
                    Ok(bytes) => Some(bytes),
                    Err(e) => return Ok(Err(e.to_string())),
                }
            };
            domain::user::set_storage_quota(ctx, &form.username, quota_bytes, locale)
                .await
                .map_err(|e| e.to_string())
        }
        "toggle_admin" => {
            match domain::user::set_admin(ctx, &form.username, form.is_admin == "1", revoked, locale).await {
                Ok(()) => Ok(Cas::Ok),
                Err(e) if e.is::<AdminTokensKept>() => return Err(e.into()),
                Err(e) => Err(e.to_string()),
            }
        }
        "toggle_federation_moderator" => domain::user::toggle_federation_moderator(ctx, &form.username, locale)
            .await
            .map_err(|e| e.to_string()),
        // The admin confirms with their own credential, never the user's: this
        // is the account-recovery path for a user who lost their TOTP device,
        // and there is no other one (no email-based reset either).
        "disable_totp" => domain::user::disable_totp(ctx, &form.username, locale)
            .await
            .map_err(|e| e.to_string()),
        "add_pubkey" => domain::user::add_pubkey(ctx, &form.username, form.pubkey.trim(), locale)
            .await
            .inspect_err(|e| *unwritten = domain::user::refused_unwritten(e))
            .map_err(|e| refusal(&e, locale)),
        "remove_pubkey" => domain::user::remove_pubkey(ctx, &form.username, &form.fingerprint, locale)
            .await
            .map_err(|e| e.to_string()),
        "add_repo_perm" => {
            let repo = form.repo.trim();
            if repo.is_empty() {
                return Ok(Err(gitquarry_i18n::shared::auth::missing_repo(locale)));
            }
            let perm = match form.perm.as_str() {
                "guest" => Permission::Guest,
                "reporter" => Permission::Reporter,
                "developer" => Permission::Developer,
                "maintainer" => Permission::Maintainer,
                "owner" => Permission::Owner,
                other => return Ok(Err(gitquarry_i18n::shared::auth::invalid_permission(locale, other))),
            };
            domain::user::set_repo_perm(ctx, &form.username, repo, Some(perm), locale)
                .await
                .inspect_err(|e| *unwritten = domain::user::refused_unwritten(e))
                .map_err(|e| e.to_string())
        }
        "remove_repo_perm" => domain::user::set_repo_perm(ctx, &form.username, form.repo.trim(), None, locale)
            .await
            .map_err(|e| e.to_string()),
        other => Err(gitquarry_i18n::shared::unknown_action(locale, other)),
    })
}

fn render_users_page(
    users: &[User],
    repo_names: &HashMap<Uid, (String, String)>,
    message: Option<Flash>,
    q: &str,
    forms: Forms<'_>,
) -> Html {
    use gitquarry_i18n::web::auth::users as t;
    let Forms {
        csrf,
        confirm,
        typed,
        locale,
        ..
    } = forms;
    let new = typed.filter(|form| form.action == "add_user");
    html! {
        p class="muted" {
            (t::intro_stored_prefix(locale)) code { ".conf/users/<username>.json" } (t::intro_bucket_and_keys(locale))
            @for (i, p) in PERMISSION_TIERS.iter().enumerate() {
                @if i > 0 { "/" }
                code { (permission_label(*p, locale)) }
            }
            ", " code { "*" } (t::intro_perms_default(locale))
            code { "/_login" } (t::intro_password_login(locale)) code { "admin" } (t::intro_admin_grants(locale))
            code { "/_settings" } (t::intro_settings_page(locale)) code { "private" } (t::intro_private_repo(locale))
            code { "ssh://" } (t::intro_ssh_no_password(locale))
            code { "git clone ssh://whoever@host:PORT/repo" } (t::intro_clone_resolved(locale))
        }
        (PreEscaped(render_flash(message, locale)))
        form method="get" action="/_users" {
            input name="q" value=(q) placeholder=(t::users_search_placeholder(locale));
            button type="submit" { (t::users_search_button(locale)) }
        }

        (render_users_list(users, repo_names, forms))

        div class="card card-pad add-user-card" {
        h4 { (t::add_user_heading(locale)) }
        form method="post" action="/_users" class="form-grid" data-async data-async-target="#users-list" {
            (PreEscaped(csrf))
            input type="hidden" name="user_action" value="add_user";
            div class="field" {
                label for="new-user-name" { (t::username_label(locale)) }
                input name="username" size="30" value=[new.map(|form| &form.username)] id="new-user-name";
            }
            div class="field" {
                label for="new-user-email" { (t::email_label(locale)) }
                input name="email" size="30" value=[new.map(|form| &form.email)] placeholder=(t::set_email_placeholder(locale)) id="new-user-email";
            }
            div class="field" {
                label for="new-user-password" { (t::password_label(locale)) }
                input type="password" name="password" size="30" autocomplete="new-password" placeholder=(t::password_placeholder(locale)) id="new-user-password";
            }
            div class="field" {
                span class="field-label" { (t::admin_label(locale)) }
                label {
                    input type="checkbox" name="is_admin" value="1" checked[new.is_some_and(|form| form.is_admin == "1")];
                    (t::admin_full_access_checkbox(locale))
                }
            }
            div class="field wide" {
                label for="new-user-pubkey" { (t::pubkey_label(locale)) }
                textarea name="pubkey" rows="2" cols="60" placeholder=(t::pubkey_optional_placeholder(locale)) id="new-user-pubkey" { (new.map_or("", |form| &form.pubkey)) }
            }
            div class="field wide" {
                label for="new-user-repos" { (t::repos_label(locale)) }
                input name="repos" size="60" value=[new.map(|form| &form.repos)] placeholder="projectA:write,*:read" id="new-user-repos";
            }
            (confirm.field("new-user-reauth", locale))
            p class="wide" { button type="submit" { (t::create_button(locale)) } }
        }
        }
    }
}

/// Every user card, wrapped in a stable `id` so `add_user`/`delete_user`
/// (which change *which* cards exist) can swap just this fragment
/// (`data-async-target="#users-list"`, see `crate::webui::ASYNC_HEADER`'s
/// own doc comment) instead of re-rendering the whole page -- unlike every
/// other action here, which targets the one card it stays contained in.
fn render_users_list(users: &[User], repo_names: &HashMap<Uid, (String, String)>, forms: Forms<'_>) -> Html {
    use gitquarry_i18n::web::auth::users as t;
    html! {
        div id="users-list" {
            @if users.is_empty() {
                div class="empty-state" { div class="empty-state-title" { (t::users_empty_hint(forms.locale)) } }
            }
            @for user in users {
                (render_user(user, repo_names, forms))
            }
        }
    }
}

fn render_user(user: &User, repo_names: &HashMap<Uid, (String, String)>, forms: Forms<'_>) -> Html {
    use gitquarry_i18n::web::auth::users as t;
    let Forms {
        csrf, confirm, locale, ..
    } = forms;
    let typed = |action: &str| forms.typed(action, &user.username);
    let granting = typed("add_repo_perm");
    let picked = granting.map_or("developer", |form| form.perm.as_str());
    html! {
        @let card_target = format!("#user-card-{}", user.username);
        div class="card card-pad user-card" id=(format!("user-card-{}", user.username)) {
            div class="user-head" {
                h4 {
                    (crate::webui::identicon::account_avatar(&user.username, user.avatar_content_type.as_deref()))
                    (user.username)
                    @if let Some(email) = &user.email {
                        " " span class="muted" { (format!("<{email}>")) }
                    }
                    @if user.is_admin {
                        " " span class="badge accent" { (t::admin_label(locale)) }
                    }
                }
                div class="user-actions" {
                    form method="post" action="/_users" class="inline-form" data-async data-async-target=(card_target) data-confirm=(if user.is_admin { t::remove_admin_confirm(locale, &user.username) } else { t::make_admin_confirm(locale, &user.username) }) {
                        (PreEscaped(csrf))
                        input type="hidden" name="user_action" value="toggle_admin";
                        input type="hidden" name="is_admin" value=(if user.is_admin { "0" } else { "1" });
                        input type="hidden" name="username" value=(user.username);
                        (confirm.inline(locale))
                        button type="submit" { (if user.is_admin { t::remove_admin_button(locale) } else { t::make_admin_button(locale) }) }
                    }
                    form method="post" action="/_users" class="inline-form" data-async data-async-target=(card_target) {
                        (PreEscaped(csrf))
                        input type="hidden" name="user_action" value="toggle_federation_moderator";
                        input type="hidden" name="username" value=(user.username);
                        (confirm.inline(locale))
                        button type="submit" {
                            (if user.is_federation_moderator { t::remove_federation_moderator_button(locale) } else { t::make_federation_moderator_button(locale) })
                        }
                    }
                    @if user.totp_enabled {
                        form method="post" action="/_users" class="inline-form" data-async data-async-target=(card_target) data-confirm=(t::disable_totp_confirm(locale, &user.username)) {
                            (PreEscaped(csrf))
                            input type="hidden" name="user_action" value="disable_totp";
                            input type="hidden" name="username" value=(user.username);
                            (confirm.inline(locale))
                            button type="submit" { (t::disable_totp_button(locale)) }
                        }
                    }
                    @if forms.viewer != Some(&user.uid) {
                        form method="post" action="/_users" class="inline-form" data-async data-async-target="#users-list" data-confirm=(t::delete_user_confirm(locale, &user.username)) {
                            (PreEscaped(csrf))
                            input type="hidden" name="user_action" value="delete_user";
                            input type="hidden" name="username" value=(user.username);
                            (confirm.inline(locale))
                            button type="submit" { (t::delete_user_button(locale)) }
                        }
                    }
                }
            }
            div class="user-grid" {
                section class="user-col" {
                    h5 { (t::user_access_heading(locale)) }
                    table class="list" {
                        tr { th { (t::pubkey_label(locale)) } th {} }
                        @if user.pubkeys.is_empty() {
                            tr { td colspan="2" { em { (t::no_keys_hint(locale)) } } }
                        }
                        @for pubkey in &user.pubkeys {
                            @let fp = access::key_fingerprint(pubkey).unwrap_or_else(|_| "?".to_string());
                            tr {
                                td { code { (fp) } }
                                td {
                                    form method="post" action="/_users" class="inline-form" data-async data-async-target=(card_target) data-confirm=(t::remove_pubkey_confirm(locale, &user.username)) {
                                        (PreEscaped(csrf))
                                        input type="hidden" name="user_action" value="remove_pubkey";
                                        input type="hidden" name="username" value=(user.username);
                                        input type="hidden" name="fingerprint" value=(fp);
                                        (confirm.inline(locale))
                                        button type="submit" { (t::delete_button(locale)) }
                                    }
                                }
                            }
                        }
                    }

                    table class="list" {
                        tr { th { (t::repo_label(locale)) } th { (t::permission_label(locale)) } th {} }
                        @if user.repos.is_empty() && user.default_permission.is_none() {
                            tr { td colspan="3" { em { (t::no_repos_hint_before_star(locale)) code { "*" } (t::no_repos_hint_after_star(locale)) } } }
                        }
                        @if let Some(perm) = user.default_permission {
                            (repo_perm_row(user, "*", "*", perm, &card_target, forms))
                        }
                        @for (repo_uid, perm) in &user.repos {
                            @match repo_names.get(repo_uid) {
                                Some((name, label)) => (repo_perm_row(user, label, name, *perm, &card_target, forms)),
                                None => tr { td colspan="3" { em { (gitquarry_i18n::shared::repo::repo_deleted(locale)) } } },
                            }
                        }
                    }

                    form method="post" action="/_users" data-async data-async-target=(card_target) {
                        (PreEscaped(csrf))
                        input type="hidden" name="user_action" value="add_pubkey";
                        input type="hidden" name="username" value=(user.username);
                        input name="pubkey" size="60" value=[typed("add_pubkey").map(|form| &form.pubkey)] placeholder=(t::pubkey_key_placeholder(locale));
                        (confirm.inline(locale))
                        button type="submit" { (t::add_key_button(locale)) }
                    }
                    form method="post" action="/_users" data-async data-async-target=(card_target) {
                        (PreEscaped(csrf))
                        input type="hidden" name="user_action" value="add_repo_perm";
                        input type="hidden" name="username" value=(user.username);
                        input name="repo" size="30" value=[granting.map(|form| &form.repo)] placeholder=(t::repo_field_placeholder(locale));
                        select name="perm" {
                            option value="guest" selected[picked == "guest"] { (t::permission_guest_label(locale)) }
                            option value="reporter" selected[picked == "reporter"] { (t::permission_reporter_label(locale)) }
                            option value="developer" selected[picked == "developer"] { (t::permission_developer_label(locale)) }
                            option value="maintainer" selected[picked == "maintainer"] { (t::permission_maintainer_label(locale)) }
                            option value="owner" selected[picked == "owner"] { (t::permission_owner_label(locale)) }
                        }
                        (confirm.inline(locale))
                        button type="submit" { (t::add_update_repo_button(locale)) }
                    }
                }
                section class="user-col" {
                    h5 { (t::user_account_heading(locale)) }
                    form method="post" action="/_users" data-async data-async-target=(card_target) data-confirm=(t::set_email_confirm(locale, &user.username)) {
                        (PreEscaped(csrf))
                        input type="hidden" name="user_action" value="set_email";
                        input type="hidden" name="username" value=(user.username);
                        input type="email" name="email" size="30" value=(typed("set_email").map_or(user.email.as_deref().unwrap_or(""), |form| &form.email))
                            placeholder=(t::set_email_placeholder(locale));
                        (confirm.inline(locale))
                        button type="submit" { (t::set_email_button(locale)) }
                    }
                    form method="post" action="/_users" data-async data-async-target=(card_target) data-confirm=(t::set_password_confirm(locale, &user.username)) {
                        (PreEscaped(csrf))
                        input type="hidden" name="user_action" value="set_password";
                        input type="hidden" name="username" value=(user.username);
                        input type="password" name="password" size="30" autocomplete="new-password"
                            placeholder=(if user.password_hash.is_some() { t::password_no_changes_placeholder(locale) } else { t::password_none_placeholder(locale) });
                        (confirm.inline(locale))
                        button type="submit" {
                            (if user.password_hash.is_some() { t::change_password_button(locale) } else { t::set_password_button(locale) })
                        }
                    }
                    form method="post" action="/_users" data-async data-async-target=(card_target) {
                        (PreEscaped(csrf))
                        input type="hidden" name="user_action" value="set_storage_quota";
                        input type="hidden" name="username" value=(user.username);
                        input name="storage_quota" size="12" value=[typed("set_storage_quota").map(|form| &form.storage_quota)] placeholder=(t::storage_quota_placeholder(locale));
                        @if let Some(bytes) = user.storage_quota_bytes {
                            span class="muted" { (t::storage_quota_current_prefix(locale)) (gitquarry_domain::commands::repack::human_bytes(bytes)) }
                        }
                        button type="submit" { (t::set_storage_quota_button(locale)) }
                    }
                }
            }
        }
    }
}

/// Every [`Permission`] tier, low to high — shared by [`render_users_page`]'s
/// intro prose (lists them all) and the add-perm `<select>` (offers them
/// all), same split as `auth::web::groups`'s `PERMISSION_TIERS`.
const PERMISSION_TIERS: [Permission; 5] = [
    Permission::Guest,
    Permission::Reporter,
    Permission::Developer,
    Permission::Maintainer,
    Permission::Owner,
];

fn permission_label(perm: Permission, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::auth::users as t;
    match perm {
        Permission::Guest => t::permission_guest_label(locale),
        Permission::Reporter => t::permission_reporter_label(locale),
        Permission::Developer => t::permission_developer_label(locale),
        Permission::Maintainer => t::permission_maintainer_label(locale),
        Permission::Owner => t::permission_owner_label(locale),
    }
}

/// One `<tr>` in a user's repo-permission table — `display` is what's shown
/// (a resolved repo name, or literally `"*"`), `field_value` is what
/// `remove_repo_perm`'s hidden `repo` field submits (the same string for a
/// real repo — the backend re-resolves it to a uid — or `"*"`, handled
/// specially there instead of a repo lookup).
fn repo_perm_row(
    user: &User,
    display: &str,
    field_value: &str,
    perm: Permission,
    card_target: &str,
    forms: Forms<'_>,
) -> Html {
    use gitquarry_i18n::web::auth::users as t;
    let Forms {
        csrf, confirm, locale, ..
    } = forms;
    let perm_label = permission_label(perm, locale);
    html! {
        tr {
            td { code { (display) } }
            td { span class=(crate::webui::permission_badge_class(perm)) { (perm_label) } }
            td {
                form method="post" action="/_users" class="inline-form" data-async data-async-target=(card_target) data-confirm=(t::remove_repo_perm_confirm(locale, &user.username)) {
                    (PreEscaped(csrf))
                    input type="hidden" name="user_action" value="remove_repo_perm";
                    input type="hidden" name="username" value=(user.username);
                    input type="hidden" name="repo" value=(field_value);
                    (confirm.inline(locale))
                    button type="submit" { (t::remove_button(locale)) }
                }
            }
        }
    }
}
