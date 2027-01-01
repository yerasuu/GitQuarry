//! Loopback-only `/_internal/artifacts/*` API — what a `gitquarry-artifacts`
//! process calls into core for (`docs/artifacts-concept.md`). Its own
//! listener, apart from [`crate::tracker_api`] and federation's
//! [`crate::internal_api`], so each optional module keeps its own
//! `internal_bind`/`internal_token` pair and never reaches another's routes.
//! Registered only when `[artifacts]` is present in `gitquarry.toml`
//! (`config::ArtifactsSection`); bound to `internal_bind` (keeping that
//! loopback-only is the operator's job) and, defense in depth, every request
//! must also carry `internal_token` in `X-Internal-Token`, compared in
//! constant time by [`gitquarry_wire::ipc::require_internal_token`].
//!
//! It also takes what artifacts deleted, for the instance's audit trail,
//! which is core's to write.
//!
//! Artifacts never receives a [`Permission`] or a `User` over this API: core
//! makes every access decision and answers only yes or no.

use crate::api::auth::ApiPrincipal;
use crate::api::packages::removal_action;
use crate::app::{AppContext, REQUEST_BACKEND};
use crate::auth::access;
use crate::auth::entities::{Permission, User};
use crate::storage::audit;
use crate::storage::entities::OwnerRef;
use crate::storage::uid::Uid;
use crate::validate;
use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use gitquarry_wire::artifacts::{
    NamespaceOwner, NamespacePermissionRequest, NamespacePermissionResponse, PackageRemovalReport, PermissionLevel,
};
use gitquarry_wire::ipc::AcceptedTokens;
use gitquarry_wire::ipc::json_error;
use gitquarry_wire::without_contents;
use std::sync::Arc;

/// Serves the artifacts routes on `bind` until the listener fails.
///
/// # Errors
///
/// When `bind` can't be bound, or the server stops with an I/O error.
pub async fn run_server(bind: &str, ctx: Arc<AppContext>, accepted: AcceptedTokens) -> Result<()> {
    let accepted = Arc::new(accepted);
    let app = router(ctx).layer(axum::middleware::from_fn(move |req, next| {
        let accepted = Arc::clone(&accepted);
        async move { gitquarry_wire::ipc::require_internal_token(&accepted, req, next).await }
    }));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding the artifacts internal API to {bind}"))?;
    axum::serve(listener, app)
        .await
        .context("the artifacts internal API server failed")
}

fn router(ctx: Arc<AppContext>) -> Router {
    Router::new()
        .route(
            "/_internal/artifacts/namespace-permission",
            post(handler_namespace_permission),
        )
        .route("/_internal/artifacts/package-removal", post(handler_package_removal))
        // Artifacts stops waiting for an answer after a while.
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&ctx),
            crate::finish_writes::middleware,
        ))
        .with_state(ctx)
}

/// A read that failed is a 500, never `ok: false`: a denial would hide the
/// fault behind a refused publish. The cause stays in core's log.
fn storage_failure(what: &str, error: &anyhow::Error) -> Response {
    tracing::error!(target: "gitquarry_core::artifacts_api", error = %without_contents(error), "{what} failed");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{what} failed"))
}

fn owner_ref(owner: NamespaceOwner) -> OwnerRef {
    match owner {
        NamespaceOwner::User(uid) => OwnerRef::User(uid),
        NamespaceOwner::Group(uid) => OwnerRef::Group(uid),
    }
}

fn permission(level: PermissionLevel) -> Permission {
    match level {
        PermissionLevel::Guest => Permission::Guest,
        PermissionLevel::Reporter => Permission::Reporter,
        PermissionLevel::Developer => Permission::Developer,
        PermissionLevel::Maintainer => Permission::Maintainer,
        PermissionLevel::Owner => Permission::Owner,
    }
}

fn decision(ok: bool) -> Response {
    let body = serde_json::to_vec(&NamespacePermissionResponse { ok }).unwrap_or_else(|_| b"{}".to_vec());
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// Whether the token `uid` of `user` lets them have `needed` over `owner`, by the
/// backend in scope. No permission on packages is above writing them, which is
/// all a delete asks of a token.
async fn token_allows(ctx: &AppContext, uid: &Uid, user: &User, owner: &OwnerRef, needed: Permission) -> Result<bool> {
    let Some(principal) = ApiPrincipal::of_token(ctx, uid, user.clone()).await? else {
        return Ok(false);
    };
    let ceiling = principal.packages_ceiling_in(ctx, owner).await?;
    Ok(ceiling >= Some(needed.min(Permission::Developer)))
}

/// `POST /_internal/artifacts/namespace-permission` — does the account `user_uid`
/// hold at least `require` over `owner`? Decided by
/// [`access::effective_namespace_permission_for_user`], and for a request that
/// came with an API token by what is left of that token too: it may have been
/// revoked or narrowed since the request was let through.
///
/// A user, group or token that doesn't exist is `ok: false`, not a 404:
/// artifacts treats every non-2xx as core being unavailable, and a missing
/// account holds no permission anywhere. So is a name that is another account's
/// now. A malformed request is a 400, one without the account's uid included.
async fn handler_namespace_permission(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(request) = serde_json::from_slice::<NamespacePermissionRequest>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    if let Err(e) = access::validate_username(&request.username) {
        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
    }
    if let Err(e) = validate::validate_owner_uid(request.user_uid.as_str()) {
        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
    }
    let (NamespaceOwner::User(uid) | NamespaceOwner::Group(uid)) = &request.owner;
    if let Err(e) = validate::validate_owner_uid(uid.as_str()) {
        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
    }
    if let Some(token) = &request.token
        && let Err(e) = validate::validate_owner_uid(token.as_str())
    {
        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
    }
    // More than a reader's level is asked for a publish or a delete, which must
    // not rest on a membership that another process has just removed.
    let needed = permission(request.require);
    let backend = match needed >= Permission::Developer {
        true => ctx.latest_backend(),
        false => ctx.backend(),
    };
    let user = match access::get_user(backend.as_ref(), &ctx.cipher, &request.username).await {
        Ok((Some(user), _)) if user.uid == request.user_uid => user,
        Ok(_) => return decision(false),
        Err(e) => return storage_failure("reading the user", &e),
    };
    let owner = owner_ref(request.owner);
    if let Some(token) = &request.token {
        let allowed = token_allows(&ctx, token, &user, &owner, needed);
        match REQUEST_BACKEND.scope(Arc::clone(&backend), allowed).await {
            Ok(true) => {}
            Ok(false) => return decision(false),
            Err(e) => return storage_failure("reading the token", &e),
        }
    }
    match access::effective_namespace_permission_for_user(backend.as_ref(), &ctx.cipher, &user, &owner).await {
        Ok(effective) => decision(effective >= Some(needed)),
        Err(e) => storage_failure("resolving the namespace permission", &e),
    }
}

/// How many versions one audit entry names; a package can have thousands.
const AUDITED_VERSIONS: usize = 50;

/// `POST /_internal/artifacts/package-removal`: records what artifacts
/// deleted in the instance-wide audit trail, as the user who asked for it.
/// The namespace is named as it is called now, or by its uid once its user
/// or group is gone.
async fn handler_package_removal(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(report) = serde_json::from_slice::<PackageRemovalReport>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    if let Err(e) = access::validate_username(&report.username) {
        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
    }
    let (NamespaceOwner::User(uid) | NamespaceOwner::Group(uid)) = &report.owner;
    if let Err(e) = validate::validate_owner_uid(uid.as_str()) {
        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
    }
    if let Some(token) = &report.token
        && let Err(e) = validate::validate_owner_uid(token.as_str())
    {
        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
    }
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let name = match &report.owner {
        NamespaceOwner::User(uid) => access::resolve_user_uid(backend.as_ref(), cipher, uid)
            .await
            .map(|user| user.map(|user| user.username)),
        NamespaceOwner::Group(uid) => access::resolve_group_uid(backend.as_ref(), cipher, uid)
            .await
            .map(|group| group.map(|group| group.name)),
    };
    // A name that can't be read must not cost the entry.
    let namespace = name.ok().flatten().unwrap_or_else(|| report.owner.to_string());
    let removal = &report.removal;
    let versions = removal.versions.len();
    let mut detail = removal
        .versions
        .iter()
        .take(AUDITED_VERSIONS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if versions > AUDITED_VERSIONS {
        detail.push_str(&format!(" and {} more", versions - AUDITED_VERSIONS));
    }
    if !report.complete {
        detail.push_str(" (the delete then failed)");
    }
    if let Some(token) = &report.token {
        detail = audit::by_token(token, Some(detail));
    }
    let target = format!("{namespace}/{}/{}", removal.format, removal.name);
    let action = removal_action(removal);
    audit::record(
        backend.as_ref(),
        cipher,
        &report.username,
        action,
        &target,
        Some(detail),
    )
    .await;
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], "{}").into_response()
}
