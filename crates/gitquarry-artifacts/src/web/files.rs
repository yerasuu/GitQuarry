//! What the raw and npm routes share: finding a package through the
//! namespace a request addresses, taking an upload body to disk, and
//! answering a download.

use super::error::{ApiError, ErrorCode};
use super::idle_body::idle_limited;
use crate::error::MissingBlob;
use crate::state::ArtifactsState;
use crate::storage::blob;
use crate::storage::package::{self, PackageFile, PackageMeta};
use anyhow::Context;
use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use futures::TryStreamExt;
use gitquarry_wire::artifacts::NamespaceOwner;
use std::time::Duration;
use tokio_util::io::StreamReader;

/// The package `name` as `owner` sees it: one that belongs to another
/// namespace is a 404, the same answer as one that doesn't exist, so a
/// caller learns nothing about names outside the namespaces they can read.
pub(crate) async fn owned_package(
    state: &ArtifactsState,
    format: &str,
    name: &str,
    owner: &NamespaceOwner,
) -> Result<PackageMeta, ApiError> {
    match package::get_package(state.backend.as_ref(), &state.cipher, format, name).await? {
        (Some(meta), _) if meta.owner.as_ref() == Some(owner) => Ok(meta),
        _ => Err(ApiError::not_found("no such package")),
    }
}

/// Runs `work` in a task of its own and waits for it. A handler's future is
/// dropped when its client hangs up; `work` goes on to its end.
pub(crate) async fn detached<T: Send + 'static>(
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(work).await.context("a package request's task stopped")?
}

/// Streams `body` to a tempfile through [`blob::spool`], so at most
/// `max_bytes` of it reach the disk and none of it is held in memory.
pub(crate) async fn spool_body(body: Body, max_bytes: u64) -> anyhow::Result<tempfile::NamedTempFile> {
    let reader = StreamReader::new(body.into_data_stream().map_err(std::io::Error::other));
    blob::spool(reader, max_bytes).await
}

/// Extensions served under their own type; anything else is
/// `application/octet-stream`. None of these is one a browser renders as a
/// page, so uploaded HTML or SVG can never run as this origin (CWE-79),
/// whatever its filename claims.
fn content_type(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    match lower.rsplit_once('.').map(|(_, ext)| ext) {
        Some("tgz" | "gz") => "application/gzip",
        Some("zip" | "whl") => "application/zip",
        Some("jar") => "application/java-archive",
        Some("tar") => "application/x-tar",
        _ => "application/octet-stream",
    }
}

fn headers_for(file: &PackageFile, status: StatusCode, body: Body) -> anyhow::Result<Response> {
    // `filename` passed `validate_filename` when it was published, so it
    // holds no quote, backslash or control byte to escape.
    let disposition = HeaderValue::try_from(format!("attachment; filename=\"{}\"", file.filename))
        .context("building Content-Disposition")?;
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type(&file.filename))
        .header(header::CONTENT_LENGTH, file.size)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "private, no-cache")
        .body(body)
        .context("building the download response")
}

/// The headers a GET of `file` would send, without fetching its blob: it
/// checks that the blob is stored, not that its content verifies.
pub(crate) async fn head_response(state: &ArtifactsState, file: &PackageFile) -> Result<Response, ApiError> {
    if !blob::blob_exists(state.backend.as_ref(), &file.sha256).await? {
        return Err(content_lost(&MissingBlob {
            sha256: file.sha256.clone(),
        }));
    }
    Ok(headers_for(file, StatusCode::OK, Body::empty())?)
}

fn content_lost(missing: &MissingBlob) -> ApiError {
    tracing::error!(target: "gitquarry_artifacts::web", error = %missing, "a published file has lost its content");
    ApiError::new(
        ErrorCode::NotFound,
        "this version is published, but the content of this file is missing from the server's storage",
    )
    .with_hint("ask an operator to restore it from a backup, or publish the same file again under a new version")
}

/// Fetches and verifies `file`'s blob before the first byte is sent, so a
/// blob that fails its integrity check is a 500, never a truncated download,
/// and one the bucket lost is a 404 that says how to get it back.
/// The fetch and the whole transfer hold one of `max_concurrent_downloads`
/// slots, so a full server answers 503 `busy` before it touches the disk. A
/// client that takes no chunk for `download_idle_timeout_secs` is cut off
/// and its slot freed.
pub(crate) async fn download_response(state: &ArtifactsState, file: &PackageFile) -> Result<Response, ApiError> {
    let slot = state.download_slot()?;
    let staging = tempfile::tempdir().context("creating the download staging directory")?;
    let path = staging.path().join("blob");
    blob::download_blob(state.backend.as_ref(), &state.cipher, &file.sha256, &path)
        .await
        .map_err(|err| match err.downcast_ref::<MissingBlob>() {
            Some(missing) => content_lost(missing),
            None => ApiError::from(err),
        })?;
    let opened = tokio::fs::File::open(&path)
        .await
        .context("opening the downloaded blob")?;
    // Removing the directory unlinks the file, but on Unix the open handle
    // keeps reading it until the stream drops, and nothing is left behind
    // if the client disconnects mid-download.
    drop(staging);
    Ok(headers_for(
        file,
        StatusCode::OK,
        idle_limited(
            opened,
            slot,
            Duration::from_secs(state.limits.download_idle_timeout_secs),
        ),
    )?)
}
