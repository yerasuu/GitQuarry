//! The npm registry subset `npm publish` and `npm install` use, under
//! `/_packages/npm`: the packument (`GET /{name}`), the publish
//! (`PUT /{name}`) and the tarball (`GET`/`HEAD /{name}/-/{filename}`). A
//! scoped name arrives percent-encoded as one segment (`@scope%2fname`), as
//! npm sends it.
//!
//! The registry API has no specification beyond npm's own client and
//! registry; the shapes here follow
//! [npm/registry: package metadata](https://github.com/npm/registry/blob/main/docs/responses/package-metadata.md)
//! and what `npm publish` sends.

use super::caller::{Caller, PUBLISH, READ};
use super::error::{ApiError, ErrorCode};
use super::files;
use crate::domain::package::{self as domain, NewPackageFile, NewPackageVersion};
use crate::error::Refused;
use crate::state::ArtifactsState;
use crate::storage::package::{self, PackageFile, PackageTags, PackageVersionMeta};
use crate::validate::{validate_filename, validate_package_name, validate_version};
use anyhow::{Context, anyhow};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gitquarry_wire::artifacts::NPM_REGISTRY_URL_HEADER;
use s3db::{Cas, MAX_OBJECT_BYTES};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

const FORMAT: &str = "npm";

/// Room in a publish body for everything but the tarball. The manifest is
/// stored whole in one s3db object, so no more than [`MAX_OBJECT_BYTES`] of
/// it can ever be published (see `domain::package::publish_version`); twice
/// that leaves room for its JSON escaping and for the top-level fields npm
/// repeats from it (`description`), without spooling and parsing a body
/// that can't be stored.
const METADATA_ALLOWANCE_BYTES: u64 = 2 * MAX_OBJECT_BYTES as u64;

/// Where tarball URLs point when core's proxy sends no
/// [`NPM_REGISTRY_URL_HEADER`]; npm itself needs the absolute URL.
const DEFAULT_REGISTRY_URL: &str = "/_packages/npm";

/// A dist-tag write loses its compare-and-swap only to another publish of
/// the same package, so a handful of retries is plenty.
const TAG_WRITE_ATTEMPTS: usize = 8;

/// The base64 length of a `max_blob_bytes` tarball, padding included
/// ([RFC 4648 section 4](https://www.rfc-editor.org/rfc/rfc4648#section-4)).
fn encoded_len(max_blob_bytes: u64) -> u64 {
    max_blob_bytes.div_ceil(3).saturating_mul(4)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn invalid(message: &'static str) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
}

/// The name a tarball is published and served under: npm's own
/// `<name>-<version>.tgz`, without the scope, which a filename can't hold.
fn tarball_filename(name: &str, version: &str) -> String {
    let bare = name.rsplit('/').next().unwrap_or(name);
    format!("{bare}-{version}.tgz")
}

#[derive(Deserialize)]
struct PublishBody {
    name: String,
    #[serde(rename = "dist-tags", default)]
    dist_tags: BTreeMap<String, String>,
    #[serde(default)]
    versions: Map<String, Value>,
    #[serde(rename = "_attachments", default)]
    attachments: BTreeMap<String, Attachment>,
}

#[derive(Deserialize)]
struct Attachment {
    data: String,
    length: Option<u64>,
}

/// A publish body checked, its tarball decoded to `tarball` and hashed.
struct Prepared {
    version: String,
    filename: String,
    manifest: Map<String, Value>,
    tags: Vec<String>,
    sha256: String,
    tarball: tempfile::NamedTempFile,
}

/// Every hash the publish declares for its tarball must match the decoded
/// bytes, and it must declare at least one npm checks (`dist.shasum`, or a
/// `sha512`/`sha1` entry of `dist.integrity`,
/// [SRI](https://www.w3.org/TR/SRI/#the-integrity-attribute)).
fn verify_dist(manifest: &Map<String, Value>, tarball: &[u8]) -> Result<Map<String, Value>, ApiError> {
    let sha1 = Sha1::digest(tarball);
    let sha512 = Sha512::digest(tarball);
    let shasum = hex(sha1.as_slice());
    let integrity = format!("sha512-{}", STANDARD.encode(sha512.as_slice()));
    let dist = manifest.get("dist").and_then(Value::as_object);
    let mut checked = 0;
    if let Some(declared) = dist.and_then(|d| d.get("shasum")).and_then(Value::as_str) {
        if !declared.eq_ignore_ascii_case(&shasum) {
            return Err(ApiError::refused(&Refused::DigestMismatch));
        }
        checked += 1;
    }
    if let Some(declared) = dist.and_then(|d| d.get("integrity")).and_then(Value::as_str) {
        for entry in declared.split_whitespace() {
            let expected = match entry.split_once('-') {
                Some(("sha512", _)) => integrity.clone(),
                Some(("sha1", _)) => format!("sha1-{}", STANDARD.encode(sha1.as_slice())),
                _ => continue,
            };
            // An SRI entry may carry `?options` after the digest.
            if entry.split('?').next() != Some(expected.as_str()) {
                return Err(ApiError::refused(&Refused::DigestMismatch));
            }
            checked += 1;
        }
    }
    if checked == 0 {
        return Err(invalid(
            "the manifest declares neither dist.shasum nor a sha512 dist.integrity",
        ));
    }
    let mut verified = Map::new();
    verified.insert("shasum".to_string(), Value::String(shasum));
    verified.insert("integrity".to_string(), Value::String(integrity));
    Ok(verified)
}

/// Blocking: parses, decodes and hashes the whole body, so it runs on
/// `spawn_blocking`. The body was bounded on its way to disk, and each
/// attachment is bounded again before it is decoded.
fn prepare(body: &std::path::Path, name: &str, max_blob_bytes: u64) -> Result<Prepared, ApiError> {
    let file = std::fs::File::open(body).context("opening the spooled publish body")?;
    let body: PublishBody = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|_| invalid("the publish body is not an npm publish document"))?;
    if body.name != name {
        return Err(invalid("the publish body names another package"));
    }
    let mut versions = body.versions.into_iter();
    let (Some((version, manifest)), None) = (versions.next(), versions.next()) else {
        return Err(invalid("a publish carries exactly one version"));
    };
    validate_version(&version).map_err(|e| ApiError::invalid(&e))?;
    let Value::Object(mut manifest) = manifest else {
        return Err(invalid("the version manifest is not an object"));
    };
    if manifest.get("name").and_then(Value::as_str) != Some(name)
        || manifest.get("version").and_then(Value::as_str) != Some(version.as_str())
    {
        return Err(invalid("the version manifest names another package or version"));
    }
    let filename = tarball_filename(name, &version);
    validate_filename(&filename).map_err(|e| ApiError::invalid(&e))?;
    let mut attachments = body.attachments.into_iter();
    let (Some((attached, attachment)), None) = (attachments.next(), attachments.next()) else {
        return Err(invalid("a publish carries exactly one tarball"));
    };
    // npm keys the attachment by the full name, scope included.
    if attached != format!("{name}-{version}.tgz") {
        return Err(invalid("the attachment is not this version's tarball"));
    }
    if attachment.data.len() as u64 > encoded_len(max_blob_bytes) {
        return Err(ApiError::refused(&Refused::BlobTooLarge {
            max_bytes: max_blob_bytes,
        }));
    }
    let tarball = STANDARD
        .decode(attachment.data.as_bytes())
        .map_err(|_| invalid("the attachment is not valid base64"))?;
    if attachment.length.is_some_and(|length| length != tarball.len() as u64) {
        return Err(invalid("the attachment's length does not match its data"));
    }
    let dist = verify_dist(&manifest, &tarball)?;
    manifest.insert("dist".to_string(), Value::Object(dist));
    let mut tags = Vec::with_capacity(body.dist_tags.len().max(1));
    for (tag, tagged) in body.dist_tags {
        if tagged != version {
            return Err(invalid(
                "a dist-tag of a publish must point at the version it publishes",
            ));
        }
        validate_version(&tag).map_err(|_| invalid("invalid dist-tag (expected [A-Za-z0-9.+_-])"))?;
        tags.push(tag);
    }
    if tags.is_empty() {
        tags.push("latest".to_string());
    }
    let mut spooled = tempfile::NamedTempFile::new().context("creating the tarball tempfile")?;
    spooled.write_all(&tarball).context("writing the tarball tempfile")?;
    spooled.flush().context("writing the tarball tempfile")?;
    Ok(Prepared {
        version,
        filename,
        manifest,
        tags,
        sha256: hex(Sha256::digest(&tarball).as_slice()),
        tarball: spooled,
    })
}

async fn tag_version(state: &ArtifactsState, name: &str, version: &str, tags: &[String]) -> anyhow::Result<()> {
    for _ in 0..TAG_WRITE_ATTEMPTS {
        let (PackageTags(mut current), etag) =
            package::get_tags(state.backend.as_ref(), &state.cipher, FORMAT, name).await?;
        for tag in tags {
            current.insert(tag.clone(), version.to_string());
        }
        let written = package::put_tags(
            state.backend.as_ref(),
            &state.cipher,
            FORMAT,
            name,
            &PackageTags(current),
            etag.as_deref(),
        )
        .await?;
        if matches!(written, Cas::Ok) {
            return Ok(());
        }
    }
    Err(anyhow!(
        "updating the dist-tags of {name} kept losing to concurrent writes"
    ))
}

/// `PUT /_packages/npm/{name}`. The body is bounded by the base64 length of
/// `max_blob_bytes` plus [`METADATA_ALLOWANCE_BYTES`] while it streams to
/// disk, before any JSON is parsed or base64 decoded.
///
/// The version is stored before its dist-tags, so a publish that fails in
/// between leaves a version that `latest` doesn't point at yet.
pub(crate) async fn handler_publish(
    State(state): State<Arc<ArtifactsState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let caller = Caller::from_headers(&headers, &state)?;
    validate_package_name(FORMAT, &name).map_err(|e| ApiError::invalid(&e))?;
    let username = caller.authorize(&state, PUBLISH).await?;
    let max_blob_bytes = state.limits.max_blob_bytes;
    let body_limit = encoded_len(max_blob_bytes).saturating_add(METADATA_ALLOWANCE_BYTES);
    let spooled = files::spool_body(body, body_limit).await.map_err(|err| {
        // The limit that tripped is the body's; the one the client can act
        // on is the tarball's.
        if matches!(err.downcast_ref::<Refused>(), Some(Refused::BlobTooLarge { .. })) {
            anyhow::Error::from(Refused::BlobTooLarge {
                max_bytes: max_blob_bytes,
            })
        } else {
            err
        }
    })?;
    let prepared = {
        let name = name.clone();
        tokio::task::spawn_blocking(move || prepare(spooled.path(), &name, max_blob_bytes))
            .await
            .context("the publish body parser stopped")??
    };
    domain::publish_version(
        state.backend.as_ref(),
        &state.cipher,
        &state.limits,
        FORMAT,
        &name,
        NewPackageVersion {
            owner: &caller.owner,
            version: &prepared.version,
            files: vec![NewPackageFile {
                filename: &prepared.filename,
                source: prepared.tarball.path(),
                sha256: Some(&prepared.sha256),
            }],
            format_metadata: Value::Object(prepared.manifest),
            uploaded_by: username,
        },
    )
    .await?;
    tag_version(&state, &name, &prepared.version, &prepared.tags).await?;
    Ok((StatusCode::CREATED, Json(json!({ "ok": true, "id": name }))).into_response())
}

/// Every version of a package, a page at a time. A packument lists them
/// all, so its cost grows with the version count, one read per version.
async fn all_versions(state: &ArtifactsState, name: &str) -> anyhow::Result<Vec<PackageVersionMeta>> {
    let mut versions = Vec::new();
    let mut after = None;
    loop {
        let page = package::list_package_versions(
            state.backend.as_ref(),
            &state.cipher,
            FORMAT,
            name,
            after.as_deref(),
            package::MAX_PAGE_LEN,
        )
        .await?;
        versions.extend(page.items);
        match page.next_after {
            Some(next) => after = Some(next),
            None => return Ok(versions),
        }
    }
}

/// `GET /_packages/npm/{name}`: the full packument, with each version's
/// `dist.tarball` built from [`NPM_REGISTRY_URL_HEADER`].
pub(crate) async fn handler_packument(
    State(state): State<Arc<ArtifactsState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let caller = Caller::from_headers(&headers, &state)?;
    validate_package_name(FORMAT, &name).map_err(|e| ApiError::invalid(&e))?;
    caller.authorize(&state, READ).await?;
    files::owned_package(&state, FORMAT, &name, &caller.owner).await?;
    let registry = headers
        .get(NPM_REGISTRY_URL_HEADER)
        .and_then(|v| v.to_str().ok())
        .map_or(DEFAULT_REGISTRY_URL, |url| url.trim_end_matches('/'));
    let escaped = name.replace('/', "%2f");
    let mut versions = Map::new();
    for meta in all_versions(&state, &name).await? {
        let mut manifest = match meta.format_metadata {
            Value::Object(manifest) => manifest,
            _ => Map::new(),
        };
        if let Some(file) = meta.files.first() {
            let tarball = format!("{registry}/{escaped}/-/{}", file.filename);
            if let Some(Value::Object(dist)) = manifest.get_mut("dist") {
                dist.insert("tarball".to_string(), Value::String(tarball));
            }
        }
        versions.insert(meta.version, Value::Object(manifest));
    }
    let (PackageTags(tags), _) = package::get_tags(state.backend.as_ref(), &state.cipher, FORMAT, &name).await?;
    let packument = json!({
        "_id": name,
        "name": name,
        "dist-tags": tags,
        "versions": versions,
    });
    Ok(Json(packument).into_response())
}

async fn find_tarball(
    state: &ArtifactsState,
    headers: &HeaderMap,
    name: &str,
    filename: &str,
) -> Result<PackageFile, ApiError> {
    let caller = Caller::from_headers(headers, state)?;
    validate_package_name(FORMAT, name)
        .and_then(|()| validate_filename(filename))
        .map_err(|e| ApiError::invalid(&e))?;
    caller.authorize(state, READ).await?;
    files::owned_package(state, FORMAT, name, &caller.owner).await?;
    let bare = name.rsplit('/').next().unwrap_or(name);
    let version = filename
        .strip_prefix(bare)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_suffix(".tgz"))
        .filter(|version| validate_version(version).is_ok())
        .ok_or_else(|| ApiError::not_found("no such tarball"))?;
    let found = domain::fetch_version(state.backend.as_ref(), &state.cipher, FORMAT, name, version).await?;
    found
        .and_then(|meta| meta.files.into_iter().find(|f| f.filename == filename))
        .ok_or_else(|| ApiError::not_found("no such tarball"))
}

pub(crate) async fn handler_tarball(
    State(state): State<Arc<ArtifactsState>>,
    Path((name, filename)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let file = find_tarball(&state, &headers, &name, &filename).await?;
    files::download_response(&state, &file).await
}

pub(crate) async fn handler_tarball_head(
    State(state): State<Arc<ArtifactsState>>,
    Path((name, filename)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let file = find_tarball(&state, &headers, &name, &filename).await?;
    files::head_response(&file)
}
