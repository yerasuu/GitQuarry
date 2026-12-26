//! `npm unpublish`, as npm's client does it
//! ([libnpmpublish](https://github.com/npm/cli/blob/latest/workspaces/libnpmpublish/lib/unpublish.js)),
//! over the registry API it inherited from CouchDB. The client reads the
//! packument and its `_rev`, then:
//!
//! - for a whole package, or its last version, sends
//!   `DELETE /{name}/-rev/{rev}`;
//! - for one version, sends the packument back without it,
//!   `PUT /{name}/-rev/{rev}`, reads it again, and sends
//!   `DELETE /{name}/-/{filename}/-rev/{rev}` for the tarball.
//!
//! The version, tarball included, is deleted by the `PUT`; the last request
//! only confirms it.

use super::{FORMAT, METADATA_ALLOWANCE_BYTES, invalid, tarball_version};
use crate::domain::package as domain;
use crate::error::Refused;
use crate::state::ArtifactsState;
use crate::storage::package::{self, PackageTags};
use crate::validate::{validate_filename, validate_package_name};
use crate::web::caller::Caller;
use crate::web::error::{ApiError, ErrorCode};
use crate::web::files;
use crate::web::removal::{self, Scope};
use anyhow::Context;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use gitquarry_wire::hex;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Builds a packument's `_rev`: a hash of which versions the package has and
/// where its dist-tags point, so an unpublish worked out from an older
/// packument is refused instead of deleting what was published since.
#[derive(Default)]
pub(super) struct Revision(Sha256);

impl Revision {
    /// Takes the versions in listing order.
    pub(super) fn version(&mut self, version: &str) {
        // No version or tag holds a newline (`validate_version`).
        self.0.update(version);
        self.0.update(b"\n");
    }

    pub(super) fn finish(mut self, tags: &PackageTags) -> String {
        for (tag, version) in &tags.0 {
            self.0.update(format!("\n{tag}\n{version}"));
        }
        // CouchDB's `<generation>-<hash>` shape; there is no generation here.
        format!("1-{}", hex::encode(&self.0.finalize()[..16]))
    }
}

/// The package's stored versions, once `rev` is found to be its current
/// revision.
async fn current_versions(state: &ArtifactsState, name: &str, rev: &str) -> Result<Vec<String>, ApiError> {
    let versions = removal::version_names(state, FORMAT, name).await?;
    let (tags, _) = package::get_tags(state.backend.as_ref(), &state.cipher, FORMAT, name).await?;
    let mut current = Revision::default();
    versions.iter().for_each(|version| current.version(version));
    if current.finish(&tags) != rev {
        return Err(ApiError::new(
            ErrorCode::StaleRevision,
            "this package changed since its metadata was read; nothing was deleted",
        )
        .with_hint("run npm unpublish again"));
    }
    Ok(versions)
}

/// Checks what every route here checks before it looks at anything else.
async fn authorized(
    state: &Arc<ArtifactsState>,
    headers: &HeaderMap,
    name: &str,
) -> Result<(Caller, String), ApiError> {
    let caller = Caller::from_headers(headers, state)?;
    // Before the name is looked at, as in `removal::remove`.
    let username = caller.authorize_delete(state).await?.to_string();
    validate_package_name(FORMAT, name).map_err(|e| ApiError::invalid(&e))?;
    removal::require_package(state, &caller, FORMAT, name).await?;
    Ok((caller, username))
}

pub(crate) async fn handler_unpublish_package(
    State(state): State<Arc<ArtifactsState>>,
    Path((name, rev)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let (caller, username) = authorized(&state, &headers, &name).await?;
    current_versions(&state, &name, &rev).await?;
    removal::run(&state, caller, username, FORMAT.to_string(), name, Scope::Package).await?;
    Ok(Json(json!({ "ok": true })))
}

/// The packument npm sends back, of which only the versions it still lists
/// matter.
#[derive(Deserialize)]
struct Remaining {
    name: String,
    versions: BTreeMap<String, IgnoredAny>,
}

/// Deletes the one version the body leaves out. Nothing else in the body is
/// applied: the server moves the dist-tags itself, and a body that would
/// delete several versions, as a cut-off or hand-made one could, is refused.
pub(crate) async fn handler_unpublish_version(
    State(state): State<Arc<ArtifactsState>>,
    Path((name, rev)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    let (caller, username) = authorized(&state, &headers, &name).await?;
    let remaining = {
        // The body takes disk as a publish's does.
        let slot = state.publish_slot()?;
        let limit = state
            .limits
            .max_packument_bytes
            .saturating_add(METADATA_ALLOWANCE_BYTES);
        let spooled = files::spool_body(body, limit).await?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let file = std::fs::File::open(spooled.path()).context("opening the spooled packument")?;
            serde_json::from_reader::<_, Remaining>(std::io::BufReader::new(file))
                .map_err(|_| invalid("the body is not a packument"))
        })
        .await
        .context("the packument parser stopped")??
    };
    // Again: the sender decides how long the body takes.
    caller.authorize_delete(&state).await?;
    if remaining.name != name {
        return Err(invalid("the packument names another package"));
    }
    let versions = current_versions(&state, &name, &rev).await?;
    if remaining.versions.keys().any(|version| !versions.contains(version)) {
        return Err(invalid("the packument lists a version that isn't published"));
    }
    let mut gone = versions
        .into_iter()
        .filter(|version| !remaining.versions.contains_key(version));
    let (Some(version), None) = (gone.next(), gone.next()) else {
        return Err(invalid("an unpublish leaves out exactly one version of the packument"));
    };
    removal::run(
        &state,
        caller,
        username,
        FORMAT.to_string(),
        name,
        Scope::Version(version),
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

/// Deletes nothing: the tarball went with its version. The revision is not
/// checked, since there is nothing left it could protect.
pub(crate) async fn handler_unpublish_tarball(
    State(state): State<Arc<ArtifactsState>>,
    Path((name, filename, _rev)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    authorized(&state, &headers, &name).await?;
    validate_filename(&filename).map_err(|e| ApiError::invalid(&e))?;
    let version = tarball_version(&name, &filename).ok_or_else(|| ApiError::refused(&Refused::NoSuchPackage))?;
    let stored = domain::fetch_version(state.backend.as_ref(), &state.cipher, FORMAT, &name, version).await?;
    if stored.is_some() {
        return Err(
            ApiError::new(ErrorCode::VersionExists, "a tarball is deleted only with its version")
                .with_hint("run npm unpublish, which deletes both"),
        );
    }
    Ok(Json(json!({ "ok": true })))
}
