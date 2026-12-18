//! `/_api/v1/releases/{list,view,create,edit,delete}/{namespace/name}` and
//! `/_api/v1/releases/assets/{upload,download,delete}/{namespace/name}`
//! (kb #418): releases and their asset files for an agent or the `gq` CLI,
//! over the same `domain::release` the web UI's `/_releases/*` forms call.
//!
//! The operation comes before the repo, as in `/merges/<op>/`: a repo name
//! has any number of segments and the wildcard holding it must end the
//! path, and a tag may hold `/` too (`v1/rc1`), so neither could follow it
//! as a segment of its own. The release is `?tag=` and the asset `?name=`.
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

use super::auth::{ApiPrincipal, Area};
use super::error::{ApiError, ErrorCode};
use super::repos::{Target, target};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::release::{self, Rejection, RejectionKind};
use crate::storage::audit;
use crate::storage::remote::{AssetMeta, ReleaseMeta};
use crate::validate;
use axum::extract::Path;
use axum::extract::rejection::PathRejection;
use axum::http::Uri;
use serde::{Deserialize, Serialize};

/// A repo the request may act on, and the permission it acts with: the
/// lower of the owner's and the token's.
struct Gate {
    target: Target,
    permission: Permission,
}

impl Gate {
    /// Checks the repo, `needed`, then the token's path list, so the answer
    /// never says more than the token may know: `not_found` for a repo it
    /// can't read, `forbidden` for the rest.
    async fn open(
        ctx: &AppContext,
        principal: &ApiPrincipal,
        repo: Result<Path<String>, PathRejection>,
        needed: Permission,
    ) -> Result<Gate, ApiError> {
        let target = target(ctx, repo).await?;
        let uid = &target.resolved.uid;
        let permission = principal
            .require(ctx, Area::Repo, uid, &target.full_name, needed)
            .await?;
        principal.require_path(uid, "").map_err(|_| {
            ApiError::new(
                ErrorCode::Forbidden,
                "this token is confined to paths in this repo, and a release spans all of it",
            )
            .with_hint("use a token without a path list for this repo")
        })?;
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
            ctx.backend().as_ref(),
            &ctx.cipher,
            &principal.user().username,
            action,
            &format!("{}@{tag}", self.target.full_name),
            detail,
        )
        .await;
    }
}

/// The body of an action that takes none: empty or `{}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// The last `?key=` of `uri`.
fn query(uri: &Uri, key: &str) -> Option<String> {
    form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .filter(|(k, _)| k == key)
        .last()
        .map(|(_, value)| value.into_owned())
}

/// `?tag=`, required and a valid tag name.
fn tag(uri: &Uri) -> Result<String, ApiError> {
    let tag = query(uri, "tag").unwrap_or_default();
    if tag.is_empty() {
        return Err(ApiError::new(ErrorCode::InvalidParameter, "`tag` is required")
            .with_hint("pass the release's tag as `?tag=`, listed by the list endpoint"));
    }
    validate::validate_tag_name(&tag).map_err(|e| invalid("tag", &e))?;
    Ok(tag)
}

/// `?name=`, required and a valid asset file name, trimmed.
fn asset_name(uri: &Uri) -> Result<String, ApiError> {
    let name = query(uri, "name").unwrap_or_default();
    validate::validate_asset_filename(&name).map_err(|e| invalid("name", &e))
}

fn invalid(field: &str, e: &anyhow::Error) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, format!("`{field}`: {e}"))
}

fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn view_url(full_name: &str, tag: &str) -> String {
    format!("{}/releases/view/{full_name}?tag={}", super::PREFIX, encode(tag))
}

fn download_url(full_name: &str, tag: &str, name: &str) -> String {
    format!(
        "{}/releases/assets/download/{full_name}?tag={}&name={}",
        super::PREFIX,
        encode(tag),
        encode(name)
    )
}

/// One release in a listing: [`ReleaseBody`] without its notes and assets.
#[derive(Debug, Serialize)]
struct ReleaseSummary {
    tag: String,
    title: String,
    draft: bool,
    prerelease: bool,
    created_at: String,
    created_by: String,
    asset_count: usize,
}

impl From<ReleaseMeta> for ReleaseSummary {
    fn from(release: ReleaseMeta) -> Self {
        ReleaseSummary {
            asset_count: release.assets.len(),
            tag: release.tag,
            title: release.title,
            draft: release.is_draft,
            prerelease: release.is_prerelease,
            created_at: release.created_at,
            created_by: release.created_by,
        }
    }
}

/// One release as the view and every write answer it.
#[derive(Debug, Serialize)]
struct ReleaseBody {
    tag: String,
    title: String,
    /// Markdown.
    notes: String,
    draft: bool,
    prerelease: bool,
    created_at: String,
    created_by: String,
    /// Upload order.
    assets: Vec<AssetBody>,
}

impl ReleaseBody {
    fn new(full_name: &str, release: ReleaseMeta) -> Self {
        let tag = release.tag;
        ReleaseBody {
            assets: release
                .assets
                .into_iter()
                .map(|asset| AssetBody::new(full_name, &tag, asset))
                .collect(),
            tag,
            title: release.title,
            notes: release.notes,
            draft: release.is_draft,
            prerelease: release.is_prerelease,
            created_at: release.created_at,
            created_by: release.created_by,
        }
    }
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

impl AssetBody {
    fn new(full_name: &str, tag: &str, asset: AssetMeta) -> Self {
        AssetBody {
            content_type: validate::guess_content_type(&asset.filename),
            download_url: download_url(full_name, tag, &asset.filename),
            signed: asset.signature.is_some(),
            signature_verified: asset.signature_verified,
            name: asset.filename,
            size: asset.size,
            sha256: asset.sha256,
            uploaded_at: asset.uploaded_at,
            uploaded_by: asset.uploaded_by,
        }
    }
}

/// A `domain::release` failure as the API answers it: each
/// [`RejectionKind`] its own code, anything else a storage or git failure.
fn domain_error(e: &anyhow::Error) -> ApiError {
    let Some(rejection) = Rejection::of(e) else {
        return ApiError::internal(e);
    };
    let message = rejection.to_string();
    match rejection.kind() {
        RejectionKind::NotFound => {
            ApiError::new(ErrorCode::NotFound, message).with_hint("list the repo's releases with the list endpoint")
        }
        RejectionKind::Invalid => ApiError::new(ErrorCode::InvalidParameter, message),
        RejectionKind::AlreadyExists => ApiError::new(ErrorCode::AlreadyExists, message),
        RejectionKind::TooLarge => ApiError::new(ErrorCode::RequestTooLarge, message)
            .with_hint(format!("an asset holds at most {} bytes", release::MAX_ASSET_BYTES)),
    }
}

fn edit_conflict() -> ApiError {
    ApiError::new(ErrorCode::EditConflict, "the release changed while this request ran")
        .with_hint("view it again and retry under a new Idempotency-Key")
}
