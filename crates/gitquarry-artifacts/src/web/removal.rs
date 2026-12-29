//! Deleting versions and packages: what every route that does it shares, and
//! the two routes core's `/_api/v1/packages` calls,
//! `DELETE /_internal/packages/{format}/{name}[/versions/{version}]`. Those
//! sit outside `/_packages/`, the only prefix core's public proxy forwards
//! to, so a client reaches them through the API alone.
//!
//! A caller who can't read the namespace is answered as if the package
//! didn't exist (`Caller::authorize_delete`).

use super::caller::Caller;
use super::error::{ApiError, ErrorCode};
use super::files;
use crate::domain::removal::{self, Removed, Target};
use crate::error::Refused;
use crate::state::ArtifactsState;
use crate::storage::package;
use crate::validate::{validate_package_name, validate_version};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use gitquarry_wire::artifacts::{PackageRemoval, PackageRemovalReport};
use gitquarry_wire::without_contents;
use serde::Deserialize;
use std::sync::Arc;

pub(crate) enum Scope {
    Package,
    Version(String),
}

/// Deletes what `scope` says of the caller's package and reports it to core
/// for the audit trail. Runs to its end even if the client hangs up, so that
/// everything deleted is reported and its blobs reclaimed.
///
/// `username` is what `caller.authorize_delete` returned.
pub(crate) async fn run(
    state: &Arc<ArtifactsState>,
    caller: Caller,
    username: String,
    format: String,
    name: String,
    scope: Scope,
) -> Result<PackageRemoval, ApiError> {
    let state = Arc::clone(state);
    files::detached(async move {
        let mut removed = Removed::default();
        let target = Target {
            owner: &caller.owner,
            format: &format,
            name: &name,
        };
        let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
        let outcome = match &scope {
            Scope::Package => removal::delete_package(backend, cipher, &state.removals, &target, &mut removed).await,
            Scope::Version(version) => {
                removal::delete_version(backend, cipher, &state.removals, &target, version, &mut removed).await
            }
        };
        let removal = PackageRemoval {
            format,
            name,
            versions: removed.versions,
            package_removed: removed.package,
            freed_bytes: Some(removed.freed_bytes),
        };
        if !removal.versions.is_empty() || removal.package_removed {
            let report = PackageRemovalReport {
                username,
                token: caller.token,
                owner: caller.owner,
                removal: removal.clone(),
                complete: outcome.is_ok(),
            };
            audit(&state, &report).await;
        }
        outcome?;
        Ok(removal)
    })
    .await
}

/// The delete already happened, so a report core didn't take can't undo it;
/// the log then holds the only record, whole.
async fn audit(state: &ArtifactsState, report: &PackageRemovalReport) {
    let PackageRemoval {
        format,
        name,
        versions,
        package_removed,
        freed_bytes,
    } = &report.removal;
    tracing::info!(
        target: "gitquarry_artifacts::web",
        caller = %report.username,
        owner = %report.owner,
        format,
        name,
        ?versions,
        package_removed,
        ?freed_bytes,
        complete = report.complete,
        "package data deleted"
    );
    if let Err(err) = state.core.report_removal(report).await {
        tracing::error!(
            target: "gitquarry_artifacts::web",
            caller = %report.username,
            format,
            name,
            error = %without_contents(&err),
            "core didn't take a delete for its audit trail"
        );
    }
}

#[derive(Deserialize)]
pub(crate) struct Options {
    #[serde(default)]
    dry_run: bool,
}

pub(crate) async fn handler_package(
    State(state): State<Arc<ArtifactsState>>,
    Path((format, name)): Path<(String, String)>,
    Query(options): Query<Options>,
    headers: HeaderMap,
) -> Result<Json<PackageRemoval>, ApiError> {
    remove(&state, &headers, format, name, Scope::Package, &options).await
}

pub(crate) async fn handler_version(
    State(state): State<Arc<ArtifactsState>>,
    Path((format, name, version)): Path<(String, String, String)>,
    Query(options): Query<Options>,
    headers: HeaderMap,
) -> Result<Json<PackageRemoval>, ApiError> {
    remove(&state, &headers, format, name, Scope::Version(version), &options).await
}

async fn remove(
    state: &Arc<ArtifactsState>,
    headers: &HeaderMap,
    format: String,
    name: String,
    scope: Scope,
    options: &Options,
) -> Result<Json<PackageRemoval>, ApiError> {
    let caller = Caller::from_headers(headers, state)?;
    // Before the names are looked at: a 400 for a bad one would tell a caller
    // who can't read the namespace that it exists.
    let username = caller.authorize_delete(state).await?.to_string();
    validate_package_name(&format, &name).map_err(|e| ApiError::invalid(&e))?;
    if let Scope::Version(version) = &scope {
        validate_version(version).map_err(|e| ApiError::invalid(&e))?;
    }
    if options.dry_run {
        return Ok(Json(preview(state, &caller, format, name, scope).await?));
    }
    Ok(Json(run(state, caller, username, format, name, scope).await?))
}

async fn preview(
    state: &ArtifactsState,
    caller: &Caller,
    format: String,
    name: String,
    scope: Scope,
) -> Result<PackageRemoval, ApiError> {
    require_package(state, caller, &format, &name).await?;
    let stored = version_names(state, &format, &name).await?;
    let (versions, package_removed) = match scope {
        Scope::Package => (stored, true),
        Scope::Version(version) if stored.contains(&version) => (vec![version], false),
        Scope::Version(_) => return Err(ApiError::refused(&Refused::NoSuchPackage)),
    };
    Ok(PackageRemoval {
        format,
        name,
        versions,
        package_removed,
        freed_bytes: None,
    })
}

/// # Errors
///
/// 404 unless the package belongs to the caller's namespace, in the same
/// words as for a namespace the caller can't read.
pub(crate) async fn require_package(
    state: &ArtifactsState,
    caller: &Caller,
    format: &str,
    name: &str,
) -> Result<(), ApiError> {
    files::owned_package(state, format, name, &caller.owner)
        .await
        .map(drop)
        .map_err(|err| match err.code() {
            ErrorCode::NotFound => ApiError::refused(&Refused::NoSuchPackage),
            _ => err,
        })
}

/// Every version of the package, in listing order.
pub(crate) async fn version_names(state: &ArtifactsState, format: &str, name: &str) -> Result<Vec<String>, ApiError> {
    let mut names = Vec::new();
    let mut after = None;
    loop {
        let page = package::list_package_version_names(
            state.backend.as_ref(),
            format,
            name,
            after.as_deref(),
            package::MAX_PAGE_LEN,
        )
        .await?;
        names.extend(page.items);
        after = page.next_after;
        if after.is_none() {
            return Ok(names);
        }
    }
}
