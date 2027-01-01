//! DTOs crossing the `gitquarry-artifacts` -> `gitquarry-core` loopback
//! boundary (`docs/artifacts-concept.md`). Core deserializes them on its
//! `/_internal/artifacts/*` routes and converts to its own `OwnerRef` and
//! `Permission`, which stay single-sourced in core: these only fix the JSON
//! both binaries agree on.

use crate::Uid;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Username of the caller core authenticated (session, PAT or password),
/// set by core's `/_packages/*` proxy on the request it forwards to
/// artifacts; absent for an anonymous caller. Artifacts honours it only on
/// a request that also carries the internal token, so the proxy must drop
/// any copy the client sent. See `gitquarry_artifacts::web` for the whole
/// contract.
pub const CALLER_HEADER: &str = "x-gitquarry-caller";

/// Uid of the account [`CALLER_HEADER`] names, on every request that carries
/// that one. The name may be another account's by the time artifacts asks
/// about the caller again, so artifacts sends it back in
/// [`NamespacePermissionRequest::user_uid`] and refuses a caller without it.
/// Same trust rule as [`CALLER_HEADER`].
pub const CALLER_UID_HEADER: &str = "x-gitquarry-caller-uid";

/// Uid of the API token the caller authenticated with, absent for a session.
/// Artifacts only hands it back, in [`NamespacePermissionRequest::token`] and
/// [`PackageRemovalReport::token`]. Same trust rule as [`CALLER_HEADER`].
pub const CALLER_TOKEN_HEADER: &str = "x-gitquarry-caller-token";

/// The namespace the request's URL addresses, resolved by core's proxy to
/// a [`NamespaceOwner`] and sent in its [`fmt::Display`] form
/// (`user:<uid>`, `group:<uid>`). Same trust rule as [`CALLER_HEADER`].
pub const OWNER_HEADER: &str = "x-gitquarry-owner";

/// The name of the namespace the request's URL addresses, the one
/// [`OWNER_HEADER`] was resolved from: core's proxy decodes the URL segment,
/// validates it and sends it again percent-encoded, every byte outside
/// RFC 3986's unreserved set (`A-Z a-z 0-9 - . _ ~`) as `%XX`, so a nested
/// group's `/` arrives as `%2F`. That encoding is canonical: one name has
/// exactly one encoded form. Artifacts needs it on publish routes, where an
/// npm scope must name the namespace it is published through, and refuses
/// a publish without it. Same trust rule as [`CALLER_HEADER`].
pub const NAMESPACE_HEADER: &str = "x-gitquarry-namespace";

/// The public URL clients reach artifacts' `/_packages/npm` through
/// (scheme, host and path, no trailing slash), which npm needs to build
/// absolute tarball URLs from. Same trust rule as [`CALLER_HEADER`].
pub const NPM_REGISTRY_URL_HEADER: &str = "x-gitquarry-npm-registry-url";

/// The namespace a package is published under. Same JSON as core's
/// `storage::entities::OwnerRef` (`{"kind":"user","uid":"..."}`), so core can
/// read it straight into that type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "uid", rename_all = "lowercase")]
pub enum NamespaceOwner {
    User(Uid),
    Group(Uid),
}

impl fmt::Display for NamespaceOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NamespaceOwner::User(uid) => write!(f, "user:{uid}"),
            NamespaceOwner::Group(uid) => write!(f, "group:{uid}"),
        }
    }
}

/// The error of parsing a [`NamespaceOwner`] that isn't `user:<uid>` or
/// `group:<uid>`. Says nothing about the uid's shape, which the receiving
/// side validates.
#[derive(Debug)]
pub struct InvalidNamespaceOwner;

impl fmt::Display for InvalidNamespaceOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid namespace owner (expected \"user:<uid>\" or \"group:<uid>\")")
    }
}

impl std::error::Error for InvalidNamespaceOwner {}

impl FromStr for NamespaceOwner {
    type Err = InvalidNamespaceOwner;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.split_once(':') {
            Some(("user", uid)) if !uid.is_empty() => Ok(NamespaceOwner::User(Uid::from(uid.to_string()))),
            Some(("group", uid)) if !uid.is_empty() => Ok(NamespaceOwner::Group(Uid::from(uid.to_string()))),
            _ => Err(InvalidNamespaceOwner),
        }
    }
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

/// `POST /_internal/artifacts/namespace-permission`: does the account `user_uid`,
/// while `username` is its name and through `token` if there is one, hold at least
/// `require` over `owner`? Core makes the decision; artifacts never receives the
/// user's actual permission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamespacePermissionRequest {
    pub username: String,
    /// [`CALLER_UID_HEADER`] of the request being decided. Has no
    /// `#[serde(default)]` on purpose: without it only the name would count.
    pub user_uid: Uid,
    /// [`CALLER_TOKEN_HEADER`] of the request being decided; `None` for a session.
    #[serde(default)]
    pub token: Option<Uid>,
    pub owner: NamespaceOwner,
    pub require: PermissionLevel,
}

/// `ok` has no `#[serde(default)]` on purpose: a body without it must fail
/// to parse rather than read as a decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamespacePermissionResponse {
    pub ok: bool,
}

/// How a delete answers for a package or version that doesn't exist, and for
/// one in a namespace the caller can't read, word for word on both sides of
/// the loopback: any difference would tell the two apart.
pub const NO_SUCH_PACKAGE: &str = "no such package or version";
pub const NO_SUCH_PACKAGE_HINT: &str =
    "check the namespace, the package name and the version, and that you can read that namespace";

/// What deleting a version or a package removed, or with `?dry_run=true`
/// would remove: artifacts' answer on `DELETE /_internal/packages/...`, which
/// core passes on to `/_api/v1` clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageRemoval {
    pub format: String,
    pub name: String,
    pub versions: Vec<String>,
    /// Whether the package itself is gone, and its name free to take.
    pub package_removed: bool,
    /// What the owner's quota usage went down by; `None` for a dry run,
    /// since it depends on what else uses the files.
    pub freed_bytes: Option<u64>,
}

/// `POST /_internal/artifacts/package-removal`: for core's audit trail, after
/// artifacts deleted something for `username`. Artifacts reports it rather
/// than core recording the request it forwarded, because the delete goes on
/// when the client, or core itself, stops waiting for the answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageRemovalReport {
    pub username: String,
    /// [`CALLER_TOKEN_HEADER`] of the request that asked for the delete.
    #[serde(default)]
    pub token: Option<Uid>,
    pub owner: NamespaceOwner,
    pub removal: PackageRemoval,
    /// `false` when the delete failed after removing what `removal` lists.
    pub complete: bool,
}
