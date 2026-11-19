//! The only place a request's identity is read; the contract it implements
//! is in [`super`]'s module doc.

use super::error::{ApiError, ErrorCode};
use crate::state::ArtifactsState;
use crate::validate::validate_owner_uid;
use axum::http::HeaderMap;
use gitquarry_wire::artifacts::{
    CALLER_HEADER, NAMESPACE_HEADER, NamespaceOwner, NamespacePermissionRequest, OWNER_HEADER, PermissionLevel,
};
use gitquarry_wire::ipc::token_matches;

/// Downloading needs read access to the namespace, as cloning its repos does.
pub(crate) const READ: PermissionLevel = PermissionLevel::Reporter;
/// Publishing needs what pushing to the namespace's repos needs.
pub(crate) const PUBLISH: PermissionLevel = PermissionLevel::Developer;

pub(crate) struct Caller {
    username: Option<String>,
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
    /// which core's proxy should never forward.
    pub(crate) fn from_headers(headers: &HeaderMap, state: &ArtifactsState) -> Result<Self, ApiError> {
        if !token_matches(headers, &state.internal_token) {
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
        let namespace = headers
            .get(NAMESPACE_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        Ok(Caller {
            username,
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
        let Some(username) = self.username.as_deref() else {
            return Err(ApiError::new(ErrorCode::Unauthenticated, "authentication required")
                .with_hint("log in to gitquarry or send a personal access token"));
        };
        let request = NamespacePermissionRequest {
            username: username.to_string(),
            owner: self.owner.clone(),
            require: level,
        };
        if state.core.namespace_permission(&request).await? {
            Ok(username)
        } else {
            Err(ApiError::new(
                ErrorCode::Forbidden,
                "you don't have access to this package namespace",
            ))
        }
    }
}
