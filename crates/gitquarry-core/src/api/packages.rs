//! `/_api/v1/packages/{namespace}/{format}/{package}…`: deleting packages and
//! versions from the registry (kb #205), carried out by
//! `gitquarry-artifacts` over its loopback API.
//!
//! Two things must allow a delete, and each is checked where it is known.
//! The token must hold `packages:write`, checked here before anything else, and
//! hold it over that namespace, checked once it is looked up. The token's owner
//! must be at least a maintainer of the namespace, which artifacts asks core
//! about ([`crate::artifacts_api`]) as it does for every package request; more
//! than publishing asks, since a delete can't be undone.
//!
//! A namespace, package or version that doesn't exist, one the owner can't
//! read and one the token doesn't reach answer the same `not_found`, word for
//! word.

use super::audit;
use super::auth::ApiPrincipal;
use super::error::{ApiError, ErrorCode};
use super::write::{Mode, WriteRequest, parse};
use crate::app::{AppContext, ArtifactsLink};
use crate::auth::access;
use crate::auth::domain::group_lookup;
use crate::auth::entities::Permission;
use crate::storage::entities::OwnerRef;
use crate::validate;
use anyhow::{Context, anyhow};
use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::artifacts::{
    CALLER_HEADER, CALLER_TOKEN_HEADER, CALLER_UID_HEADER, NO_SUCH_PACKAGE, NO_SUCH_PACKAGE_HINT, NamespaceOwner,
    OWNER_HEADER, PackageRemoval,
};
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

const LOG_TARGET: &str = "gitquarry_core::api::packages";

/// A package of thousands of versions takes minutes. Under the lease an
/// `Idempotency-Key` holds while its request runs, so a retry with the same
/// key can't start a second delete next to this one. The delete itself goes
/// on past it.
const TIMEOUT: Duration = Duration::from_secs(240);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

fn no_such_package() -> ApiError {
    ApiError::new(ErrorCode::NotFound, NO_SUCH_PACKAGE).with_hint(NO_SUCH_PACKAGE_HINT)
}

/// What a request names, as the client wrote it. Artifacts validates the
/// format, name and version.
struct Target {
    namespace: String,
    format: String,
    package: String,
    version: Option<String>,
}

impl Target {
    /// Artifacts' URL for it. `path_segments_mut` percent-encodes what would
    /// split or end a segment, but silently drops a dot segment, which would
    /// name something else.
    ///
    /// # Errors
    ///
    /// `not_found` for a dot segment, `internal` for a base URL that can't
    /// carry a path.
    fn url(&self, link: &ArtifactsLink, mode: Mode) -> Result<Url, ApiError> {
        let version = self.version.as_deref();
        let named = [Some(self.format.as_str()), Some(self.package.as_str()), version];
        if named.iter().flatten().any(|segment| matches!(*segment, "." | "..")) {
            return Err(no_such_package());
        }
        let mut url = Url::parse(&link.base_url)
            .context("the [artifacts] URL isn't valid")
            .map_err(|e| ApiError::internal(&e))?;
        url.path_segments_mut()
            .map_err(|()| ApiError::internal(&anyhow!("the [artifacts] URL can't carry a path")))?
            .pop_if_empty()
            .extend(["_internal", "packages", &self.format, &self.package])
            .extend(version.map(|version| ["versions", version]).into_iter().flatten());
        if mode == Mode::DryRun {
            url.query_pairs_mut().append_pair("dry_run", "true");
        }
        Ok(url)
    }
}

/// `DELETE /_api/v1/packages/{namespace}/{format}/{package}`: the package
/// with all its versions. Its name is then free for any namespace.
pub(super) async fn delete_package(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    Path((namespace, format, package)): Path<(String, String, String)>,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let target = Target {
        namespace,
        format,
        package,
        version: None,
    };
    delete(&ctx, &principal, &target, write).await
}

/// `DELETE /_api/v1/packages/{namespace}/{format}/{package}/versions/{version}`:
/// one version. The package stays, even with none left.
pub(super) async fn delete_version(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    Path((namespace, format, package, version)): Path<(String, String, String, String)>,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let target = Target {
        namespace,
        format,
        package,
        version: Some(version),
    };
    delete(&ctx, &principal, &target, write).await
}

async fn delete(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    target: &Target,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    if principal.packages_ceiling() < Some(Permission::Developer) {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "this needs the `packages:write` permission")
                .with_hint("use a token with `packages:write`"),
        );
    }
    let link = ctx.artifacts.as_ref().ok_or_else(|| {
        ApiError::new(
            ErrorCode::ArtifactsUnavailable,
            "the package registry is not configured on this instance",
        )
    })?;
    // The namespace is looked up last, inside `run`: a bad body or a reused
    // `Idempotency-Key` refused only for one that exists would tell it apart.
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let owner = namespace_owner(ctx, principal, &target.namespace).await?;
            let removal = call(link, principal, &owner, target.url(link, mode)?).await?;
            if mode == Mode::Apply {
                let action = removal_action(&removal);
                // The instance-wide trail has it from artifacts already.
                audit::record_in_token_trail(ctx, principal, action, None).await;
            }
            Ok(Json(removal).into_response())
        })
        .await;
    Ok(response)
}

/// # Errors
///
/// `not_found` alike for a namespace nobody has and one whose packages the token
/// may not delete, `internal` on storage failures.
async fn namespace_owner(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    namespace: &str,
) -> Result<NamespaceOwner, ApiError> {
    if validate::validate_package_namespace(namespace).is_err() {
        return Err(no_such_package());
    }
    let owner = deletable_namespace(ctx, principal, namespace)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    owner.ok_or_else(no_such_package)
}

/// `namespace` if it is the token owner's own or a group they are a member of, and the
/// token may delete packages there; artifacts asks what else it takes. Nobody else
/// deletes anything there, and asking artifacts only about a namespace that exists
/// would tell it from one that doesn't.
async fn deletable_namespace(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    namespace: &str,
) -> anyhow::Result<Option<NamespaceOwner>> {
    let user = principal.user();
    if namespace == user.username {
        let owner = OwnerRef::User(user.uid.clone());
        let ceiling = principal.packages_ceiling_in(ctx, &owner).await?;
        return Ok((ceiling >= Some(Permission::Developer)).then(|| NamespaceOwner::User(user.uid.clone())));
    }
    let chain = group_lookup::chain_at(ctx, namespace, false, |chain| {
        chain.last().is_some_and(|group| group.name == namespace)
            && access::is_group_member(&user.uid, chain)
            && principal.packages_ceiling_over(chain) >= Some(Permission::Developer)
    });
    let group = chain.await?.and_then(|mut chain| chain.pop());
    Ok(group.map(|group| NamespaceOwner::Group(group.uid)))
}

/// The audit action a delete is recorded under, in both trails.
pub(crate) fn removal_action(removal: &PackageRemoval) -> &'static str {
    if removal.package_removed {
        "package.delete"
    } else {
        "package.delete_version"
    }
}

/// Only the words of a refusal written for the requester are passed on.
#[derive(Deserialize)]
struct Refusal {
    message: String,
    hint: Option<String>,
}

async fn call(
    link: &ArtifactsLink,
    principal: &ApiPrincipal,
    owner: &NamespaceOwner,
    url: Url,
) -> Result<PackageRemoval, ApiError> {
    let unreachable = |what: &str| {
        tracing::error!(target: LOG_TARGET, %url, "{what}");
        ApiError::new(ErrorCode::ArtifactsUnreachable, "the package registry did not answer")
    };
    let response = link
        .http
        .delete(url.clone())
        .timeout(TIMEOUT)
        .header(CALLER_HEADER, &principal.user().username)
        .header(CALLER_UID_HEADER, principal.user().uid.as_str())
        .header(CALLER_TOKEN_HEADER, principal.token().uid.as_str())
        .header(OWNER_HEADER, owner.to_string())
        .signed(&link.internal_token)
        .send()
        .await
        .map_err(|e| unreachable(&format!("couldn't reach gitquarry-artifacts: {e}")))?;
    let status = response.status();
    if status.is_success() {
        return response
            .json()
            .await
            .map_err(|e| unreachable(&format!("gitquarry-artifacts' answer can't be read: {e}")));
    }
    let code = match status {
        StatusCode::NOT_FOUND => return Err(no_such_package()),
        StatusCode::BAD_REQUEST => ErrorCode::InvalidParameter,
        StatusCode::FORBIDDEN => ErrorCode::Forbidden,
        // Load, or a failure of artifacts or of core's own signature: nothing
        // the request can change.
        _ => return Err(unreachable(&format!("gitquarry-artifacts answered {status}"))),
    };
    let refusal: Refusal = response
        .json()
        .await
        .map_err(|e| unreachable(&format!("gitquarry-artifacts' {status} can't be read: {e}")))?;
    let error = ApiError::new(code, refusal.message);
    Err(match refusal.hint {
        Some(hint) => error.with_hint(hint),
        None => error,
    })
}
