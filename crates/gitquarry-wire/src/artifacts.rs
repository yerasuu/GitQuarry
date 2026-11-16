//! DTOs crossing the `gitquarry-artifacts` -> `gitquarry-core` loopback
//! boundary (`docs/artifacts-concept.md`). Core deserializes them on its
//! `/_internal/artifacts/*` routes and converts to its own `OwnerRef` and
//! `Permission`, which stay single-sourced in core: these only fix the JSON
//! both binaries agree on.

use crate::Uid;
use serde::{Deserialize, Serialize};

/// The namespace a package is published under. Same JSON as core's
/// `storage::entities::OwnerRef` (`{"kind":"user","uid":"..."}`), so core can
/// read it straight into that type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "uid", rename_all = "lowercase")]
pub enum NamespaceOwner {
    User(Uid),
    Group(Uid),
}

/// The minimum tier the caller must hold. Same lowercase names as core's
/// `auth::entities::Permission`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionLevel {
    Guest,
    Reporter,
    Developer,
    Maintainer,
    Owner,
}

/// `POST /_internal/artifacts/namespace-permission`: does `username` hold at
/// least `require` over `owner`? Core makes the decision; artifacts never
/// receives the user's actual permission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamespacePermissionRequest {
    pub username: String,
    pub owner: NamespaceOwner,
    pub require: PermissionLevel,
}

/// `ok` has no `#[serde(default)]` on purpose: a body without it must fail
/// to parse rather than read as a decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamespacePermissionResponse {
    pub ok: bool,
}
