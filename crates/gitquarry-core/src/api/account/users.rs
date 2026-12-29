//! `/_api/v1/users…`: look a user up (any `account:read` token, which sees
//! the username only, as `/_profile/<name>` shows it), read and edit one's
//! own account (`account:*`), and administer every account as `/_users`
//! does (`admin:*`, instance admins only).

use super::{PathUids, edit_conflict, forbidden, invalid, nullable, require_any};
use crate::api::audit;
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::limits;
use crate::api::resource::{Id, IfMatch, Resource, Stamps};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::token_revocations;
use crate::auth::domain::user::{self, NewUser, Preference};
use crate::auth::entities::User;
use crate::auth::token_permissions::{Level, Subject};
use crate::auth::username_lookups::Lookup;
use crate::storage::Cas;
use crate::storage::settings;
use crate::storage::uid::Uid;
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use gitquarry_wire::PartialListing;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// A user's own fields, after the [`Resource`] envelope.
#[derive(Serialize)]
pub(in crate::api) struct UserBody {
    username: String,
    /// `null` unless the request may see the account: its own owner's with
    /// `account:read`, anyone's for an instance admin with `admin:read`.
    account: Option<AccountBody>,
}

/// Never a password hash, a TOTP secret or recovery code, a key or a
/// session epoch: only whether they are set.
#[derive(Serialize)]
struct AccountBody {
    email: Option<String>,
    is_admin: bool,
    is_federation_moderator: bool,
    has_password: bool,
    totp_enabled: bool,
    storage_quota_bytes: Option<u64>,
    preferences: Preferences,
}

/// Each `null` when there is no personal pick.
#[derive(Serialize)]
struct Preferences {
    text_size: Option<String>,
    theme: Option<String>,
    density: Option<String>,
    locale: Option<String>,
    favorites_public: bool,
}

fn pick(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

fn sees_account(principal: &ApiPrincipal, user: &User) -> bool {
    (user.uid == principal.user().uid && principal.may(Subject::Profile, Level::Read))
        || principal.may(Subject::AdminUsers, Level::Read)
}

/// `user` as the request may see it; `uid` is `None` only for a dry run of
/// a create.
fn user_resource(headers: &HeaderMap, principal: &ApiPrincipal, user: &User, uid: Option<&Uid>) -> Resource<UserBody> {
    let account = sees_account(principal, user).then(|| AccountBody {
        email: user.email.clone(),
        is_admin: user.is_admin,
        is_federation_moderator: user.is_federation_moderator,
        has_password: user.password_hash.is_some(),
        totp_enabled: user.totp_enabled,
        storage_quota_bytes: user.storage_quota_bytes,
        preferences: Preferences {
            text_size: pick(&user.text_size_default),
            theme: pick(&user.theme_default),
            density: pick(&user.density_default),
            locale: pick(&user.locale_default),
            favorites_public: user.favorites_public,
        },
    });
    let body = UserBody {
        username: user.username.clone(),
        account,
    };
    let id = uid.map(|uid| (Id::Uid(uid.clone()), path(uid)));
    Resource::new(headers, id, Stamps::default(), None, body)
}

fn path(uid: &Uid) -> String {
    format!("/users/{uid}")
}

fn no_such_user() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such user")
        .with_hint("`GET /_api/v1/users?username=<name>` finds a user's uid")
}

/// The user the path's `user_uid` names; a malformed or unknown uid is the
/// one [`no_such_user`].
pub(super) async fn lookup(ctx: &AppContext, uids: &PathUids) -> Result<User, ApiError> {
    let uid = uids.get("user_uid").ok_or_else(no_such_user)?;
    by_uid(ctx, &uid).await?.ok_or_else(no_such_user)
}

pub(super) async fn by_uid(ctx: &AppContext, uid: &Uid) -> Result<Option<User>, ApiError> {
    access::resolve_user_uid(ctx.backend().as_ref(), &ctx.cipher, uid)
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// `username`'s record and its storage etag, `not_found` once it is gone.
async fn stored(ctx: &AppContext, username: &str) -> Result<(User, Option<String>), ApiError> {
    let (user, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok((user.ok_or_else(no_such_user)?, etag))
}

/// `?username=`, checked at the edge; empty is absent.
fn username_filter(query: Option<&str>) -> Result<Option<String>, ApiError> {
    let mut found = None;
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if key == "username" && !value.is_empty() {
            access::validate_username(&value).map_err(|e| invalid(format!("`username`: {e}")))?;
            found = Some(value.into_owned());
        }
    }
    Ok(found)
}

/// `GET /_api/v1/users[?username=]`: with `username`, a page holding that
/// one user or none, which any `account:read` token may ask for; names that
/// match nobody are limited per account ([`crate::auth::username_lookups`]),
/// except for an instance admin with `admin:read`. Without it, one page of
/// every user in username order, for an instance admin with `admin:read`.
pub(in crate::api) async fn list_users(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Profile, Subject::AdminUsers, Level::Read)?;
    let backend = ctx.backend();
    if let Some(username) = username_filter(uri.query())? {
        let lookup = async { Ok(access::get_user(backend.as_ref(), &ctx.cipher, &username).await?.0) };
        let user = if principal.may(Subject::AdminUsers, Level::Read) {
            lookup.await.map_err(|e| ApiError::internal(&e))?
        } else {
            match ctx.username_lookups.find(&principal.user().username, lookup).await {
                Ok(Lookup::Found(user)) => Some(user),
                Ok(Lookup::Unknown) => None,
                Ok(Lookup::Refused { retry_after }) => return Ok(limits::too_many_unknown_names(retry_after)),
                Err(e) => return Err(ApiError::internal(&e)),
            }
        };
        let items = user
            .iter()
            .map(|user| user_resource(&headers, &principal, user, Some(&user.uid)))
            .collect();
        return Ok(Json(PartialPage {
            page: Page {
                items,
                next_cursor: None,
            },
            unreadable: 0,
        })
        .into_response());
    }
    if !principal.may(Subject::AdminUsers, Level::Read) {
        return Err(forbidden(
            "listing every user is for instance admins",
            "look one user up with `?username=`, or use an admin's token with `admin:read`",
        ));
    }
    let scope = format!("users.list:{}", principal.token().uid);
    let after = page.position(&ctx.cipher, &scope)?;
    // All of them for each page, since every page says how many are damaged.
    let PartialListing {
        items: users,
        unreadable,
    } = access::list_all_users(&backend, &ctx.cipher)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let mut remaining = users
        .iter()
        .filter(|user| after.as_deref().is_none_or(|after| user.username.as_str() > after));
    let mut items = Vec::with_capacity(page.limit().min(users.len()));
    let mut last = None;
    for user in remaining.by_ref().take(page.limit()) {
        last = Some(user.username.as_str());
        items.push(user_resource(&headers, &principal, user, Some(&user.uid)));
    }
    let next_cursor = match (remaining.next(), last) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, last)?),
        _ => None,
    };
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable,
    })
    .into_response())
}

/// `GET /_api/v1/users/{user_uid}`: the user, with an `ETag`; `account` is
/// `null` unless the request may see it.
pub(in crate::api) async fn view_user(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Profile, Subject::AdminUsers, Level::Read)?;
    let user = lookup(&ctx, &uids).await?;
    user_resource(&headers, &principal, &user, Some(&user.uid)).tagged(StatusCode::OK)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    text_size: Option<String>,
    theme: Option<String>,
    density: Option<String>,
    locale: Option<String>,
    favorites_public: Option<bool>,
    is_admin: Option<bool>,
    #[serde(default, deserialize_with = "nullable")]
    storage_quota_bytes: Option<Option<u64>>,
}

impl UpdateBody {
    fn preferences(&self) -> impl Iterator<Item = Preference<'_>> {
        [
            self.text_size.as_deref().map(Preference::TextSize),
            self.theme.as_deref().map(Preference::Theme),
            self.density.as_deref().map(Preference::Density),
            self.locale.as_deref().map(Preference::Locale),
        ]
        .into_iter()
        .flatten()
    }

    fn touches_preferences(&self) -> bool {
        self.preferences().next().is_some() || self.favorites_public.is_some()
    }
}

/// `PATCH /_api/v1/users/{user_uid}`: the fields given, the rest left as
/// they are. The preferences (`text_size`, `theme`, `density`, `locale`,
/// `favorites_public`, as `/_account/appearance` and the favorites page set
/// them) only on the owner's own account, with `account:write`; `is_admin`
/// and `storage_quota_bytes` (`null` clears it) only for an instance admin
/// with `admin:write`, as `/_users` sets them. An admin never revokes their
/// own `is_admin` here, so the instance always keeps the admin making the
/// change.
pub(in crate::api) async fn update_user(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Profile, Subject::AdminUsers, Level::Write)?;
    let target = lookup(&ctx, &uids).await?;
    let own = target.uid == principal.user().uid && principal.may(Subject::Profile, Level::Write);
    let admin = principal.may(Subject::AdminUsers, Level::Write);
    if !own && !admin {
        return Err(forbidden(
            "another user's account is for instance admins",
            "use an admin's token with `admin:write`",
        ));
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: UpdateBody = parse(&body)?;
            if body.touches_preferences() && !own {
                return Err(forbidden(
                    "preferences are changed only by the account's owner, with `account:write`",
                    "leave the preference fields out",
                ));
            }
            if (body.is_admin.is_some() || body.storage_quota_bytes.is_some()) && !admin {
                return Err(forbidden(
                    "`is_admin` and `storage_quota_bytes` are for instance admins",
                    "use an admin's token with `admin:write`",
                ));
            }
            if body.is_admin == Some(false) && target.uid == principal.user().uid {
                return Err(forbidden(
                    "an admin can't revoke their own admin role through the API",
                    "another admin does it, on /_users or with their own token",
                ));
            }
            let (current, etag) = stored(ctx, &target.username).await?;
            if current.uid != target.uid {
                return Err(no_such_user());
            }
            if if_match.is_given() {
                if_match.check(&user_resource(headers, principal, &current, Some(&current.uid)).etag()?)?;
            }
            let mut user = current;
            for preference in body.preferences() {
                user::set_preference(&mut user, preference, Locale::DEFAULT).map_err(|e| invalid(e.to_string()))?;
            }
            if let Some(public) = body.favorites_public {
                user.favorites_public = public;
            }
            if let Some(is_admin) = body.is_admin {
                user.is_admin = is_admin;
            }
            if let Some(quota) = body.storage_quota_bytes {
                user.storage_quota_bytes = quota;
            }
            if mode == Mode::Apply {
                match access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref())
                    .await
                    .map_err(|e| ApiError::internal(&e))?
                {
                    Cas::Ok => record_update(ctx, principal, &body, &user).await,
                    Cas::Conflict => return Err(edit_conflict("user")),
                }
            }
            let answer = user_resource(headers, principal, &user, Some(&user.uid));
            match mode {
                Mode::Apply => answer.tagged(StatusCode::OK),
                Mode::DryRun => Ok(Json(answer).into_response()),
            }
        })
        .await;
    Ok(response)
}

/// One audit event per kind of change, named as `/_users` names its own.
async fn record_update(ctx: &AppContext, principal: &ApiPrincipal, body: &UpdateBody, user: &User) {
    let target = user.username.as_str();
    if body.touches_preferences() {
        audit::record_account(ctx, principal, "user.set_preferences", target, None).await;
    }
    if let Some(is_admin) = body.is_admin {
        let detail = Some(format!("is_admin={is_admin}"));
        audit::record_account(ctx, principal, "user.set_admin", target, detail).await;
    }
    if let Some(quota) = body.storage_quota_bytes {
        let detail = Some(quota.map_or_else(|| "unlimited".to_string(), |bytes| bytes.to_string()));
        audit::record_account(ctx, principal, "user.set_storage_quota", target, detail).await;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    username: String,
    email: Option<String>,
    /// `false` when absent.
    is_admin: Option<bool>,
    /// One OpenSSH public key line.
    pubkey: Option<String>,
}

fn taken() -> ApiError {
    ApiError::new(
        ErrorCode::AlreadyExists,
        "that username, email or key is already taken by a user, a group or a repo",
    )
    .with_hint("pick another username, or leave the email or key out")
}

/// `POST /_api/v1/users`: a new account, as `/_users` adds one, for an
/// instance admin with `admin:write`. It has no password: the user signs in
/// with the key given here, or an admin sets one on `/_users`.
pub(in crate::api) async fn create_user(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    if !principal.may(Subject::AdminUsers, Level::Write) {
        return Err(forbidden(
            "creating a user is for instance admins",
            "use an admin's token with `admin:write`",
        ));
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: CreateBody = parse(&body)?;
            access::validate_username(&body.username).map_err(|e| invalid(format!("`username`: {e}")))?;
            let email = body
                .email
                .as_deref()
                .map(validate::validate_secondary_email)
                .transpose()
                .map_err(|e| invalid(format!("`email`: {e}")))?;
            let pubkey = body.pubkey.as_deref().map(str::trim);
            if let Some(key) = pubkey {
                access::key_fingerprint(key).map_err(|e| invalid(format!("`pubkey`: {e}")))?;
            }
            let backend = ctx.backend();
            if let Some(email) = &email
                && access::resolve_by_secondary_email(backend.as_ref(), &ctx.cipher, email)
                    .await
                    .map_err(|e| ApiError::internal(&e))?
                    .is_some()
            {
                return Err(taken());
            }
            let is_admin = body.is_admin.unwrap_or(false);
            if mode == Mode::DryRun {
                let reserved = access::namespace_reserved(backend.as_ref(), &ctx.cipher, &body.username)
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
                let repo = settings::repo_name_claim(backend.as_ref(), &ctx.cipher, &body.username)
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
                if reserved || repo.is_some() {
                    return Err(taken());
                }
                // The real create finds these as conflicts of its transaction.
                if let Some(email) = &email
                    && access::resolve_by_email(backend.as_ref(), &ctx.cipher, email)
                        .await
                        .map_err(|e| ApiError::internal(&e))?
                        .is_some()
                {
                    return Err(taken());
                }
                if let Some(key) = pubkey {
                    let fingerprint = access::key_fingerprint(key).map_err(|e| ApiError::internal(&e))?;
                    if access::resolve_by_fingerprint(backend.as_ref(), &ctx.cipher, &fingerprint)
                        .await
                        .map_err(|e| ApiError::internal(&e))?
                        .is_some()
                    {
                        return Err(taken());
                    }
                }
                let preview = User {
                    username: body.username.clone(),
                    email,
                    is_admin,
                    ..User::default()
                };
                return Ok(Json(user_resource(headers, principal, &preview, None)).into_response());
            }
            let new_user = NewUser {
                username: &body.username,
                email,
                pubkey,
                password_plain: None,
                is_admin,
                repos_field: "",
                locale: Locale::DEFAULT,
            };
            let mut revoked = Vec::new();
            let created = user::create(ctx, new_user, &mut revoked).await;
            record_revocations(ctx, principal, &body.username, &revoked, created.as_ref().err()).await;
            let _ = created.map_err(|e| ApiError::internal(&e))?.ok_or_else(taken)?;
            let (user, _) = stored(ctx, &body.username).await?;
            audit::record_account(
                ctx,
                principal,
                "user.add_user",
                &user.username,
                Some(format!("is_admin={is_admin}")),
            )
            .await;
            let answer = user_resource(headers, principal, &user, Some(&user.uid));
            Ok((
                StatusCode::CREATED,
                [(header::LOCATION, format!("{}{}", crate::api::PREFIX, path(&user.uid)))],
                Json(answer),
            )
                .into_response())
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// `DELETE /_api/v1/users/{user_uid}`: deletes the account as `/_users`
/// does (`domain::user::delete`), for an instance admin with
/// `admin:write`, and answers it as it was. Never the caller's own account,
/// so the instance keeps the admin making the change.
pub(in crate::api) async fn delete_user(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Profile, Subject::AdminUsers, Level::Write)?;
    let target = lookup(&ctx, &uids).await?;
    if !principal.may(Subject::AdminUsers, Level::Write) {
        return Err(forbidden(
            "deleting a user is for instance admins",
            "use an admin's token with `admin:write`",
        ));
    }
    if target.uid == principal.user().uid {
        return Err(forbidden(
            "an admin can't delete their own account through the API",
            "another admin does it, on /_users or with their own token",
        ));
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let answer = user_resource(headers, principal, &target, Some(&target.uid));
            if_match.check(&answer.etag()?)?;
            if mode == Mode::Apply {
                let kept = match user::delete(ctx, &target.username).await {
                    Ok(()) => None,
                    Err(e) => {
                        record_revocations(ctx, principal, &target.username, &[], Some(&e)).await;
                        Some(kept_after_delete(&e).ok_or_else(|| ApiError::internal(&e))?)
                    }
                };
                audit::record_account(ctx, principal, "user.delete_user", &target.username, None).await;
                if let Some(kept) = kept {
                    return Err(kept);
                }
            }
            Ok(Json(answer).into_response())
        })
        .await;
    Ok(response)
}

/// Audits what creating or deleting `owner` did to their federation tokens; see
/// [`token_revocations::to_audit`].
async fn record_revocations(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    owner: &str,
    revoked: &[Uid],
    failure: Option<&anyhow::Error>,
) {
    for entry in token_revocations::to_audit(owner, revoked, failure) {
        audit::record_account(ctx, principal, entry.action, &entry.target, Some(entry.detail)).await;
    }
}

/// The answer to a delete that left something behind in the bucket, `None` if
/// the user wasn't deleted.
fn kept_after_delete(e: &anyhow::Error) -> Option<ApiError> {
    let (message, hint) = if e.is::<user::AvatarImageKept>() {
        (
            "the user was deleted, but the bucket kept their avatar image",
            "an operator deletes it with `gitquarry fsck --apply`; the server log says why it stayed",
        )
    } else if e.is::<user::ArchivedCredentialsKept>() {
        (
            "the user was deleted, but the bucket kept a sealed copy of deleted credentials",
            "an operator purges it with `gitquarry fsck --archived-credentials --apply`; the server log says why it stayed",
        )
    } else {
        return None;
    };
    Some(ApiError::new(ErrorCode::Internal, message).with_hint(hint))
}
