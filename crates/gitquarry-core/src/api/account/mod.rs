//! `/_api/v1/users…`, `/_api/v1/groups…` and `/_api/v1/tokens…` (kb #439):
//! the owner's own account through `profile:*` and `tokens:*`, running their groups
//! through `groups:write`, which is apart from those, and instance
//! administration through `admin_users:*`, `admin_groups:*` and
//! `admin_tokens:*`, each over its own area and all of them only while an
//! instance admin holds them (`ApiPrincipal::may`). Every rule about who may do what is the
//! web UI's own (`auth::domain`, `auth::access`); this module only maps a
//! token's permissions onto it, short of what the web asks to confirm: a role above
//! developer, who is an instance admin, deleting a user or a group.
//!
//! A user, group or token the request may not see answers the same
//! `not_found` as one that doesn't exist, and a malformed uid the same as a
//! missing one. Users are the exception for reading only: a username is
//! public (`/_profile/<name>`), so any `profile:read` token may look one up,
//! and sees nothing else of it.

mod groups;
mod tokens;
mod users;

pub(super) use groups::{
    add_member, create_group, delete_group, list_groups, remove_member, update_group, update_member, view_group,
};
pub(super) use tokens::{edit_token, list_tokens, list_user_tokens, renew_token, revoke_token, view_token};
pub(super) use users::{create_user, delete_user, list_users, update_user, view_user};

use super::auth::ApiPrincipal;
use super::error::{ApiError, ErrorCode};
use super::repos::parse_uid;
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::token_permissions::{Level, Subject, permission_name};
use crate::storage::settings;
use crate::storage::uid::Uid;
use axum::extract::{FromRequestParts, RawPathParams};
use axum::http::request::Parts;
use serde::{Deserialize, Deserializer};
use std::convert::Infallible;

/// The `*_uid` captures of the request path, each `None` when it isn't a
/// uid as `Uid::new` writes one. Never a rejection, so a malformed uid is
/// answered as a missing one, after the token is authenticated.
pub(super) struct PathUids(Vec<(String, Option<Uid>)>);

impl PathUids {
    pub(super) fn get(&self, name: &str) -> Option<Uid> {
        self.0.iter().find(|(n, _)| n == name).and_then(|(_, uid)| uid.clone())
    }
}

impl<S: Send + Sync> FromRequestParts<S> for PathUids {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let uids = RawPathParams::from_request_parts(parts, state)
            .await
            .map(|params| {
                params
                    .iter()
                    .map(|(name, raw)| (name.to_string(), parse_uid(raw)))
                    .collect()
            })
            .unwrap_or_default();
        Ok(PathUids(uids))
    }
}

/// A body field that tells `null` (`Some(None)`, clear it) from absent
/// (`None`, leave it), with `#[serde(default, deserialize_with = "nullable")]`.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

/// A field that is left out or has a value: a `null`, which whoever sends it may
/// mean as "none of it", is refused rather than taken for a field left out.
fn given<'de, T: Deserialize<'de>, D: Deserializer<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// Refuses a request whose token holds neither `own`, over the owner's own,
/// nor `everyones`, over anybody's, at `level`, before anything is looked up.
fn require_any(principal: &ApiPrincipal, own: Subject, everyones: Subject, level: Level) -> Result<(), ApiError> {
    if principal.may(own, level) || principal.may(everyones, level) {
        return Ok(());
    }
    let needed = match (own, level) {
        (Subject::Groups, Level::Write) => return Err(needs_groups_write()),
        (_, Level::Read | Level::Write) => permission_name(own, level),
    };
    Err(ApiError::new(
        ErrorCode::Forbidden,
        format!("this endpoint needs the `{needed}` permission"),
    )
    .with_hint(format!("use a token with `{needed}`, see `GET /_api/v1/whoami`")))
}

fn needs_groups_write() -> ApiError {
    forbidden(
        "managing a group needs the `groups:write` permission",
        "use a token with `groups:write`, or an owner of the group does it on /_groups",
    )
}

fn forbidden(message: &'static str, hint: &'static str) -> ApiError {
    ApiError::new(ErrorCode::Forbidden, message).with_hint(hint)
}

fn invalid(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
}

fn edit_conflict(what: &'static str) -> ApiError {
    ApiError::new(
        ErrorCode::EditConflict,
        format!("the {what} changed while this request ran"),
    )
    .with_hint("read it again and retry under a new Idempotency-Key")
}

/// Whether a new account or top-level group may take `name`, for a dry run and
/// for telling why its creation was refused.
///
/// # Errors
///
/// `taken` if a user, a group or a repo has it, or `already_exists` if a
/// deleted account or group left repos under it.
async fn check_namespace(ctx: &AppContext, name: &str, taken: ApiError) -> Result<(), ApiError> {
    let backend = ctx.backend();
    let (backend, cipher) = (backend.as_ref(), &ctx.cipher);
    let reserved = access::namespace_reserved(backend, cipher, name)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let repo = settings::repo_name_claim(backend, cipher, name)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    if reserved || repo.is_some() {
        return Err(taken);
    }
    if settings::repos_left_under(backend, cipher, name)
        .await
        .map_err(|e| ApiError::internal(&e))?
    {
        return Err(ApiError::new(
            ErrorCode::AlreadyExists,
            format!("a deleted account or group left repos under `{name}`, which the new one would own"),
        )
        .with_hint("pick another name, or have an admin move or purge those repos first"));
    }
    Ok(())
}
