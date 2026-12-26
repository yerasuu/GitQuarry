//! Raw packages: one file per version, `PUT`, `GET` and `HEAD` at
//! `/_packages/raw/{name}/{version}/{filename}`. A version is immutable once
//! published, so a second `PUT` of it, with any file, is a 409.

use super::caller::{Caller, PUBLISH, READ};
use super::error::{ApiError, ErrorCode};
use super::files;
use crate::domain::package::{self as domain, NewPackageFile, NewPackageVersion};
use crate::state::ArtifactsState;
use crate::storage::package::{PackageFile, PackageVersionMeta};
use crate::validate::{validate_filename, validate_package_name, validate_sha256, validate_version};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::sync::Arc;

const FORMAT: &str = "raw";

/// The client's own hex sha256 of the body, optional; a body that doesn't
/// hash to it is refused before anything is stored.
const SHA256_HEADER: &str = "x-checksum-sha256";

pub(crate) type FilePath = Path<(String, String, String)>;

fn validated(name: &str, version: &str, filename: &str) -> Result<(), ApiError> {
    validate_package_name(FORMAT, name)
        .and_then(|()| validate_version(version))
        .and_then(|()| validate_filename(filename))
        .map_err(|e| ApiError::invalid(&e))
}

#[derive(Serialize)]
struct Published<'a> {
    name: &'a str,
    version: &'a str,
    filename: &'a str,
    sha256: &'a str,
    size: u64,
}

/// Everything from the first byte of the body on holds one of
/// `max_concurrent_publishes` slots, including the re-download
/// `storage::blob::upload_blob` makes to verify a file it already stores.
pub(crate) async fn handler_put(
    State(state): State<Arc<ArtifactsState>>,
    Path((name, version, filename)): FilePath,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let caller = Caller::from_headers(&headers, &state)?;
    // Raw names have no scope to check it against, but the contract is the
    // same on every publish route.
    caller.publish_namespace()?;
    validated(&name, &version, &filename)?;
    let declared = match headers.get(SHA256_HEADER) {
        None => None,
        Some(raw) => {
            let raw = raw
                .to_str()
                .map_err(|_| ApiError::new(ErrorCode::InvalidParameter, "invalid sha256 header"))?;
            validate_sha256(raw).map_err(|e| ApiError::invalid(&e))?;
            Some(raw.to_string())
        }
    };
    let username = caller.authorize(&state, PUBLISH).await?.to_string();
    let slot = state.publish_slot()?;
    let spooled = files::spool_body(body, state.limits.max_blob_bytes).await?;
    // Again: the sender decides how long the body takes.
    caller.authorize(&state, PUBLISH).await?;
    files::detached(async move {
        let _slot = slot;
        let published = domain::publish_version(
            state.backend.as_ref(),
            &state.cipher,
            &state.removals,
            &state.limits,
            FORMAT,
            &name,
            NewPackageVersion {
                owner: &caller.owner,
                version: &version,
                files: vec![NewPackageFile {
                    filename: &filename,
                    source: spooled.path(),
                    sha256: declared.as_deref(),
                }],
                format_metadata: serde_json::Value::Null,
                uploaded_by: &username,
                guard: Some(Box::pin(caller.still_publishes(&state, &username))),
            },
        )
        .await?;
        let file = published
            .files
            .first()
            .ok_or_else(|| anyhow::anyhow!("a published raw version has no file"))?;
        let body = Published {
            name: &name,
            version: &published.version,
            filename: &file.filename,
            sha256: &file.sha256,
            size: file.size,
        };
        Ok((StatusCode::CREATED, Json(body)).into_response())
    })
    .await
}

async fn find_file(
    state: &ArtifactsState,
    headers: &HeaderMap,
    name: &str,
    version: &str,
    filename: &str,
) -> Result<PackageFile, ApiError> {
    let caller = Caller::from_headers(headers, state)?;
    validated(name, version, filename)?;
    caller.authorize(state, READ).await?;
    files::owned_package(state, FORMAT, name, &caller.owner).await?;
    let found = domain::fetch_version(state.backend.as_ref(), &state.cipher, FORMAT, name, version).await?;
    found
        .and_then(|PackageVersionMeta { files, .. }| files.into_iter().find(|f| f.filename == filename))
        .ok_or_else(|| ApiError::not_found("no such file"))
}

pub(crate) async fn handler_get(
    State(state): State<Arc<ArtifactsState>>,
    Path((name, version, filename)): FilePath,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let file = find_file(&state, &headers, &name, &version, &filename).await?;
    files::download_response(&state, &file).await
}

pub(crate) async fn handler_head(
    State(state): State<Arc<ArtifactsState>>,
    Path((name, version, filename)): FilePath,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let file = find_file(&state, &headers, &name, &version, &filename).await?;
    files::head_response(&state, &file).await
}
