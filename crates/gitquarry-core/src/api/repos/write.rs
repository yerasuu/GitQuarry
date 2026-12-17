use super::{Facts, RepoBody, Target, default_branch, target};
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::write::{Mode, WriteRequest};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain;
use crate::storage::Cas;
use crate::storage::audit;
use crate::storage::entities::{RepoConfig, Visibility};
use crate::validate;
use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;

/// A JSON object body, unknown fields refused so a misspelt one is an
/// error instead of a setting silently left alone. An empty body is `{}`.
fn parse<T: DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    let body: &[u8] = if body.is_empty() { b"{}" } else { body };
    serde_json::from_slice(body).map_err(|e| {
        ApiError::new(ErrorCode::InvalidParameter, format!("invalid request body: {e}"))
            .with_hint("send a JSON object with only the documented fields")
    })
}

fn invalid(e: &anyhow::Error) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, e.to_string())
}

fn already_exists(full_name: &str) -> ApiError {
    ApiError::new(
        ErrorCode::AlreadyExists,
        format!("a repo named `{full_name}` already exists"),
    )
    .with_hint("pick another `name`")
}

fn description(raw: Option<&str>) -> Result<Option<Option<String>>, ApiError> {
    raw.map(|d| validate::validate_repo_description(d).map_err(|e| invalid(&e)))
        .transpose()
}

/// Whether a create or fork's destination name is taken, for a dry run;
/// the real write learns it from the domain call claiming the name.
async fn taken(ctx: &AppContext, full_name: &str) -> Result<bool, ApiError> {
    Ok(ctx
        .resolve_repo(full_name)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .is_some())
}

fn created(full_name: &str, body: RepoBody) -> Response {
    (
        StatusCode::CREATED,
        [(header::LOCATION, format!("{}/repos/{full_name}", crate::api::PREFIX))],
        Json(body),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    /// A username or group; the token owner's own username when absent.
    namespace: Option<String>,
    name: String,
    description: Option<String>,
    /// `private` when absent: an agent leaving it out should not publish.
    visibility: Option<Visibility>,
}

/// `POST /_api/v1/repos`: an empty repo, as `/_new` makes one. The same
/// operator gate as `/_new` (the owner is an instance admin) and the
/// `repo:admin` scope, since the token names no repo this could be capped
/// by.
pub(in crate::api) async fn create(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    if principal.scope_ceiling(Area::Repo) < Some(Permission::Owner) {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "creating a repo needs the `repo:admin` scope")
                .with_hint("use a token with `repo:admin`, or fork an existing repo with `repo:write`"),
        );
    }
    if !principal.user().is_admin {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "creating a repo is for instance admins")
                .with_hint("fork an existing repo instead, or ask an admin to create it"),
        );
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: CreateBody = parse(&body)?;
            let user = principal.user();
            let namespace = body.namespace.as_deref().map_or(user.username.as_str(), str::trim);
            let owner = domain::repo::resolve_owner_ref(ctx, namespace)
                .await
                .map_err(|e| ApiError::internal(&e))?
                .ok_or_else(|| {
                    ApiError::new(
                        ErrorCode::InvalidParameter,
                        format!("no user or group named `{namespace}`"),
                    )
                })?;
            let (display_name, full_name) =
                domain::repo::new_repo_name(namespace, &body.name, Locale::DEFAULT).map_err(|e| invalid(&e))?;
            let description = description(body.description.as_deref())?.flatten();
            let config = RepoConfig {
                display_name: Some(display_name),
                description,
                visibility: body.visibility.unwrap_or(Visibility::Private),
                ..Default::default()
            };
            if mode == Mode::DryRun {
                if taken(ctx, &full_name).await? {
                    return Err(already_exists(&full_name));
                }
                let facts = Facts {
                    uid: None,
                    default_branch: None,
                    permission: None,
                };
                return Ok(Json(RepoBody::new(ctx, headers, &full_name, config, facts)).into_response());
            }
            let resolved = domain::repo::create(
                ctx,
                &full_name,
                config.display_name.clone(),
                Some(owner),
                config.description.clone(),
                config.visibility,
            )
            .await
            .map_err(|e| ApiError::internal(&e))?
            .ok_or_else(|| already_exists(&full_name))?;
            audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &user.username,
                "repo.create",
                &full_name,
                None,
            )
            .await;
            let facts = Facts {
                uid: Some(resolved.uid),
                default_branch: None,
                permission: None,
            };
            Ok(created(
                &full_name,
                RepoBody::new(ctx, headers, &full_name, config, facts),
            ))
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForkBody {
    /// The token owner's own username, or a group they own; their own
    /// username when absent.
    namespace: Option<String>,
    /// The source's own name when absent.
    name: Option<String>,
}

/// `POST /_api/v1/forks/{namespace/name}`: a copy of the repo into the
/// owner's namespace or a group they own, as `/_fork` makes one. Needs read
/// on the source and the `repo:write` scope.
pub(in crate::api) async fn fork(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let source = target(&ctx, path).await?;
    principal
        .require(
            &ctx,
            Area::Repo,
            &source.resolved.uid,
            &source.full_name,
            Permission::Reporter,
        )
        .await?;
    if principal.scope_ceiling(Area::Repo) < Some(Permission::Developer) {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "forking a repo needs the `repo:write` scope")
                .with_hint("use a token with `repo:write` or `repo:admin`"),
        );
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: ForkBody = parse(&body)?;
            let user = principal.user();
            let namespace = body.namespace.as_deref().map_or(user.username.as_str(), str::trim);
            let owner = domain::repo::fork_owner(ctx, user, namespace)
                .await
                .map_err(|e| ApiError::internal(&e))?
                .ok_or_else(|| {
                    ApiError::new(ErrorCode::Forbidden, format!("can't fork into `{namespace}`"))
                        .with_hint("fork into your own username or a group you own")
                })?;
            let source_name = source
                .full_name
                .rsplit_once('/')
                .map_or(source.full_name.as_str(), |(_, n)| n);
            let name = body.name.as_deref().unwrap_or(source_name);
            let (display_name, dest) =
                domain::repo::new_repo_name(namespace, name, Locale::DEFAULT).map_err(|e| invalid(&e))?;
            let Target {
                full_name: source_full_name,
                resolved: source_resolved,
                config: source_config,
            } = source;
            if mode == Mode::DryRun {
                if taken(ctx, &dest).await? {
                    return Err(already_exists(&dest));
                }
                let config = RepoConfig {
                    display_name: Some(display_name),
                    description: source_config.description,
                    visibility: source_config.visibility,
                    ..Default::default()
                };
                let facts = Facts {
                    uid: None,
                    default_branch: default_branch(&source_resolved.remote).await?,
                    permission: None,
                };
                return Ok(Json(RepoBody::new(ctx, headers, &dest, config, facts)).into_response());
            }
            let resolved = domain::repo::fork(ctx, &source_resolved, &dest, Some(display_name), owner, Locale::DEFAULT)
                .await
                .map_err(|e| ApiError::internal(&e))?
                .ok_or_else(|| already_exists(&dest))?;
            audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &user.username,
                "repo.fork",
                &dest,
                Some(source_full_name),
            )
            .await;
            let (config, _) = resolved
                .remote
                .get_repo_config()
                .await
                .map_err(|e| ApiError::internal(&e))?;
            let facts = Facts {
                default_branch: default_branch(&resolved.remote).await?,
                uid: Some(resolved.uid),
                permission: None,
            };
            Ok(created(&dest, RepoBody::new(ctx, headers, &dest, config, facts)))
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    /// `""` clears it.
    description: Option<String>,
    visibility: Option<Visibility>,
    archived: Option<bool>,
}

/// `PATCH /_api/v1/repos/{namespace/name}`: the fields given, the rest left
/// as they are. The settings tier (`Maintainer`), as the web UI's general
/// settings need, which only `repo:admin` reaches.
pub(in crate::api) async fn update(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let target = target(&ctx, path).await?;
    let permission = principal
        .require(
            &ctx,
            Area::Repo,
            &target.resolved.uid,
            &target.full_name,
            Permission::Maintainer,
        )
        .await?;
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: UpdateBody = parse(&body)?;
            let Target {
                full_name,
                resolved,
                config: current,
            } = target;
            let patch = domain::repo::ConfPatch {
                description: description(body.description.as_deref())?.unwrap_or(current.description),
                owner: domain::repo::namespace_owner(ctx, &full_name)
                    .await
                    .map_err(|e| ApiError::internal(&e))?,
                visibility: body.visibility.unwrap_or(current.visibility),
                archived: body.archived.unwrap_or(current.archived),
                is_template: current.is_template,
            };
            let config = RepoConfig {
                description: patch.description.clone(),
                visibility: patch.visibility,
                archived: patch.archived,
                display_name: current.display_name,
                ..Default::default()
            };
            if mode == Mode::Apply {
                let archived = patch.archived;
                let is_template = patch.is_template;
                match domain::repo::set_conf(ctx, &resolved, patch)
                    .await
                    .map_err(|e| ApiError::internal(&e))?
                {
                    (Cas::Ok, true) => {
                        audit::record(
                            ctx.backend().as_ref(),
                            &ctx.cipher,
                            &principal.user().username,
                            "repo.set_conf",
                            &full_name,
                            Some(format!("archived={archived} is_template={is_template}")),
                        )
                        .await;
                    }
                    (Cas::Ok, false) => {}
                    (Cas::Conflict, _) => {
                        return Err(ApiError::new(
                            ErrorCode::EditConflict,
                            "the repo's settings changed while this request ran",
                        )
                        .with_hint("read the repo again and retry under a new Idempotency-Key"));
                    }
                }
            }
            let facts = Facts {
                default_branch: default_branch(&resolved.remote).await?,
                uid: Some(resolved.uid),
                permission: Some(permission),
            };
            Ok(Json(RepoBody::new(ctx, headers, &full_name, config, facts)).into_response())
        })
        .await;
    Ok(response)
}
