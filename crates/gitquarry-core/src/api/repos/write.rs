use super::{RepoBody, RepoUid, Target, default_branch, path, repo, repo_resource};
use crate::api::audit;
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::limits;
use crate::api::resource::{IfMatch, Operation, Resource};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::{AppContext, REQUEST_BACKEND, ResolvedRepo};
use crate::auth::access::{self, CreatedRepo};
use crate::auth::entities::Permission;
use crate::auth::token_permissions::{CreateIn, Level, Subject};
use crate::copy_slots::TooManyCopies;
use crate::domain;
use crate::owner_quota::OverQuota;
use crate::repo_quota::{self, TooManyRepos};
use crate::storage::Cas;
use crate::storage::entities::{OwnerRef, RepoConfig, Visibility};
use crate::storage::remote::{AccessLost, WriteGuard};
use crate::storage::settings;
use crate::storage::uid::Uid;
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use gitquarry_wire::without_contents;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::Arc;
use tracing::error;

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

fn create_error(e: &anyhow::Error) -> ApiError {
    match e.downcast_ref::<TooManyRepos>() {
        Some(refused) => ApiError::new(ErrorCode::Forbidden, refused.to_string())
            .with_hint("use another namespace you own, or ask an admin to purge deleted repos or raise the limit"),
        None => ApiError::internal(e),
    }
}

fn copy_error(e: &anyhow::Error) -> ApiError {
    match e.downcast_ref::<OverQuota>() {
        Some(refused) => ApiError::new(ErrorCode::Forbidden, refused.to_string())
            .with_hint("free space in that namespace, fork into another one, or ask an admin for a larger quota"),
        None => create_error(e),
    }
}

fn description(raw: Option<&str>) -> Result<Option<Option<String>>, ApiError> {
    raw.map(|d| validate::validate_repo_description(d).map_err(|e| invalid(&e)))
        .transpose()
}

/// Whether a create or fork's destination name is taken, for a dry run;
/// the real write learns it from the domain call claiming the name.
async fn taken(ctx: &AppContext, full_name: &str) -> Result<bool, ApiError> {
    Ok(
        settings::repo_name_claim(ctx.backend().as_ref(), &ctx.cipher, full_name)
            .await
            .map_err(|e| ApiError::internal(&e))?
            .is_some(),
    )
}

/// Records `repo_uid` as made by this request's token, which is what lets
/// the token add it to its own scope later (`api::tokens`). Runs once the
/// repo exists, since the create mints its uid. A failure leaves a repo the
/// token can't add, never one it shouldn't, and the repo is there either
/// way, so the create still answers `201`.
async fn record_provenance(ctx: &AppContext, principal: &ApiPrincipal, repo_uid: &Uid) {
    let token_uid = &principal.token().uid;
    let entry = CreatedRepo { paths: BTreeSet::new() };
    if let Err(e) = access::record_created_repo(ctx.backend().as_ref(), &ctx.cipher, token_uid, repo_uid, &entry).await
    {
        error!(target: "gitquarry::api", token = %token_uid, repo = %repo_uid, error = %without_contents(&e),
            "couldn't record which token made a repo; the token can't add it to its scope");
    }
}

/// What the token may do on the repo it just made: nothing until it adds it,
/// unless it was made in a place the token has.
async fn permission_on_new(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    repo_uid: &Uid,
    full_name: &str,
) -> Result<Option<Permission>, ApiError> {
    let permission = principal.permission_on(ctx, Area::Repo, repo_uid, full_name).await;
    permission.map_err(|e| ApiError::internal(&e))
}

fn created(uid: &Uid, body: Resource<RepoBody>) -> Response {
    (
        StatusCode::CREATED,
        [(header::LOCATION, format!("{}{}", crate::api::PREFIX, path(uid)))],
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

/// `POST /_api/v1/repos`: an empty repo, as `/_new` makes one, where the token
/// makes them ([`domain::repo::token_repo_owner`]), its `create_in`: some or all of
/// the namespaces its owner owns, or any, only while they are an instance admin. It gives the token nothing on the repo it makes.
pub(in crate::api) async fn create(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    match principal.create_in() {
        None => {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "creating a repo needs the `repo:create` permission",
            )
            .with_hint("use a token with `repo:create`, or fork an existing repo with `fork:write`"));
        }
        Some(CreateIn::Instance) if !principal.user().is_admin => {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "this token creates repos in any namespace, which is for instance admins",
            )
            .with_hint("use a token whose `create_in` is `own`, which makes repos in your own namespace and groups"));
        }
        Some(CreateIn::Instance | CreateIn::Own | CreateIn::Listed(_)) => {}
    }
    // To its end even if the client leaves: a create cut half-way leaves
    // objects and a name claim that nothing removes.
    let shutdown = ctx.shutdown.clone();
    shutdown
        .run_to_end(async move { run_create(&ctx, &principal, &headers, write).await })
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// Who a repo the request makes in `namespace` belongs to, by the groups as they
/// are stored now.
async fn owner_of_new(ctx: &AppContext, principal: &ApiPrincipal, namespace: &str) -> Result<OwnerRef, ApiError> {
    let refused = || {
        ApiError::new(
            ErrorCode::Forbidden,
            format!("this token can't create a repo in `{namespace}`"),
        )
        .with_hint(
            "name in `namespace` one the token makes repos in, see `create_in` in `GET /_api/v1/whoami`: \
             your own username, or a group you own",
        )
    };
    let places = principal.create_in().ok_or_else(refused)?;
    let target = domain::repo::token_repo_owner(ctx, principal.user(), places, namespace);
    let owner = REQUEST_BACKEND
        .scope(ctx.latest_backend(), target)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    owner.ok_or_else(|| match places {
        CreateIn::Instance => ApiError::new(
            ErrorCode::InvalidParameter,
            format!("no user or group named `{namespace}`"),
        ),
        CreateIn::Own | CreateIn::Listed(_) => refused(),
    })
}

async fn run_create(ctx: &AppContext, principal: &ApiPrincipal, headers: &HeaderMap, write: WriteRequest) -> Response {
    write
        .run(ctx, principal, |mode, body| async move {
            let body: CreateBody = parse(&body)?;
            let user = principal.user();
            let namespace = body.namespace.as_deref().map_or(user.username.as_str(), str::trim);
            let owner = owner_of_new(ctx, principal, namespace).await?;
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
                repo_quota::exempt_if(user.is_admin, repo_quota::check(ctx, &full_name))
                    .await
                    .map_err(|e| create_error(&e))?;
                let body = repo_resource(ctx, headers, None, &full_name, &config, None, (principal, None));
                return Ok(Json(body).into_response());
            }
            let made = domain::repo::create(
                ctx,
                &full_name,
                config.display_name.clone(),
                Some(owner),
                config.description.clone(),
                config.visibility,
            );
            let resolved = repo_quota::exempt_if(user.is_admin, made)
                .await
                .map_err(|e| create_error(&e))?
                .ok_or_else(|| already_exists(&full_name))?;
            record_provenance(ctx, principal, &resolved.uid).await;
            audit::record(ctx, principal, "repo.create", &resolved.uid, &full_name, None).await;
            let config = stored_config(&resolved).await?;
            let permission = permission_on_new(ctx, principal, &resolved.uid, &full_name).await?;
            let body = repo_resource(
                ctx,
                headers,
                Some(&resolved.uid),
                &full_name,
                &config,
                None,
                (principal, permission),
            );
            Ok(created(&resolved.uid, body))
        })
        .await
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

/// `POST /_api/v1/repos/{uid}/forks`: a copy of the repo into the owner's
/// namespace or a group they own, as `/_fork` makes one. Needs read on the
/// source, no path list for it, and `fork:write`.
pub(in crate::api) async fn fork(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let (source, _) = repo(&ctx, &principal, Area::Contents, uid, Operation::Read).await?;
    // The copy would hand the token the subtrees it is kept out of.
    principal.require_whole_repo(&source.resolved.uid, "a fork spans")?;
    if !principal.may(Subject::Fork, Level::Write) {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "forking a repo needs the `fork:write` permission")
                .with_hint("use a token with `fork:write`"),
        );
    }
    // As in `create`; a copy of a large repo outlasts most clients' timeouts.
    let shutdown = ctx.shutdown.clone();
    shutdown
        .run_to_end(async move { run_fork(&ctx, &principal, source, &headers, write).await })
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// What [`run_fork`] asked of the request, asked again once the copy is made.
fn fork_guard(
    ctx: &Arc<AppContext>,
    principal: &ApiPrincipal,
    source: &Uid,
    namespace: &str,
    owner: &OwnerRef,
) -> WriteGuard {
    let asked = Arc::new((principal.clone(), source.clone(), namespace.to_string(), owner.clone()));
    let ctx = Arc::clone(ctx);
    WriteGuard::new(move || {
        let (ctx, asked) = (Arc::clone(&ctx), Arc::clone(&asked));
        REQUEST_BACKEND.scope(ctx.latest_backend(), async move {
            let (principal, source, namespace, owner) = asked.as_ref();
            let (principal, _) = principal
                .check_repo(&ctx, Area::Contents, source, &[String::new()], Permission::Reporter)
                .await?;
            if !principal.may(Subject::Fork, Level::Write)
                || domain::repo::fork_owner(&ctx, principal.user(), namespace)
                    .await?
                    .as_ref()
                    != Some(owner)
            {
                return Err(AccessLost::Permission.into());
            }
            Ok(())
        })
    })
}

async fn run_fork(
    ctx: &Arc<AppContext>,
    principal: &ApiPrincipal,
    source: Target,
    headers: &HeaderMap,
    write: WriteRequest,
) -> Response {
    write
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
                ..
            } = source;
            if mode == Mode::DryRun {
                if taken(ctx, &dest).await? {
                    return Err(already_exists(&dest));
                }
                repo_quota::exempt_if(user.is_admin, repo_quota::check(ctx, &dest))
                    .await
                    .map_err(|e| copy_error(&e))?;
                let releases = source_resolved
                    .remote
                    .published_releases()
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
                let _room = domain::repo::hold_copy_room(ctx, &source_config, &releases, &owner)
                    .await
                    .map_err(|e| copy_error(&e))?;
                let config = RepoConfig {
                    display_name: Some(display_name),
                    description: source_config.description,
                    visibility: source_config.visibility,
                    ..Default::default()
                };
                let branch = default_branch(&source_resolved.remote).await?;
                let body = repo_resource(ctx, headers, None, &dest, &config, branch, (principal, None));
                return Ok(Json(body).into_response());
            }
            let guard = fork_guard(ctx, principal, &source_resolved.uid, namespace, &owner);
            let source_resolved = ResolvedRepo {
                uid: source_resolved.uid,
                remote: source_resolved.remote.guarded_by(guard),
            };
            let copy = domain::repo::fork(
                ctx,
                &source_resolved,
                &dest,
                Some(display_name),
                owner,
                &user.username,
                Locale::DEFAULT,
            );
            let forked = repo_quota::exempt_if(user.is_admin, copy).await;
            let resolved = match forked {
                Ok(forked) => forked.ok_or_else(|| already_exists(&dest))?,
                Err(e) => {
                    return match e.downcast_ref::<TooManyCopies>() {
                        Some(refused) => Ok(limits::too_many_copies(refused)),
                        None => Err(copy_error(&e)),
                    };
                }
            };
            record_provenance(ctx, principal, &resolved.uid).await;
            audit::record(
                ctx,
                principal,
                "repo.fork",
                &resolved.uid,
                &dest,
                Some(source_full_name),
            )
            .await;
            let config = stored_config(&resolved).await?;
            let branch = default_branch(&resolved.remote).await?;
            let permission = permission_on_new(ctx, principal, &resolved.uid, &dest).await?;
            let body = repo_resource(
                ctx,
                headers,
                Some(&resolved.uid),
                &dest,
                &config,
                branch,
                (principal, permission),
            );
            Ok(created(&resolved.uid, body))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    /// `""` clears it.
    description: Option<String>,
    visibility: Option<Visibility>,
    archived: Option<bool>,
}

/// Refuses what would open `current` further: any tier but `Private`, since a
/// lower one still shows the repo to someone new, and taking it out of the
/// archive, which also starts its mirrors again. The web asks who is there
/// before either, which a token can't answer. Asking for what the repo already
/// has changes nothing and passes, so a client may send back what it read.
fn only_closes(body: &UpdateBody, current: &RepoConfig) -> Result<(), ApiError> {
    if body
        .visibility
        .is_some_and(|asked| asked != current.visibility && asked != Visibility::Private)
    {
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            "a token can make a repo private, never give it another visibility",
        )
        .with_hint("change it in the repo's settings on the web, confirming who you are"));
    }
    if body.archived == Some(false) && current.archived {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "a token can archive a repo, never unarchive it")
                .with_hint("unarchive it in the repo's settings on the web, confirming who you are"),
        );
    }
    Ok(())
}

/// `PATCH /_api/v1/repos/{uid}`: the fields given, the rest left as they
/// are. The settings tier (`Maintainer`), as the web UI's general settings
/// need, which only `settings:write` reaches, and no path list for the repo:
/// every field here acts on the whole repo. It closes a repo and never opens
/// one ([`only_closes`]). Without `If-Match` it applies to
/// the settings as this request read them; with one, only if the repo still
/// answers that `ETag`. Either way a change landing in between is
/// `edit_conflict`, never overwritten, and whether the request may is asked
/// again as it is stored.
pub(in crate::api) async fn update(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let (target, permission) = repo(&ctx, &principal, Area::Repo, uid, Operation::Admin).await?;
    // They could open to anyone the subtrees the token is kept out of.
    principal.require_whole_repo(&target.resolved.uid, "a change of its settings spans")?;
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: UpdateBody = parse(&body)?;
            let Target {
                full_name,
                resolved,
                config: current,
                config_etag,
            } = target;
            let branch = default_branch(&resolved.remote).await?;
            if if_match.is_given() {
                let now = repo_resource(
                    ctx,
                    headers,
                    Some(&resolved.uid),
                    &full_name,
                    &current,
                    branch.clone(),
                    (principal, Some(permission)),
                );
                if_match.check(&now.etag()?)?;
            }
            only_closes(&body, &current)?;
            let patch = domain::repo::ConfPatch {
                description: description(body.description.as_deref())?.unwrap_or_else(|| current.description.clone()),
                owner: domain::repo::namespace_owner(ctx, &full_name)
                    .await
                    .map_err(|e| ApiError::internal(&e))?,
                visibility: body.visibility.unwrap_or(current.visibility),
                archived: body.archived.unwrap_or(current.archived),
                is_template: current.is_template,
            };
            let mut config = RepoConfig {
                description: patch.description.clone(),
                visibility: patch.visibility,
                archived: patch.archived,
                display_name: current.display_name.clone(),
                created_at: current.created_at,
                updated_at: current.updated_at,
                ..Default::default()
            };
            if mode == Mode::Apply {
                let guard = principal.settings_guard(ctx, Area::Repo, &resolved.uid, Permission::Maintainer);
                let store = domain::repo::set_conf_over(ctx, &resolved, current, config_etag.as_deref(), patch);
                match ctx
                    .while_allowed(Some(&guard), store)
                    .await?
                    .map_err(|e| ApiError::internal(&e))?
                {
                    (Cas::Ok, Some(detail)) => {
                        audit::record(ctx, principal, "repo.set_conf", &resolved.uid, &full_name, Some(detail)).await;
                    }
                    (Cas::Ok, None) => {}
                    (Cas::Conflict, _) => {
                        return Err(ApiError::new(
                            ErrorCode::EditConflict,
                            "the repo's settings changed while this request ran",
                        )
                        .with_hint("read the repo again and retry under a new Idempotency-Key"));
                    }
                }
                config.updated_at = stored_config(&resolved).await?.updated_at;
            }
            let updated = repo_resource(
                ctx,
                headers,
                Some(&resolved.uid),
                &full_name,
                &config,
                branch,
                (principal, Some(permission)),
            );
            match mode {
                Mode::Apply => updated.tagged(StatusCode::OK),
                Mode::DryRun => Ok(Json(updated).into_response()),
            }
        })
        .await;
    Ok(response)
}

/// The config as stored, with the stamps `put_repo_config` added on write.
async fn stored_config(resolved: &ResolvedRepo) -> Result<RepoConfig, ApiError> {
    let (config, _) = resolved
        .remote
        .get_repo_config()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(config)
}
