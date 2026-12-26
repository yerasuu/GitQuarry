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
use crate::domain::removal::drop_version_tags;
use crate::error::Refused;
use crate::state::ArtifactsState;
use crate::storage::package::{self, PackageFile, PackageTags};
use crate::validate::{validate_filename, validate_package_name, validate_version};
use anyhow::{Context, anyhow};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use s3db::{Cas, MAX_OBJECT_BYTES};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

mod body;
mod packument;
mod unpublish;

pub(crate) use packument::handler_packument;
pub(crate) use unpublish::{handler_unpublish_package, handler_unpublish_tarball, handler_unpublish_version};

const FORMAT: &str = "npm";

/// Room in a publish body for everything but the tarball. The manifest is
/// stored whole in one s3db object, so no more than [`MAX_OBJECT_BYTES`] of
/// it can ever be published (see `domain::package::publish_version`); twice
/// that leaves room for its JSON escaping and for the top-level fields npm
/// repeats from it (`description`), without spooling and parsing a body
/// that can't be stored.
const METADATA_ALLOWANCE_BYTES: u64 = 2 * MAX_OBJECT_BYTES as u64;

/// Where tarball URLs point when core's proxy sends no
/// [`gitquarry_wire::artifacts::NPM_REGISTRY_URL_HEADER`]; npm itself needs the absolute URL.
const DEFAULT_REGISTRY_URL: &str = "/_packages/npm";

/// A dist-tag write loses its compare-and-swap only to another publish of
/// the same package, so a handful of retries is plenty.
const TAG_WRITE_ATTEMPTS: usize = 8;

/// The base64 length of a `max_blob_bytes` tarball, padding included
/// ([RFC 4648 section 4](https://www.rfc-editor.org/rfc/rfc4648#section-4)).
fn encoded_len(max_blob_bytes: u64) -> u64 {
    max_blob_bytes.div_ceil(3).saturating_mul(4)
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

/// The version whose [`tarball_filename`] is `filename`.
fn tarball_version<'a>(name: &str, filename: &'a str) -> Option<&'a str> {
    let bare = name.rsplit('/').next().unwrap_or(name);
    filename
        .strip_prefix(bare)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_suffix(".tgz"))
        .filter(|version| validate_version(version).is_ok())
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

/// `data` is left out: [`body::scan`] has decoded it, and leaving it out is
/// what lets `serde_json` step over it without building the string.
#[derive(Deserialize)]
struct Attachment {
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
fn verify_dist(manifest: &Map<String, Value>, digests: &body::Digests) -> Result<Map<String, Value>, ApiError> {
    let dist = manifest.get("dist").and_then(Value::as_object);
    let mut checked = 0;
    if let Some(declared) = dist.and_then(|d| d.get("shasum")).and_then(Value::as_str) {
        if !declared.eq_ignore_ascii_case(&digests.shasum) {
            return Err(ApiError::refused(&Refused::DigestMismatch));
        }
        checked += 1;
    }
    if let Some(declared) = dist.and_then(|d| d.get("integrity")).and_then(Value::as_str) {
        for entry in declared.split_whitespace() {
            let expected = match entry.split_once('-') {
                Some(("sha512", _)) => &digests.sha512_integrity,
                Some(("sha1", _)) => &digests.sha1_integrity,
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
    verified.insert("shasum".to_string(), Value::String(digests.shasum.clone()));
    verified.insert("integrity".to_string(), Value::String(digests.sha512_integrity.clone()));
    Ok(verified)
}

/// Blocking: reads the body twice from disk, so it runs on `spawn_blocking`.
/// [`body::scan`] decodes the tarball to a tempfile, bounded as it streams;
/// only then is the rest, which must fit in [`METADATA_ALLOWANCE_BYTES`],
/// parsed into memory. Neither the tarball nor its base64 is ever held
/// whole.
fn prepare(spooled: &std::path::Path, name: &str, max_blob_bytes: u64) -> Result<Prepared, ApiError> {
    let scanned = body::scan(spooled, max_blob_bytes)?;
    if scanned.metadata_bytes > METADATA_ALLOWANCE_BYTES {
        return Err(ApiError::refused(&Refused::ManifestTooLarge {
            size_bytes: scanned.metadata_bytes,
            max_bytes: METADATA_ALLOWANCE_BYTES,
        }));
    }
    let file = std::fs::File::open(spooled).context("opening the spooled publish body")?;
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
    // `scan` refuses a body with any other entry, so this one is the one it
    // decoded.
    if attachment.length.is_some_and(|length| length != scanned.tarball_len) {
        return Err(invalid("the attachment's length does not match its data"));
    }
    let dist = verify_dist(&manifest, &scanned.digests)?;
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
    Ok(Prepared {
        version,
        filename,
        manifest,
        tags,
        sha256: scanned.digests.sha256,
        tarball: scanned.tarball,
    })
}

/// Points `tags` at `version`, unless it has been deleted since it was
/// published: the check comes after the write, and a delete drops the tags
/// after the record, so whichever is second sees the other.
async fn tag_version(state: &ArtifactsState, name: &str, version: &str, tags: &[String]) -> anyhow::Result<()> {
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    write_tags(state, name, version, tags).await?;
    if domain::fetch_version(backend, cipher, FORMAT, name, version)
        .await?
        .is_none()
    {
        drop_version_tags(backend, cipher, FORMAT, name, version).await?;
    }
    Ok(())
}

async fn write_tags(state: &ArtifactsState, name: &str, version: &str, tags: &[String]) -> anyhow::Result<()> {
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

/// An npm scope is the name of the one namespace that may publish under it
/// (the owner's rule, recorded in kb #229 and #233): `@acme/x` only through `/_packages/acme/npm/`, so no
/// namespace can take another's scope before it publishes there. Unscoped
/// names stay first-come across namespaces.
///
/// `namespace` is [`Caller::publish_namespace`]'s canonical encoding and a
/// scope is `[a-z0-9._-]`, which that encoding leaves as is, so comparing
/// the two bytewise compares the decoded names. A nested group's name holds
/// a `/` (`%2F` here) that no scope can, and a name with uppercase letters
/// can't match a lowercase scope: neither publishes scoped packages, and
/// that is deliberate. Matching a nested group's last segment instead would
/// let whoever creates `<own group>/acme` take `@acme`, and folding case
/// would give `Acme` and `acme`, two namespaces, the same scope.
///
/// A package that already belongs to this namespace keeps taking versions,
/// so a scoped name published before the rule existed stays its owner's;
/// nothing is migrated.
///
/// Checked before the body is read, so a refused publish stores and charges
/// nothing.
async fn check_scope(state: &ArtifactsState, caller: &Caller, namespace: &str, name: &str) -> Result<(), ApiError> {
    let Some((scope, _)) = name.strip_prefix('@').and_then(|scoped| scoped.split_once('/')) else {
        return Ok(());
    };
    if scope == namespace {
        return Ok(());
    }
    let (stored, _) = package::get_package(state.backend.as_ref(), &state.cipher, FORMAT, name).await?;
    if stored.is_some_and(|meta| meta.owner.as_ref() == Some(&caller.owner)) {
        return Ok(());
    }
    // `scope` passed `validate_package_name`, so it is safe to echo.
    Err(ApiError::new(
        ErrorCode::ScopeMismatch,
        format!("the scope @{scope} is published only through the namespace {scope}"),
    )
    .with_hint(format!("publish it through /_packages/{scope}/npm/ instead")))
}

/// `PUT /_packages/npm/{name}`. The body is bounded by the base64 length of
/// `max_blob_bytes` plus [`METADATA_ALLOWANCE_BYTES`] while it streams to
/// disk, before any JSON is parsed or base64 decoded.
///
/// The version is stored before its dist-tags, so a publish that fails in
/// between leaves a version that `latest` doesn't point at yet.
///
/// Everything from the first byte of the body on holds one of
/// `max_concurrent_publishes` slots, including the re-download
/// `storage::blob::upload_blob` makes to verify a tarball it already stores.
pub(crate) async fn handler_publish(
    State(state): State<Arc<ArtifactsState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let caller = Caller::from_headers(&headers, &state)?;
    let namespace = caller.publish_namespace()?;
    validate_package_name(FORMAT, &name).map_err(|e| ApiError::invalid(&e))?;
    let username = caller.authorize(&state, PUBLISH).await?.to_string();
    check_scope(&state, &caller, namespace, &name).await?;
    let slot = state.publish_slot()?;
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
    // A blocking task runs on after its handler is dropped with the
    // connection, so it carries the slot until it is done with the disk.
    let (prepared, slot) = {
        let name = name.clone();
        tokio::task::spawn_blocking(move || (prepare(spooled.path(), &name, max_blob_bytes), slot))
            .await
            .context("the publish body parser stopped")?
    };
    let prepared = prepared?;
    // Again: the sender decides how long the body takes.
    caller.authorize(&state, PUBLISH).await?;
    files::detached(async move {
        let _slot = slot;
        domain::publish_version(
            state.backend.as_ref(),
            &state.cipher,
            &state.removals,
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
                uploaded_by: &username,
                guard: Some(Box::pin(caller.still_publishes(&state, &username))),
            },
        )
        .await?;
        tag_version(&state, &name, &prepared.version, &prepared.tags).await?;
        Ok((StatusCode::CREATED, Json(json!({ "ok": true, "id": name }))).into_response())
    })
    .await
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
    let version = tarball_version(name, filename).ok_or_else(|| ApiError::not_found("no such tarball"))?;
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
    files::head_response(&state, &file).await
}
