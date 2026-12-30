//! The only place a request's identity is read; the contract it implements
//! is in [`super`]'s module doc.

use super::error::{ApiError, ErrorCode};
use crate::error::Refused;
use crate::state::ArtifactsState;
use crate::validate::validate_owner_uid;
use axum::http::HeaderMap;
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::{
    CALLER_HEADER, CALLER_TOKEN_HEADER, NAMESPACE_HEADER, NamespaceOwner, NamespacePermissionRequest, OWNER_HEADER,
    PermissionLevel,
};

/// Downloading needs read access to the namespace, as cloning its repos does.
pub(crate) const READ: PermissionLevel = PermissionLevel::Reporter;
/// Publishing needs what pushing to the namespace's repos needs.
pub(crate) const PUBLISH: PermissionLevel = PermissionLevel::Developer;
/// Deleting needs more than publishing: it can't be undone, it takes other
/// members' versions too, and deleting a package lets any namespace take its
/// name. It is the tier that changes a repo's settings.
const DELETE: PermissionLevel = PermissionLevel::Maintainer;

pub(crate) struct Caller {
    username: Option<String>,
    /// [`CALLER_TOKEN_HEADER`], for core: what it may do, and the audit trail.
    pub(crate) token: Option<Uid>,
    /// The namespace the request addresses: the one a new package is
    /// published under, and the one an existing package must belong to.
    pub(crate) owner: NamespaceOwner,
    /// [`NAMESPACE_HEADER`] as sent, still percent-encoded; `None` when the
    /// header is missing, empty or not visible ASCII. Only publishes read it,
    /// so reads behave as they did before the header existed.
    namespace: Option<String>,
}

impl Caller {
    /// # Errors
    ///
    /// 401 when the request lacks the internal token: the router's layer
    /// already refuses those, and this check keeps the headers untrusted even
    /// on a route mounted outside it. 400 for a missing or malformed owner,
    /// or a malformed caller or token, which core's proxy should never forward.
    pub(crate) fn from_headers(headers: &HeaderMap, state: &ArtifactsState) -> Result<Self, ApiError> {
        if !state.accepted_tokens.matches(headers) {
            return Err(ApiError::new(
                ErrorCode::Unauthenticated,
                "missing or invalid internal token",
            ));
        }
        let owner = headers
            .get(OWNER_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<NamespaceOwner>().ok())
            .ok_or_else(|| ApiError::new(ErrorCode::InvalidParameter, "missing or invalid package namespace"))?;
        let (NamespaceOwner::User(uid) | NamespaceOwner::Group(uid)) = &owner;
        validate_owner_uid(uid.as_str()).map_err(|e| ApiError::invalid(&e))?;
        let username = match headers.get(CALLER_HEADER) {
            None => None,
            Some(raw) => Some(
                raw.to_str()
                    .ok()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| ApiError::new(ErrorCode::InvalidParameter, "invalid caller identity"))?
                    .to_string(),
            ),
        };
        // Without one the caller is a session, which a token's limits don't hold:
        // one that can't be read must not pass for none.
        let token = match headers.get(CALLER_TOKEN_HEADER) {
            None => None,
            Some(raw) => Some(
                raw.to_str()
                    .ok()
                    .filter(|uid| !uid.is_empty())
                    .map(|uid| Uid::from(uid.to_string()))
                    .ok_or_else(|| ApiError::new(ErrorCode::InvalidParameter, "invalid caller token"))?,
            ),
        };
        let namespace = headers
            .get(NAMESPACE_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        Ok(Caller {
            username,
            token,
            owner,
            namespace,
        })
    }

    /// The name of the namespace a publish goes through, in the canonical
    /// percent-encoding [`NAMESPACE_HEADER`] documents. Every publish route
    /// asks for it before reading the body, so a proxy that predates the
    /// header fails closed instead of publishing past the scope rule.
    ///
    /// # Errors
    ///
    /// 400 when core's proxy sent no usable header.
    pub(crate) fn publish_namespace(&self) -> Result<&str, ApiError> {
        self.namespace.as_deref().ok_or_else(|| {
            ApiError::new(ErrorCode::InvalidParameter, "missing package namespace name")
                .with_hint("gitquarry-core and gitquarry-artifacts must run the same release")
        })
    }

    /// Asks core whether the caller holds `level` over [`Self::owner`] and
    /// returns their username if so. Core decides; nothing here grants
    /// access on its own.
    ///
    /// # Errors
    ///
    /// 401 for an anonymous caller (anonymous reads of public packages wait
    /// for package visibility, which doesn't exist yet), 403 when core says
    /// no, 502 when core can't be asked.
    pub(crate) async fn authorize(&self, state: &ArtifactsState, level: PermissionLevel) -> Result<&str, ApiError> {
        let username = self.username()?;
        if self.holds(state, username, level).await? {
            Ok(username)
        } else {
            Err(ApiError::new(
                ErrorCode::Forbidden,
                "you don't have access to this package namespace",
            ))
        }
    }

    /// [`Self::authorize`] for [`PUBLISH`], as the guard of a publish whose
    /// blobs took a while to store.
    ///
    /// # Errors
    ///
    /// [`Refused::AccessLost`], or core can't be asked.
    pub(crate) async fn still_publishes(&self, state: &ArtifactsState, username: &str) -> anyhow::Result<()> {
        let request = self.permission_request(username, PUBLISH);
        if state.core.namespace_permission(&request).await? {
            Ok(())
        } else {
            Err(Refused::AccessLost.into())
        }
    }

    /// [`Self::authorize`] for [`DELETE`], except that a caller who can't
    /// even read the namespace gets the 404 of a package that doesn't exist.
    pub(crate) async fn authorize_delete(&self, state: &ArtifactsState) -> Result<&str, ApiError> {
        let username = self.username()?;
        if self.holds(state, username, DELETE).await? {
            Ok(username)
        } else if self.holds(state, username, READ).await? {
            Err(ApiError::new(
                ErrorCode::Forbidden,
                "deleting packages needs the maintainer role in this namespace",
            )
            .with_hint("ask a maintainer or an owner of the namespace"))
        } else {
            Err(ApiError::refused(&Refused::NoSuchPackage))
        }
    }

    fn username(&self) -> Result<&str, ApiError> {
        self.username.as_deref().ok_or_else(|| {
            ApiError::new(ErrorCode::Unauthenticated, "authentication required")
                .with_hint("log in to gitquarry or send a personal access token")
        })
    }

    async fn holds(&self, state: &ArtifactsState, username: &str, level: PermissionLevel) -> Result<bool, ApiError> {
        let request = self.permission_request(username, level);
        Ok(state.core.namespace_permission(&request).await?)
    }

    fn permission_request(&self, username: &str, level: PermissionLevel) -> NamespacePermissionRequest {
        NamespacePermissionRequest {
            username: username.to_string(),
            token: self.token.clone(),
            owner: self.owner.clone(),
            require: level,
        }
    }
}
