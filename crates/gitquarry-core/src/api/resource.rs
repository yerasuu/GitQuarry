//! The shape every `/_api/v1` resource body shares (kb #427), what the
//! caller may do with it (kb #431) and its version for conditional writes
//! (kb #429), so a client reads identity, access and freshness the same way
//! on every resource.
//!
//! A handler builds a [`Resource`] around its own body, answers a read with
//! [`Resource::tagged`] (which sets `ETag`), and checks an [`IfMatch`]
//! against the current resource's [`Resource::etag`] before a `PATCH` or
//! `DELETE` writes. The tag hashes the exact body a `GET` by the same token
//! answers, so it is strong in the RFC 9110 sense: equal tags, equal bytes.

use super::error::{ApiError, ErrorCode};
use crate::auth::entities::Permission;
use crate::client_url;
use crate::storage::uid::Uid;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fmt::Write;

/// What a caller may do on a resource, each needing a tier of permission
/// on its repo. [`Self::needs`] is both what an endpoint passes to
/// `ApiPrincipal::require` and what [`can`] lists, so the list never
/// promises what the endpoint then refuses.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    /// See it: `GET`.
    Read,
    /// Change its content: push, merge requests, releases.
    Write,
    /// Change its settings: `PATCH` of the repo.
    Admin,
}

impl Operation {
    const ALL: [Operation; 3] = [Operation::Read, Operation::Write, Operation::Admin];

    pub fn needs(self) -> Permission {
        match self {
            Operation::Read => Permission::Reporter,
            Operation::Write => Permission::Developer,
            Operation::Admin => Permission::Maintainer,
        }
    }
}

/// The operations `permission` (the request's effective one, owner's
/// capped by the token's ceiling) allows; none without one.
pub fn can(permission: Option<Permission>) -> Vec<Operation> {
    Operation::ALL
        .into_iter()
        .filter(|op| permission >= Some(op.needs()))
        .collect()
}

/// When a resource was made and last changed, as the entity stores them
/// (RFC 3339 UTC, `YYYY-MM-DDTHH:MM:SSZ`); `None` where nothing records it.
#[derive(Debug, Default)]
pub struct Stamps {
    pub created: Option<String>,
    pub updated: Option<String>,
}

/// What the envelope's `uid` holds: the resource's minted [`Uid`], or, for
/// one that has none, what it is known by in its repo: a merge request's
/// number, a release's tag, a branch's or tag's name, a commit's sha.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Id {
    Uid(Uid),
    Number(u64),
    Tag(String),
    Ref(String),
    Sha(String),
}

/// One resource as every endpoint answers it: `uid`, `url`, `created_at`,
/// `updated_at`, `permission` and `can` first, then the resource's own
/// fields. `uid` and `url` are `null` only for a dry run of a create, before
/// a uid is minted; `url` is also `null` without a `Host` to build it from.
/// `permission` is `null` (and `can` empty) when the token names no repo the
/// resource lives in, as for a repo it just created.
#[derive(Debug, Serialize)]
pub struct Resource<T> {
    uid: Option<Id>,
    url: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    permission: Option<Permission>,
    can: Vec<Operation>,
    #[serde(flatten)]
    body: T,
}

impl<T: Serialize> Resource<T> {
    /// `id` is the resource's id and its path under [`super::PREFIX`]
    /// (`/repos/<uid>`), from which `url` is made absolute with the
    /// request's own `Host` and `X-Forwarded-Proto`.
    pub fn new(
        headers: &HeaderMap,
        id: Option<(Id, String)>,
        stamps: Stamps,
        permission: Option<Permission>,
        body: T,
    ) -> Self {
        let (uid, url) = match id {
            Some((uid, path)) => {
                let url = client_url::base_url(headers).map(|base| format!("{base}{}{path}", super::PREFIX));
                (Some(uid), url)
            }
            None => (None, None),
        };
        Resource {
            uid,
            url,
            created_at: stamps.created,
            updated_at: stamps.updated,
            permission,
            can: can(permission),
            body,
        }
    }

    /// Takes `write` out of `can`, for a resource whose `permission` is a tier
    /// that says more than the token may write.
    pub(in crate::api) fn without_write(&mut self) {
        self.can.retain(|op| !matches!(op, Operation::Write));
    }

    fn encode(&self) -> Result<(Vec<u8>, String), ApiError> {
        let bytes = serde_json::to_vec(self).map_err(|e| ApiError::internal(&anyhow::Error::new(e)))?;
        let digest = Sha256::digest(&bytes);
        let mut tag = String::with_capacity(34);
        tag.push('"');
        for b in &digest[..16] {
            let _ = write!(tag, "{b:02x}");
        }
        tag.push('"');
        Ok((bytes, tag))
    }

    /// The strong entity tag, quoted, of the body [`Self::tagged`] sends.
    ///
    /// # Errors
    ///
    /// `internal` if the body can't be serialized.
    pub fn etag(&self) -> Result<String, ApiError> {
        self.encode().map(|(_, tag)| tag)
    }

    /// The body as JSON with its `ETag`.
    ///
    /// # Errors
    ///
    /// `internal` if the body can't be serialized.
    pub fn tagged(&self, status: StatusCode) -> Result<Response, ApiError> {
        let (bytes, tag) = self.encode()?;
        let tag = HeaderValue::from_str(&tag).map_err(|e| ApiError::internal(&anyhow::Error::new(e)))?;
        Ok((
            status,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                (header::ETAG, tag),
            ],
            bytes,
        )
            .into_response())
    }
}

/// `If-Match` (RFC 9110 section 13.1.1), optional: without it a write
/// applies to whatever is current, as it always has; with it, only to the
/// version the client last read. Checked inside `WriteRequest::run`, so a
/// retry under the same `Idempotency-Key` replays the first answer instead
/// of failing against the version that answer made.
#[derive(Debug)]
pub struct IfMatch(Option<String>);

impl IfMatch {
    /// Whether the request sent one, so a handler can skip building the
    /// current resource when it didn't.
    pub fn is_given(&self) -> bool {
        self.0.is_some()
    }

    /// The header as sent, for a write whose store checks the version
    /// itself instead of [`Self::check`] comparing it here.
    pub fn sent(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// Passes when no `If-Match` was sent, it is `*` (the resource exists,
    /// which the caller has checked by building it), or one of its tags is
    /// `current` by strong comparison; a weak `W/` tag never matches.
    ///
    /// # Errors
    ///
    /// `precondition_failed` otherwise.
    pub fn check(&self, current: &str) -> Result<(), ApiError> {
        let Some(raw) = &self.0 else {
            return Ok(());
        };
        let matched = raw.trim() == "*" || raw.split(',').map(str::trim).any(|tag| tag == current);
        if matched {
            Ok(())
        } else {
            Err(ApiError::new(
                ErrorCode::PreconditionFailed,
                "the resource changed since the version `If-Match` names; nothing was written",
            ))
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for IfMatch {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .headers
            .get(header::IF_MATCH)
            .map(|value| {
                value.to_str().map(str::to_string).map_err(|_| {
                    ApiError::new(ErrorCode::InvalidParameter, "the `If-Match` header is not valid")
                        .with_hint("send back the `ETag` a GET answered, quotes included")
                })
            })
            .transpose()
            .map(IfMatch)
    }
}
