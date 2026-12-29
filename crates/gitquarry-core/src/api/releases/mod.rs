//! `/_api/v1/repos/{uid}/releases[/{tag}[/assets[/{name}]]]` (kb #418, kb
//! #426): releases and their asset files for an agent or the `gq` CLI, over
//! the same `domain::release` the web UI's `/_releases/*` forms call.
//!
//! The collection lists (`GET`) and creates (`POST`); one release is read
//! (`GET`, with an `ETag`), edited (`PATCH`) and deleted (`DELETE`, both
//! taking `If-Match`) at its tag; its assets are uploaded (`POST`) to
//! `assets` and downloaded or deleted at their name. A tag or asset name is
//! one path segment, so a tag holding `/` (`v1/rc1`) is sent as `v1%2Frc1`;
//! a malformed one answers as a missing one. A release has no uid: its
//! envelope's `uid` is its tag.
//!
//! Reads need `repo:read`; a draft, and its assets, exist only for a
//! request that could publish it. Every write needs `Developer` from the
//! token and its owner both, the permission the web UI's forms need. A
//! token confined to paths in the repo gets none of these: a release spans
//! the tree.

mod assets;
mod read;
mod write;

pub(super) use assets::{delete_asset, download, upload};
pub(super) use read::{list, view};
pub(super) use write::{create, delete, edit};

use super::audit;
use super::auth::{ApiPrincipal, Area};
use super::error::{ApiError, ErrorCode};
use super::repos::{RepoUid, Target, archived, repo};
use super::resource::{Id, Operation, Resource, Stamps};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::release::{self, Rejection, RejectionKind};
use crate::storage::remote::{AssetMeta, ReleaseMeta};
use crate::validate;
use axum::extract::{FromRequestParts, RawPathParams};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::fmt::Write;
use std::sync::Arc;

/// A repo the request may act on, and the permission it acts with: the
/// lower of the owner's and the token's.
struct Gate {
    target: Target,
    permission: Permission,
}

impl Gate {
    /// Checks the repo and `op`, then the token's path list, so the answer
    /// never says more than the token may know: `not_found` for a repo it
    /// can't read, `forbidden` for the rest.
    async fn open(
        ctx: &Arc<AppContext>,
        principal: &ApiPrincipal,
        uid: RepoUid,
        op: Operation,
    ) -> Result<Gate, ApiError> {
        let (mut target, permission) = repo(ctx, principal, Area::Releases, uid, op).await?;
        principal.require_path(&target.resolved.uid, "").map_err(|_| {
            ApiError::new(
                ErrorCode::Forbidden,
                "this token is confined to paths in this repo, and a release spans all of it",
            )
            .with_hint("use a token without a path list for this repo")
        })?;
        if !matches!(op, Operation::Read) {
            target.resolved = principal.guarded(ctx, &target.resolved, Area::Releases, vec![String::new()]);
        }
        Ok(Gate { target, permission })
    }

    /// Whether this request may write releases and see drafts.
    fn may_write(&self) -> bool {
        release::may_write(Some(self.permission))
    }

    async fn record(
        &self,
        ctx: &AppContext,
        principal: &ApiPrincipal,
        action: &str,
        tag: &str,
        detail: Option<String>,
    ) {
        audit::record(
            ctx,
            principal,
            action,
            &self.target.resolved.uid,
            &format!("{}@{tag}", self.target.full_name),
            detail,
        )
        .await;
    }

    /// The release's path under [`super::PREFIX`].
    fn path(&self, tag: &str) -> String {
        format!("/repos/{}/releases/{}", self.target.resolved.uid, segment(tag))
    }

    fn download_url(&self, tag: &str, name: &str) -> String {
        format!("{}{}/assets/{}", super::PREFIX, self.path(tag), segment(name))
    }

    /// `body` in the [`Resource`] envelope of the release of `tag`, made at
    /// `created_at`; no `tag` for a dry run of a create, which makes none.
    fn resource<T: Serialize>(
        &self,
        headers: &HeaderMap,
        tag: Option<&str>,
        created_at: String,
        body: T,
    ) -> Resource<T> {
        let id = tag.map(|tag| (Id::Tag(tag.to_string()), self.path(tag)));
        let stamps = Stamps {
            created: (!created_at.is_empty()).then_some(created_at),
            updated: None,
        };
        Resource::new(headers, id, stamps, Some(self.permission), body)
    }

    fn asset(&self, tag: &str, asset: AssetMeta) -> AssetBody {
        AssetBody {
            content_type: validate::guess_content_type(&asset.filename),
            download_url: self.download_url(tag, &asset.filename),
            signed: asset.signature.is_some(),
            signature_verified: asset.signature_verified,
            name: asset.filename,
            size: asset.size,
            sha256: asset.sha256,
            uploaded_at: asset.uploaded_at,
            uploaded_by: asset.uploaded_by,
        }
    }

    fn release(&self, release: ReleaseMeta) -> ReleaseBody {
        let tag = release.tag;
        ReleaseBody {
            assets: release
                .assets
                .into_iter()
                .map(|asset| self.asset(&tag, asset))
                .collect(),
            tag,
            title: release.title,
            notes: release.notes,
            draft: release.is_draft,
            prerelease: release.is_prerelease,
            created_by: release.created_by,
        }
    }

    /// `release` as the view and every write answer it.
    fn answer(&self, headers: &HeaderMap, mut release: ReleaseMeta) -> Resource<ReleaseBody> {
        let created_at = std::mem::take(&mut release.created_at);
        let tag = release.tag.clone();
        self.resource(headers, Some(&tag), created_at, self.release(release))
    }
}

/// `value` as one path segment: everything but RFC 3986's unreserved
/// characters percent-encoded, `/` included.
fn segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The decoded path capture `key`, `None` when the path can't be decoded.
async fn capture<S: Send + Sync>(parts: &mut Parts, state: &S, key: &str) -> Option<String> {
    let params = RawPathParams::from_request_parts(parts, state).await.ok()?;
    params
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, raw)| raw.to_string())
}

/// The `{tag}` segment of a release path, `None` unless it decodes to a
/// valid tag name. Never a rejection: [`Self::get`] answers a malformed tag
/// exactly as a missing release, and only once the handler has checked the
/// repo and the token.
pub(in crate::api) struct ReleaseTag(Option<String>);

impl ReleaseTag {
    fn get(self) -> Result<String, ApiError> {
        self.0.ok_or_else(no_such_release)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ReleaseTag {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let tag = capture(parts, state, "tag")
            .await
            .filter(|tag| validate::validate_tag_name(tag).is_ok());
        Ok(ReleaseTag(tag))
    }
}

/// The `{name}` segment of an asset path, `None` unless it decodes to a
/// valid asset file name exactly as `validate_asset_filename` keeps it, so
/// one asset never has two paths. Answered as [`ReleaseTag`] is.
pub(in crate::api) struct AssetName(Option<String>);

impl AssetName {
    fn get(self) -> Result<String, ApiError> {
        self.0.ok_or_else(no_such_asset)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AssetName {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let name = capture(parts, state, "name")
            .await
            .filter(|name| validate::validate_asset_filename(name).is_ok_and(|clean| clean == *name));
        Ok(AssetName(name))
    }
}

/// The body of an action that takes none: empty or `{}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

fn invalid(field: &str, e: &anyhow::Error) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, format!("`{field}`: {e}"))
}

/// One release in a listing: [`ReleaseBody`] without its notes and assets.
#[derive(Debug, Serialize)]
struct ReleaseSummary {
    tag: String,
    title: String,
    draft: bool,
    prerelease: bool,
    created_by: String,
    asset_count: usize,
}

/// One release's own fields, after the [`Resource`] envelope, which
/// carries its `created_at`; nothing records when it last changed.
#[derive(Debug, Serialize)]
struct ReleaseBody {
    tag: String,
    title: String,
    /// Markdown.
    notes: String,
    draft: bool,
    prerelease: bool,
    created_by: String,
    /// Upload order.
    assets: Vec<AssetBody>,
}

#[derive(Debug, Serialize)]
struct AssetBody {
    name: String,
    size: u64,
    /// What the download answers with, from the name's extension.
    content_type: &'static str,
    /// Lowercase hex, of the bytes as uploaded.
    sha256: String,
    uploaded_at: String,
    uploaded_by: String,
    /// Uploaded with a detached OpenPGP signature, and whether it verified
    /// then against one of the uploader's keys.
    signed: bool,
    signature_verified: bool,
    /// Relative to this server, like `Location`.
    download_url: String,
}

/// The one answer for a tag that names no release this request can see:
/// malformed, missing, or a draft it couldn't publish alike.
fn no_such_release() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such release in this repo")
        .with_hint("list the repo's releases with `GET /_api/v1/repos/{uid}/releases`; send a `/` in a tag as `%2F`")
}

/// The one answer for an asset path whose release or asset is malformed,
/// missing or hidden.
fn no_such_asset() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such asset on this release")
        .with_hint("view the release for its assets and their `download_url`")
}

/// A `domain::release` failure as the API answers it: each
/// [`RejectionKind`] its own code, anything else a storage or git failure.
/// `NotFound` is the release the path names, answered as
/// [`no_such_release`] so a missing tag reads the same on every endpoint.
fn domain_error(e: &anyhow::Error) -> ApiError {
    let Some(rejection) = Rejection::of(e) else {
        return ApiError::internal(e);
    };
    let message = rejection.to_string();
    match rejection.kind() {
        RejectionKind::NotFound => no_such_release(),
        RejectionKind::Invalid => ApiError::new(ErrorCode::InvalidParameter, message),
        RejectionKind::AlreadyExists => ApiError::new(ErrorCode::AlreadyExists, message),
        RejectionKind::TooLarge => ApiError::new(ErrorCode::RequestTooLarge, message)
            .with_hint(format!("an asset holds at most {} bytes", release::MAX_ASSET_BYTES)),
        RejectionKind::OverQuota => ApiError::new(ErrorCode::Forbidden, message)
            .with_hint("free space: delete assets, purge the release trash, or ask an admin for a larger quota"),
        RejectionKind::Archived => archived(),
    }
}

/// [`domain_error`] for a request naming an asset, whose `NotFound` may be
/// the release or the asset.
fn asset_error(e: &anyhow::Error) -> ApiError {
    match Rejection::of(e).map(Rejection::kind) {
        Some(RejectionKind::NotFound) => no_such_asset(),
        _ => domain_error(e),
    }
}

fn edit_conflict() -> ApiError {
    ApiError::new(ErrorCode::EditConflict, "the release changed while this request ran")
        .with_hint("view it again and retry under a new Idempotency-Key")
}
