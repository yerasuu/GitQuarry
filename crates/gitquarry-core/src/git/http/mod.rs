//! git smart-HTTP: `GET .../info/refs?service=git-upload-pack|git-receive-pack`,
//! `POST .../git-upload-pack`, `POST .../git-receive-pack` — the protocol a
//! plain `git clone`/`push http://...` speaks, see
//! <https://git-scm.com/docs/http-protocol>. One of the two publicly
//! supported transports (alongside [`super::ssh`]); this module owns the wire
//! protocol only — it never renders HTML and never calls into
//! `gitquarry_webui::webui::repo`/`gitquarry_webui::webui::repo_settings`, and vice versa. It
//! has to live alongside `gitquarry_webui::webui`'s router rather than owning its own
//! listener (unlike [`super::ssh`]) because both transports are meant to
//! share one HTTP port — so it's wired in as [`middleware`], a layer over
//! the whole router (see `gitquarry_webui::webui::run_server`): it short-circuits the
//! three paths above before the browsing-UI's `/{*repo}` catch-all route
//! ever sees them, and passes everything else through unchanged — same
//! shape as `webui`'s own `security_headers` layer.
//!
//! Repo names can contain `/`, so (unlike a `{owner}/{repo}/info/refs`-style
//! route some forges use) there's no way to express "wildcard path, then a
//! literal suffix" as a router pattern; the suffix is stripped procedurally
//! in [`classify`] instead.

mod auth;
mod credential;
mod pack;
mod route;
mod unreadable;

use crate::app::{AppContext, REQUEST_BACKEND, ResolvedRepo};
use crate::auth::entities::Permission;
use crate::client_url;
use crate::owner_quota::{hold_room, usage};
use crate::storage::entities::RepoConfig;
use crate::storage::remote::{AccessLost, Remote, WriteGuard};
use crate::storage::uid::Uid;
use crate::validate;
use anyhow::{Context, Result};
pub(crate) use auth::client_key;
use auth::{Authz, Caller, authorize, still_authorized, too_many_requests};
pub(in crate::git) use auth::{Denial, NEEDS_TOKEN, TOKEN_UNCHECKED};
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
pub(crate) use credential::Credential;
use pack::{
    MAX_PACK_BODY_BYTES, MAX_UPLOAD_PACK_BODY_BYTES, PackBody, info_refs_response, receive_push, spool_body,
    upload_pack_response,
};
pub(crate) use route::is_fetch;
use route::{Kind, advertised_subcommand, classify, speaks_git};
use std::sync::Arc;
use tracing::{error, warn};
use unreadable::{answer_moved, refuse_missing};

/// Request bodies for `POST .../info/lfs/objects/batch` only ever list
/// oids/sizes, never file content — a generous cap, well above any real
/// batch, just to keep a malformed/hostile request from buffering unbounded
/// memory before it's even parsed.
const MAX_LFS_BATCH_BYTES: usize = 8 * 1024 * 1024;

pub async fn middleware(
    State(ctx): State<Arc<AppContext>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let Some((repo, kind, oid)) = classify(req.uri().path()) else {
        return next.run(req).await;
    };
    if !kind.valid_method(req.method()) {
        return next.run(req).await;
    }
    let Ok(name) = validate::sanitize_path(repo) else {
        return next.run(req).await;
    };
    let speaks_git = speaks_git(kind, oid, &req);
    let found = match existing_repo(&ctx, &name).await {
        Ok(found) => found,
        Err(e) => {
            error!(error = %e, "git-http repo lookup failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    let oid = oid.map(str::to_string);
    let client = client_key(&ctx, req.headers(), addr.ip());
    let result = match found {
        // Sent on unless the repo is anyone's to read: a 400 about the
        // malformed request would tell a private repo from a missing one.
        Some(found) if !speaks_git && !found.config.visibility.is_readable_by_link() => return next.run(req).await,
        Some(found) => handle(&ctx, &name, found, kind, oid.as_deref(), client, req).await,
        None if !speaks_git => return next.run(req).await,
        None => match crate::domain::repo_redirect::moved(&ctx, &name).await {
            Ok(Some(moved)) => answer_moved(&ctx, &moved, kind, &client, req).await,
            Ok(None) => refuse_missing(&ctx, kind, &client, req).await,
            Err(e) => Err(e.context("looking for where a repo moved")),
        },
    };
    match result {
        Ok(resp) => resp,
        Err(e) => match e.downcast_ref::<ClientError>() {
            Some(client_error) => client_error.response(kind),
            None => {
                error!(error = %e, "git-http request failed");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
            }
        },
    }
}

struct Found {
    resolved: ResolvedRepo,
    config: RepoConfig,
}

/// The repo called `name` and its config. `None` also for a soft-deleted one
/// (`domain::repo::delete`), invisible over every transport until restored or
/// purged, and for one with no config, which nothing says who may read.
async fn existing_repo(ctx: &AppContext, name: &str) -> Result<Option<Found>> {
    let Some(resolved) = ctx.resolve_repo(name).await? else {
        return Ok(None);
    };
    let Some((config, _etag)) = resolved.remote.find_repo_config().await? else {
        warn!(repo = %resolved.uid, "refusing a repo that has no config.json");
        return Ok(None);
    };
    Ok(config.deleted_at.is_none().then_some(Found { resolved, config }))
}

/// A request the client got wrong, kept apart from server failures so it
/// is answered with its own 4xx instead of a 500 and an error log line
/// nobody on the server side can act on.
#[derive(Debug)]
enum ClientError {
    BadRequest(&'static str),
    TooLarge,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::BadRequest(reason) => f.write_str(reason),
            ClientError::TooLarge => f.write_str("request body too large"),
        }
    }
}

impl std::error::Error for ClientError {}

impl ClientError {
    /// LFS clients parse the error body, git only displays it, hence the
    /// two shapes.
    fn response(&self, kind: Kind) -> Response {
        let status = match self {
            ClientError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ClientError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        };
        match kind {
            Kind::InfoRefs | Kind::UploadPack | Kind::ReceivePack => (status, self.to_string()).into_response(),
            Kind::LfsBatch | Kind::LfsObject | Kind::LfsLocks | Kind::LfsLocksVerify | Kind::LfsLockUnlock => {
                crate::git::lfs::error_response(status, self.to_string())
            }
        }
    }
}

/// Buffers a request body up to `limit`, answering 413 past it.
async fn read_capped(body: axum::body::Body, limit: usize, what: &'static str) -> Result<Bytes> {
    axum::body::to_bytes(body, limit).await.map_err(|e| {
        let over_limit = std::iter::successors(Some(&e as &(dyn std::error::Error + 'static)), |err| err.source())
            .any(|err| err.is::<http_body_util::LengthLimitError>());
        if over_limit {
            ClientError::TooLarge.into()
        } else {
            anyhow::Error::new(e).context(what)
        }
    })
}

const NO_CREDENTIAL: &str = "authorize() granted Developer without a credential";

/// The repo's config if `caller` still may make an LFS write whose body is in, or
/// the answer to it. An archived repo is refused here too: no hook runs for LFS.
async fn admit_late_lfs_write(
    ctx: &AppContext,
    caller: &Caller,
    repo_uid: &Uid,
) -> Result<Result<RepoConfig, Response>> {
    let admitted = match still_authorized(ctx, caller, repo_uid, Permission::Developer).await? {
        Ok(config) if config.archived => Err(Denial::Forbidden),
        admitted => admitted,
    };
    Ok(admitted.map_err(crate::git::lfs::denial_response))
}

/// The remote of `resolved` for a write of `caller`'s, judged once more right before it is made.
fn guarded(ctx: &Arc<AppContext>, resolved: &ResolvedRepo, caller: Caller) -> Remote {
    let (_username, credential) = caller.into_parts();
    let (ctx, credential, repo_uid) = (Arc::clone(ctx), Arc::new(credential), resolved.uid.clone());
    let guard = WriteGuard::new(move || {
        let (ctx, credential, repo_uid) = (Arc::clone(&ctx), Arc::clone(&credential), repo_uid.clone());
        async move {
            let backend = ctx.latest_backend();
            credential
                .check(backend.as_ref(), &ctx.cipher, ctx.federation.as_ref(), &repo_uid)
                .await
        }
    });
    resolved.remote.clone().guarded_by(guard)
}

async fn refuse_late_lfs_write(ctx: &AppContext, caller: &Caller, repo_uid: &Uid) -> Result<Option<Response>> {
    Ok(admit_late_lfs_write(ctx, caller, repo_uid).await?.err())
}

async fn handle(
    ctx: &Arc<AppContext>,
    name: &str,
    Found { resolved, config }: Found,
    kind: Kind,
    oid: Option<&str>,
    client_key: String,
    req: Request,
) -> Result<Response> {
    match kind {
        Kind::InfoRefs | Kind::UploadPack | Kind::ReceivePack => {
            let advertised = match kind {
                Kind::InfoRefs => Some(advertised_subcommand(req.uri().query())?),
                _ => None,
            };
            let required = if kind == Kind::ReceivePack {
                Permission::Developer
            } else {
                Permission::Reporter
            };
            let caller = match authorize(
                ctx,
                req.headers(),
                &client_key,
                name,
                &resolved.uid,
                config.visibility,
                required,
            )
            .await?
            {
                Authz::Allowed(caller) => caller,
                Authz::Denied(reason) => return Ok(reason.into_git_response()),
            };
            let actor = caller.as_ref().map(Caller::username);
            // A push opens with `GET info/refs?service=git-receive-pack`, so
            // that advertisement belongs to the push as much as the POST
            // after it does and gets the same treatment below.
            let is_push = kind == Kind::ReceivePack || advertised == Some("receive-pack");
            // Clone/fetch flood + scraping guard (`GitRateLimiter`'s own doc
            // comment) — a push is deliberately not covered, same
            // "read-heavy scraping is the actual threat model here" scoping
            // that doc comment describes.
            if !is_push {
                let under_limit = match actor {
                    Some(username) => ctx.git_rate_limiter.check_authenticated(username),
                    None => ctx.git_rate_limiter.check_anonymous(&client_key),
                };
                if !under_limit {
                    return Ok(too_many_requests());
                }
            }
            // Reads only. Syncing right before a push is actively harmful:
            // a pull that lands first moves the branch, and the pre-receive
            // hook then rejects the client's own push as stale ("changed in
            // S3 since the last fetch") — a sync nobody asked for turning a
            // valid push into a failure. The push's own refs reach the
            // external side on the next sweep either way.
            if !is_push {
                crate::mirror::sync_external_before_serving(ctx, &resolved).await;
            }
            // A fetch only reads the mirror, so it takes the repo's lock
            // shared and stops queueing behind other fetches and web views
            // of the same repo; `receive-pack` writes it and still needs
            // the mirror to itself.
            match kind {
                Kind::InfoRefs => {
                    let mirror = ctx.open_mirror_read(&resolved).await?;
                    let git_subcmd = advertised.context("info/refs without a parsed service")?;
                    info_refs_response(ctx, name, &resolved.uid, &mirror, git_subcmd, actor).await
                }
                Kind::UploadPack => {
                    let body = PackBody::from_request(req, MAX_UPLOAD_PACK_BODY_BYTES)?;
                    let mirror = ctx.open_mirror_read(&resolved).await?;
                    upload_pack_response(ctx, name, &resolved.uid, mirror, body, actor)
                }
                Kind::ReceivePack => {
                    let caller = caller.context(NO_CREDENTIAL)?;
                    // Spooled before the exclusive lock is taken, so a slow
                    // uploader holds up nobody else's push, fetch or page
                    // view of this repo while its pack trickles in.
                    let pack = spool_body(ctx, PackBody::from_request(req, MAX_PACK_BODY_BYTES)?).await?;
                    let shutdown = ctx.shutdown.clone();
                    let (ctx, name) = (Arc::clone(ctx), name.to_string());
                    shutdown
                        .run_to_end(async move { receive_push(&ctx, &name, &resolved, pack, caller).await })
                        .await?
                }
                Kind::LfsBatch | Kind::LfsObject | Kind::LfsLocks | Kind::LfsLocksVerify | Kind::LfsLockUnlock => {
                    unreachable!("handled in the other match arm")
                }
            }
        }
        Kind::LfsBatch => {
            let mut headers = req.headers().clone();
            client_url::settle_host(&mut headers, req.uri());
            let body = read_capped(req.into_body(), MAX_LFS_BATCH_BYTES, "reading LFS batch body").await?;
            let required = crate::git::lfs::required_permission(&crate::git::lfs::peek_operation(&body));
            let caller = match authorize(
                ctx,
                &headers,
                &client_key,
                name,
                &resolved.uid,
                config.visibility,
                required,
            )
            .await?
            {
                Authz::Allowed(caller) => caller,
                Authz::Denied(reason) => return Ok(crate::git::lfs::denial_response(reason)),
            };
            let is_upload = required == Permission::Developer;
            // git-lfs sends an upload that is refused again, but not a batch.
            if is_upload && config.archived {
                return Ok(crate::git::lfs::archived_response());
            }
            let usage = match &config.owner {
                Some(owner) if is_upload => usage(ctx, owner).await?,
                _ => None,
            };
            let actor = caller.as_ref().map(Caller::username);
            client_url::settle_scheme(ctx, &mut headers).await?;
            let base = client_url::base_url(&headers);
            crate::git::lfs::batch_response(&ctx.lfs_limits, &resolved, name, base.as_deref(), body, actor, usage).await
        }
        Kind::LfsObject => {
            let oid = oid.context("missing LFS oid")?;
            let is_upload = req.method() == Method::PUT;
            let required = if is_upload {
                Permission::Developer
            } else {
                Permission::Reporter
            };
            let caller = match authorize(
                ctx,
                req.headers(),
                &client_key,
                name,
                &resolved.uid,
                config.visibility,
                required,
            )
            .await?
            {
                Authz::Allowed(caller) => caller,
                Authz::Denied(reason) => return Ok(crate::git::lfs::denial_response(reason)),
            };
            validate::validate_lfs_oid(oid).map_err(|_| ClientError::BadRequest("invalid LFS oid"))?;
            if is_upload {
                // The pre-receive hook already blocks pushes to an archived
                // repo, but LFS uploads never go through that hook (no git
                // subprocess is spawned for them) — without this check an
                // archived repo would silently keep accepting new LFS blobs
                // while ordinary pushes are rejected.
                if config.archived {
                    return Ok(crate::git::lfs::denial_response(Denial::Forbidden));
                }
                // Same reasoning as the archived check above, for the
                // owner's storage quota — `mirror::hook` covers ordinary
                // pushes, LFS uploads need their own gate. Only spares
                // receiving what can't fit: what does arrive is weighed
                // further down. It holds no room, or whoever claims a large
                // size and sends nothing would keep others out.
                if !crate::git::lfs::is_empty_object(oid)
                    && let Some(owner) = &config.owner
                    && let Some(mut usage) = usage(ctx, owner).await?
                {
                    let incoming = match crate::git::lfs::declared_len(req.headers()) {
                        Some(len) => crate::git::lfs::missing_bytes(&resolved.remote, oid, len).await?,
                        // Not known yet, but a full quota has no room for any.
                        None => (!resolved.remote.lfs_object_exists(oid).await?).then_some(1),
                    };
                    // Its room is held already, so it fits if the other upload does.
                    if let Some(incoming) = incoming
                        && !ctx.lfs_limits.is_storing(&resolved.uid, oid)
                        && let Err(over) = usage.add(incoming)
                    {
                        return Ok(crate::git::lfs::over_quota_response(&over));
                    }
                }
                let caller = caller.context(NO_CREDENTIAL)?;
                let object = match crate::git::lfs::spool_object(&ctx.lfs_limits, oid, req).await? {
                    Ok(object) => object,
                    Err(refused) => return Ok(refused),
                };
                // Before the caller is judged again, as the wait may be long.
                let _storing = ctx.lfs_limits.lock_object(&resolved.uid, oid).await;
                let config = match admit_late_lfs_write(ctx, &caller, &resolved.uid).await? {
                    Ok(config) => config,
                    Err(refused) => return Ok(refused),
                };
                // An owner over the quota may still send what the repo has, and
                // it is never overwritten: a second upload cut short would damage it.
                let missing = crate::git::lfs::missing_bytes(&resolved.remote, oid, object.size()).await?;
                let Some(incoming) = missing else {
                    return Ok(StatusCode::OK.into_response());
                };
                // Until its bytes are counted below.
                let _room = match config.owner {
                    Some(owner) if incoming > 0 => {
                        let incoming = std::future::ready(Ok(incoming));
                        let held = REQUEST_BACKEND
                            .scope(ctx.latest_backend(), hold_room(ctx, &owner, incoming))
                            .await;
                        match held {
                            Ok(room) => room,
                            Err(e) => {
                                return e.downcast().map(|over| crate::git::lfs::over_quota_response(&over));
                            }
                        }
                    }
                    Some(_) | None => None,
                };
                let stored = crate::git::lfs::store_object(&guarded(ctx, &resolved, caller), oid, &object).await;
                if let Some(lost) = stored.as_ref().err().and_then(AccessLost::of) {
                    return Ok(crate::git::lfs::denial_response(lost.into()));
                }
                stored?;
                if incoming > 0 {
                    crate::storage::settings::bump_lfs_bytes(
                        ctx.backend().as_ref(),
                        &ctx.cipher,
                        &resolved.uid,
                        incoming,
                    )
                    .await;
                }
                Ok(StatusCode::OK.into_response())
            } else {
                crate::git::lfs::download_object(&resolved.remote, &ctx.lfs_limits, oid).await
            }
        }
        Kind::LfsLocks => {
            let is_create = req.method() == Method::POST;
            let required = if is_create {
                Permission::Developer
            } else {
                Permission::Reporter
            };
            let headers = req.headers().clone();
            let caller = match authorize(
                ctx,
                &headers,
                &client_key,
                name,
                &resolved.uid,
                config.visibility,
                required,
            )
            .await?
            {
                Authz::Allowed(caller) => caller,
                Authz::Denied(reason) => return Ok(crate::git::lfs::denial_response(reason)),
            };
            let backend = ctx.backend();
            if is_create {
                // Same reasoning as the LFS object upload arm above: the
                // pre-receive hook never sees this request, so an archived
                // repo needs its own check here too.
                if config.archived {
                    return Ok(crate::git::lfs::denial_response(Denial::Forbidden));
                }
                let caller = caller.context(NO_CREDENTIAL)?;
                let body = read_capped(req.into_body(), MAX_LFS_BATCH_BYTES, "reading LFS lock create body").await?;
                if let Some(refused) = refuse_late_lfs_write(ctx, &caller, &resolved.uid).await? {
                    return Ok(refused);
                }
                let owner = caller.username();
                crate::git::lfs::create_lock_response(&backend, &ctx.cipher, &resolved.uid, owner, body).await
            } else {
                let query = req.uri().query().unwrap_or("");
                crate::git::lfs::list_locks_response(&backend, &ctx.cipher, &resolved.uid, query).await
            }
        }
        Kind::LfsLocksVerify => {
            let caller = match authorize(
                ctx,
                req.headers(),
                &client_key,
                name,
                &resolved.uid,
                config.visibility,
                Permission::Reporter,
            )
            .await?
            {
                Authz::Allowed(caller) => caller,
                Authz::Denied(reason) => return Ok(crate::git::lfs::denial_response(reason)),
            };
            let actor = caller.as_ref().map(Caller::username);
            let backend = ctx.backend();
            crate::git::lfs::verify_locks_response(&backend, &ctx.cipher, &resolved.uid, actor).await
        }
        Kind::LfsLockUnlock => {
            let id = oid.context("missing lock id")?;
            let caller = match authorize(
                ctx,
                req.headers(),
                &client_key,
                name,
                &resolved.uid,
                config.visibility,
                Permission::Developer,
            )
            .await?
            {
                Authz::Allowed(caller) => caller,
                Authz::Denied(reason) => return Ok(crate::git::lfs::denial_response(reason)),
            };
            if config.archived {
                return Ok(crate::git::lfs::denial_response(Denial::Forbidden));
            }
            let caller = caller.context(NO_CREDENTIAL)?;
            let backend = ctx.backend();
            let body = read_capped(req.into_body(), MAX_LFS_BATCH_BYTES, "reading LFS unlock body").await?;
            if let Some(refused) = refuse_late_lfs_write(ctx, &caller, &resolved.uid).await? {
                return Ok(refused);
            }
            let requester = caller.username();
            crate::git::lfs::unlock_response(&backend, &ctx.cipher, &resolved.uid, id, requester, body).await
        }
    }
}
