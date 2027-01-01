//! Loopback-only `/_internal/*` API — what a `gitquarry-federation` process
//! calls into core for (`docs/federation-binary-split-concept.md` section
//! 3B). Registered only when `[federation]` is present in `gitquarry.toml`
//! (`config::FederationSection`); bound to `internal_bind` (an operator's
//! responsibility to keep that loopback-only) and, defense in depth, every
//! request must also carry the shared secret in the `X-Internal-Token`
//! header matching `internal_token` — the same secret
//! `gitquarry-federation.toml` is manually configured with.
//!
//! `gitquarry-federation` never receives a [`crate::auth::entities::Permission`]
//! or [`crate::auth::entities::User`] over this API: every access decision
//! (repo permission tier, namespace ownership for fork-from-remote) is made
//! here, in core, the source of truth, never cached or re-derived on the
//! federation side. `MergeRequestMeta`/`MrDetail`/`RepoSummary` are
//! `gitquarry_wire` types shared verbatim across the boundary; this module
//! never depends on `gitquarry-federation` itself (wrong direction — core
//! must not know federation exists beyond `AppContext::federation`'s own
//! outbound link), so a couple of small response shapes below intentionally
//! mirror federation's own `core_client.rs` types rather than importing
//! them.

use crate::app::{AppContext, REQUEST_BACKEND, ResolvedRepo};
use crate::auth::access;
use crate::auth::domain::pat::MAX_LIFETIME_DAYS;
use crate::auth::entities::{Permission, User};
use crate::auth::federation_token::TokenInUse;
use crate::copy_slots::TooManyCopies;
use crate::crypto::Cipher;
use crate::domain::merge_request;
use crate::domain::remote_fork::{EmptySource, SeedFromRemote, seed_from_remote};
use crate::owner_quota::OverQuota;
use crate::repo_quota::{self, TooManyRepos};
use crate::storage;
use crate::storage::Backend;
use crate::storage::entities::{OwnerRef, Visibility};
use crate::storage::merge_requests::{self, MergeRequestMeta, MrComment};
use crate::storage::remote::{AccessLost, WriteGuard};
use crate::storage::thread::TailLimit;
use crate::storage::uid::Uid;
use crate::validate;
use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::stream::{self, StreamExt, TryStreamExt};
use gitquarry_i18n::Locale;
use gitquarry_wire::ipc::AcceptedTokens;
use gitquarry_wire::ipc::{json_error, json_response};
use gitquarry_wire::without_contents;
use gitquarry_wire::{MrDetail, MrReview, RepoSummary};
use s3db::RequestCache;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub async fn run_server(bind: &str, ctx: Arc<AppContext>, accepted: AcceptedTokens) -> Result<()> {
    let accepted = Arc::new(accepted);
    let app = router(ctx).layer(axum::middleware::from_fn(move |req, next| {
        let accepted = Arc::clone(&accepted);
        async move { gitquarry_wire::ipc::require_internal_token(&accepted, req, next).await }
    }));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding the internal API to {bind}"))?;
    axum::serve(listener, app)
        .await
        .context("the internal API server failed")
}

fn router(ctx: Arc<AppContext>) -> Router {
    Router::new()
        .route("/_internal/authorize", post(handler_authorize))
        .route(
            "/_internal/repos/authorize-and-summarize",
            post(handler_authorize_and_summarize),
        )
        .route("/_internal/repos/visible", post(handler_visible_repos))
        .route("/_internal/repos/public", get(handler_public_repos))
        .route("/_internal/repos/public/{*name}", get(handler_public_repo))
        .route("/_internal/repos/uid-for-name", get(handler_uid_for_name))
        .route("/_internal/token-lifetime", get(handler_token_lifetime))
        .route("/_internal/merge-requests/list", get(handler_mr_list))
        .route(
            "/_internal/merge-requests",
            get(handler_mr_detail).post(handler_mr_create),
        )
        .route("/_internal/merge-requests/comment", post(handler_mr_comment))
        .route("/_internal/merge-requests/merge", post(handler_mr_merge))
        .route("/_internal/repos/fork-from-remote", post(handler_fork_from_remote))
        .layer(axum::middleware::from_fn_with_state(Arc::clone(&ctx), ask_the_bucket))
        // Federation stops waiting for an answer after a while.
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&ctx),
            crate::finish_writes::middleware,
        ))
        .with_state(ctx)
}

/// Answers every `POST` past this process's read cache. Federation asks here
/// whether an account may, and then acts on it for a peer or a token, so a
/// grant or a repo that another process took away must already be gone.
async fn ask_the_bucket(
    State(ctx): State<Arc<AppContext>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.method().is_safe() {
        return next.run(request).await;
    }
    REQUEST_BACKEND.scope(ctx.latest_backend(), next.run(request)).await
}

/// A failed merge request operation. 404 and 422 mean the request itself was
/// refused, with a sentence federation may show whoever made it; anything
/// else is this server's failure, whose text can name bucket keys or git's
/// command line and so stays in the log.
fn merge_request_error(what: &'static str, error: &anyhow::Error) -> Response {
    match merge_request::Rejection::of(error) {
        Some(refused) if refused.kind() == merge_request::RejectionKind::NotFound => {
            json_error(StatusCode::NOT_FOUND, refused.peer_message())
        }
        Some(refused) => json_error(StatusCode::UNPROCESSABLE_ENTITY, refused.peer_message()),
        None => match AccessLost::of(error) {
            Some(lost) => json_error(StatusCode::UNPROCESSABLE_ENTITY, &lost.to_string()),
            None => internal_failure(what, error),
        },
    }
}

/// This server's own failure. Never a 4xx: federation reads one as an answer
/// about the repo or the account, and the error's text can name bucket keys,
/// so it stays in the log.
fn internal_failure(what: &'static str, error: &anyhow::Error) -> Response {
    tracing::error!(target: "gitquarry::internal_api", what, error = %without_contents(error), "internal API request failed");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

#[derive(Serialize)]
struct TokenLifetimeResponse {
    max_days: u32,
}

/// `GET /_internal/token-lifetime` — the longest a new federation token may
/// live, in days: the operator's `[api] max_token_lifetime_days`, one setting
/// for every token this instance mints. With that maximum lifted it is the
/// longest any token may ask for, never "no expiry".
pub async fn handler_token_lifetime(State(ctx): State<Arc<AppContext>>) -> Response {
    let max_days = ctx.api_limits.max_token_lifetime_days().unwrap_or(MAX_LIFETIME_DAYS);
    json_response(StatusCode::OK, &TokenLifetimeResponse { max_days })
}

/// A repo name that couldn't be looked up. Anyone on the internet can have
/// federation ask for any name, and storage refuses some (one too long for a
/// key): no repo has a name [`sanitize_path`] refuses, so that is a 404 and
/// not an outage.
///
/// [`sanitize_path`]: crate::validate::sanitize_path
fn lookup_failed(name: &str, error: &anyhow::Error) -> Response {
    if crate::validate::sanitize_path(name).is_err() {
        return json_error(StatusCode::NOT_FOUND, "no such repo");
    }
    internal_failure("looking a repo up by name", error)
}

fn repo_summary(config: &storage::entities::RepoConfig) -> RepoSummary {
    RepoSummary {
        name: config.full_name.clone(),
        description: config.description.clone(),
        topics: config.topics.clone(),
        star_count: config.star_count,
        fork_count: config.fork_count,
    }
}

#[derive(Deserialize)]
struct AuthorizeRequest {
    username: String,
    user_uid: Uid,
    repo: String,
    require: Permission,
}

#[derive(Serialize)]
struct AuthorizeResponse {
    ok: bool,
}

/// `POST /_internal/authorize` — the one place a real access decision ever
/// gets made for federation's bearer-token layer; see `entities::AccessToken`'s
/// own doc comment (in `gitquarry-federation`) on why that crate never
/// computes a [`Permission`] itself. Nobody holds any on a repo that doesn't
/// exist or is soft-deleted.
pub async fn handler_authorize(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<AuthorizeRequest>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    if let Err(resp) = live_repo_or_404(&ctx, &req.repo).await {
        return match resp.status() {
            StatusCode::NOT_FOUND => json_response(StatusCode::OK, &AuthorizeResponse { ok: false }),
            _ => *resp,
        };
    }
    let held = async {
        match caller(&ctx, &req.username, &req.user_uid).await? {
            Some(user) => {
                access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, &user, &req.repo).await
            }
            None => Ok(None),
        }
    };
    match held.await {
        Ok(held) => {
            let ok = held >= Some(req.require);
            json_response(StatusCode::OK, &AuthorizeResponse { ok })
        }
        Err(e) => internal_failure("authorizing", &e),
    }
}

#[derive(Deserialize)]
struct AuthorizeAndSummarizeRequest {
    username: String,
    user_uid: Uid,
    uid: Uid,
    require: Permission,
}

#[derive(Serialize)]
struct AuthorizeAndSummarizeResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<RepoSummary>,
}

/// `POST /_internal/repos/authorize-and-summarize` — the token-scoped
/// equivalent of [`handler_authorize`] that also hands back the repo's
/// public metadata, for a `private`/`limited` repo a fine-grained
/// `AccessToken` lists by uid. `repo` omitted entirely (not `null`) unless
/// `ok` is true — never returns a summary without also having verified the
/// caller is entitled to it.
pub async fn handler_authorize_and_summarize(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<AuthorizeAndSummarizeRequest>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let backend = ctx.backend();
    let repo = async {
        match caller(&ctx, &req.username, &req.user_uid).await? {
            Some(user) => summary_for(backend.as_ref(), &ctx.cipher, &user, &req.uid, req.require).await,
            None => Ok(None),
        }
    };
    match repo.await {
        Ok(repo) => json_response(
            StatusCode::OK,
            &AuthorizeAndSummarizeResponse {
                ok: repo.is_some(),
                repo,
            },
        ),
        Err(e) => internal_failure("summarizing a repo", &e),
    }
}

/// The account `uid` a token acts for; `None` when it is gone, and with it all
/// the token could open, or when `username` is another account's by now: it may
/// have been deleted without its tokens being revoked.
async fn caller(ctx: &AppContext, username: &str, uid: &Uid) -> Result<Option<User>> {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .context("reading the token's owner")?;
    Ok(user.filter(|user| is_account(user, uid)))
}

/// An account from before uids has an empty one, which identifies nobody.
fn is_account(user: &User, uid: &Uid) -> bool {
    !uid.is_empty() && &user.uid == uid
}

/// The ready-to-return refusal of a write for a token whose account
/// [`caller`] doesn't find.
async fn check_caller(ctx: &AppContext, username: &str, uid: &Uid) -> Result<(), Box<Response>> {
    match caller(ctx, username, uid).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            &AccessLost::Credential.to_string(),
        ))),
        Err(e) => Err(Box::new(internal_failure("looking up a token's account", &e))),
    }
}

/// `None` when `user` holds less than `require` on the repo, or when it
/// doesn't exist or is soft-deleted.
async fn summary_for(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    uid: &Uid,
    require: Permission,
) -> Result<Option<RepoSummary>> {
    let config = match storage::settings::find_repo_config(backend, uid.as_str(), cipher)
        .await
        .with_context(|| format!("reading the config of repo {uid}"))?
    {
        Some((config, _etag)) if config.deleted_at.is_none() => config,
        _ => return Ok(None),
    };
    let held = access::effective_permission_for_user(backend, cipher, user, &config.full_name)
        .await
        .with_context(|| format!("authorizing on repo {uid}"))?;
    Ok((held >= Some(require)).then(|| repo_summary(&config)))
}

/// How many repos a listing looks at together, of the public ones and of those a
/// token names apart: one after another, a few hundred would outlast
/// [`gitquarry_wire::ipc::LOOPBACK_REQUEST_TIMEOUT`] on a slow bucket.
const CONCURRENT_SUMMARIES: usize = 16;

#[derive(Deserialize)]
struct VisibleReposRequest {
    username: String,
    user_uid: Uid,
    /// What the token names. Any `username` lacks `require` on is left out.
    uids: Vec<Uid>,
    require: Permission,
}

/// `POST /_internal/repos/visible` — what a federation token's listing shows:
/// every public repo, and each of `uids` that `username` may see, in one call
/// however many the token names. In no particular order, none twice.
///
/// Fails whole when any of them can't be read, as [`handler_public_repos`] does.
///
/// A token may name hundreds, so what their checks share, the account and the
/// groups, is read from the bucket for this request and reused by all of them.
/// Nothing is kept for the next one: a revoked permission counts at once.
pub async fn handler_visible_repos(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<VisibleReposRequest>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let (cipher, require) = (&ctx.cipher, req.require);
    let of_token = async {
        let Some(user) = caller(&ctx, &req.username, &req.user_uid).await? else {
            return Ok(Vec::new());
        };
        let (reads, user) = (&RequestCache::new(ctx.backend()), &user);
        stream::iter(req.uids)
            .map(|uid| async move { summary_for(reads, cipher, user, &uid, require).await })
            .buffer_unordered(CONCURRENT_SUMMARIES)
            .try_filter_map(|repo| std::future::ready(Ok(repo)))
            .try_collect::<Vec<_>>()
            .await
    };
    match tokio::try_join!(public_summaries(&ctx), of_token) {
        Ok((mut repos, of_token)) => {
            let mut seen: HashSet<String> = repos.iter().map(|repo| repo.name.clone()).collect();
            repos.extend(of_token.into_iter().filter(|repo| seen.insert(repo.name.clone())));
            json_response(StatusCode::OK, &repos)
        }
        Err(e) => listing_failed(&e),
    }
}

/// `GET /_internal/repos/public` — every repo core currently exposes
/// publicly. Same visibility-index-then-recheck pattern
/// `webui::repo::list_visible_repos` uses: the index is a hint, never
/// trusted without re-reading each candidate's own `RepoConfig`.
///
/// One that can't be read fails the whole listing: peers take it for complete
/// and may drop what they mirrored of a repo it leaves out.
pub async fn handler_public_repos(State(ctx): State<Arc<AppContext>>) -> Response {
    match public_summaries(&ctx).await {
        Ok(repos) => json_response(StatusCode::OK, &repos),
        Err(e) => listing_failed(&e),
    }
}

/// In the order of the index.
async fn public_summaries(ctx: &AppContext) -> Result<Vec<RepoSummary>> {
    let backend = &ctx.backend();
    let uids = storage::settings::list_visible_repo_uids(backend.as_ref()).await?;
    stream::iter(uids)
        .map(|uid| async move {
            let found = storage::settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher)
                .await
                .with_context(|| format!("reading the config of repo {uid}"))?;
            Ok(found
                .filter(|(config, _etag)| config.deleted_at.is_none() && config.visibility == Visibility::Public)
                .map(|(config, _etag)| repo_summary(&config)))
        })
        .buffered(CONCURRENT_SUMMARIES)
        .try_filter_map(|repo| std::future::ready(Ok(repo)))
        .try_collect()
        .await
}

fn listing_failed(error: &anyhow::Error) -> Response {
    tracing::error!(target: "gitquarry_core::internal_api", error = %without_contents(error), "couldn't list the repos");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't list the repos")
}

/// `GET /_internal/repos/public/{name}` — `None` (404) if `name` doesn't
/// exist, is soft-deleted or isn't [`Visibility::Public`]. `name` is a path segment, not a
/// query param, since a repo's own full name already contains a `/`
/// (`owner/repo`) — matches `core_client::CoreClient::public_repo`'s own
/// unencoded `/repos/public/{name}` path.
pub async fn handler_public_repo(State(ctx): State<Arc<AppContext>>, Path(name): Path<String>) -> Response {
    let uid = match storage::settings::resolve_repo_name(ctx.backend().as_ref(), &ctx.cipher, &name).await {
        Ok(Some(uid)) => uid,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "no such repo"),
        Err(e) => return lookup_failed(&name, &e),
    };
    let config = match storage::settings::find_repo_config(ctx.backend().as_ref(), uid.as_str(), &ctx.cipher).await {
        Ok(Some((config, _etag))) => config,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "no such repo"),
        Err(e) => return internal_failure("reading a repo's config", &e),
    };
    if config.deleted_at.is_some() || config.visibility != Visibility::Public {
        return json_error(StatusCode::NOT_FOUND, "no such repo");
    }
    json_response(StatusCode::OK, &repo_summary(&config))
}

#[derive(Serialize)]
struct UidForNameResponse {
    uid: String,
}

/// `GET /_internal/repos/uid-for-name?name=` — see
/// `entities::AccessToken::repos`'s own doc comment (in `gitquarry-federation`)
/// on why this is needed at all: a token scopes itself by uid, but every
/// external MR-proxy call carries a repo *name*.
pub async fn handler_uid_for_name(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(name) = params.get("name") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?name=");
    };
    match live_repo_or_404(&ctx, name).await {
        Ok(resolved) => json_response(
            StatusCode::OK,
            &UidForNameResponse {
                uid: resolved.uid.as_str().to_string(),
            },
        ),
        Err(resp) => *resp,
    }
}

/// The repo called `repo`, or the ready-to-return refusal. A soft-deleted one
/// (`domain::repo::delete`) keeps its name and its grants for a restore, so
/// resolving the name isn't enough: it is a 404 here as it is over git.
async fn live_repo_or_404(ctx: &AppContext, repo: &str) -> Result<ResolvedRepo, Box<Response>> {
    let resolved = match ctx.resolve_repo(repo).await {
        Ok(Some(resolved)) => resolved,
        Ok(None) => return Err(Box::new(json_error(StatusCode::NOT_FOUND, "no such repo"))),
        Err(e) => return Err(Box::new(lookup_failed(repo, &e))),
    };
    match resolved.remote.find_repo_config().await {
        Ok(Some((config, _etag))) if config.deleted_at.is_none() => Ok(resolved),
        Ok(_) => Err(Box::new(json_error(StatusCode::NOT_FOUND, "no such repo"))),
        Err(e) => Err(Box::new(internal_failure("reading a repo's config", &e))),
    }
}

/// `GET /_internal/merge-requests/list?repo=[&before=]` — the newest MRs on
/// `repo`, of those numbered below `before` when given, as many as
/// [`gitquarry_wire::MrList`] allows. Those left out are counted in
/// `gitquarry_wire::OMITTED_HEADER`, with the `before` that lists them in
/// `gitquarry_wire::NEXT_BEFORE_HEADER`, and damaged ones in
/// `gitquarry_wire::UNREADABLE_HEADER`.
pub async fn handler_mr_list(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(repo) = params.get("repo") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?repo=");
    };
    let Ok(before) = params.get("before").map(|s| s.parse::<u64>()).transpose() else {
        return json_error(StatusCode::BAD_REQUEST, "invalid ?before=");
    };
    let target = match live_repo_or_404(&ctx, repo).await {
        Ok(target) => target,
        Err(resp) => return *resp,
    };
    match merge_requests::list_newest_merge_requests(ctx.backend().as_ref(), &ctx.cipher, &target.uid, before).await {
        Ok(mut mrs) => {
            for mr in &mut mrs.items {
                mr.author_uid = None;
            }
            mrs.into_response()
        }
        Err(e) => internal_failure("listing merge requests", &e),
    }
}

/// `GET /_internal/merge-requests?repo=&number=` — one MR plus the newest
/// of its comments and reviews, as many as [`MrDetail`] allows.
pub async fn handler_mr_detail(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(repo) = params.get("repo") else {
        return json_error(StatusCode::BAD_REQUEST, "missing ?repo=");
    };
    let Some(number) = params.get("number").and_then(|s| s.parse::<u64>().ok()) else {
        return json_error(StatusCode::BAD_REQUEST, "missing or invalid ?number=");
    };
    let target = match live_repo_or_404(&ctx, repo).await {
        Ok(target) => target,
        Err(resp) => return *resp,
    };
    let mr = match merge_request::get(&ctx, &target, number).await {
        Ok(Some(mr)) => mr,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "no such merge request"),
        Err(e) => return internal_failure("reading a merge request", &e),
    };
    // Whoever may comment decides how long the threads are, and federation
    // stops waiting after `LOOPBACK_REQUEST_TIMEOUT`.
    let limit = || TailLimit {
        entries: MrDetail::MAX_THREAD_ENTRIES,
        bytes: MrDetail::MAX_THREAD_BYTES,
    };
    let backend = ctx.backend();
    let threads = tokio::try_join!(
        merge_requests::list_newest_mr_comments(backend.as_ref(), &ctx.cipher, &target.uid, number, limit()),
        merge_requests::list_newest_mr_reviews(backend.as_ref(), &ctx.cipher, &target.uid, number, limit()),
    );
    let (comments, reviews) = match threads {
        Ok(threads) => threads,
        Err(e) => return internal_failure("reading a merge request's comments and reviews", &e),
    };
    let head_sha = match merge_request::source_head(&ctx, &target, &mr).await {
        Ok(head_sha) => head_sha,
        Err(e) => return internal_failure("reading a merge request's head", &e),
    };
    json_response(
        StatusCode::OK,
        &MrDetail {
            // The peer this ends up at has no use for our account ids.
            mr: MergeRequestMeta { author_uid: None, ..mr },
            unreadable: comments.unreadable + reviews.unreadable,
            comments: comments
                .items
                .into_iter()
                .map(|comment| MrComment {
                    author_uid: None,
                    ..comment
                })
                .collect(),
            comments_omitted: comments.omitted,
            reviews: reviews
                .items
                .into_iter()
                .map(|review| MrReview {
                    author_uid: None,
                    ..review
                })
                .collect(),
            reviews_omitted: reviews.omitted,
            head_sha,
        },
    )
}

/// Puts in the trail what the federation token of `account` did to merge
/// request `number` of `repo`. Here and not in federation, which may stop
/// waiting for the answer: a write that is done always has its entry.
async fn audit_federated(ctx: &AppContext, account: &str, action: &str, repo: &str, number: u64) {
    storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        account,
        action,
        &format!("{repo}!{number}"),
        Some("via=federation".to_string()),
    )
    .await;
}

#[derive(Deserialize)]
struct CreateMergeRequestBody {
    repo: String,
    source_repo: String,
    source_branch: String,
    target_branch: String,
    title: String,
    description: String,
    author: String,
    author_uid: Uid,
}

/// Federation forwards what a peer or token client sent as it came, so the
/// limit `/_api/v1` puts on the same text is applied here. 422, since
/// federation passes only that and 404 on to its caller.
fn refused_text(field: &str, text: &str) -> Option<Response> {
    let e = validate::validate_text_body(text).err()?;
    Some(json_error(StatusCode::UNPROCESSABLE_ENTITY, &format!("`{field}`: {e}")))
}

/// `POST /_internal/merge-requests` — caller (`gitquarry-federation`'s
/// `web::api_pulls::handler_create_post`) has already authorized `author` on
/// `repo` via `POST /_internal/authorize`, same division of labor this
/// module's own doc comment describes.
pub async fn handler_mr_create(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<CreateMergeRequestBody>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    if let Some(refused) = refused_text("description", &req.description) {
        return refused;
    }
    let target = match live_repo_or_404(&ctx, &req.repo).await {
        Ok(target) => target,
        Err(resp) => return *resp,
    };
    let source_uid = match live_repo_or_404(&ctx, &req.source_repo).await {
        Ok(source) => source.uid,
        Err(resp) if resp.status() == StatusCode::NOT_FOUND => {
            return json_error(StatusCode::NOT_FOUND, "no such source repo");
        }
        Err(resp) => return *resp,
    };
    if let Err(refused) = check_caller(&ctx, &req.author, &req.author_uid).await {
        return *refused;
    }
    let new = merge_request::NewMergeRequest {
        source_repo: &source_uid,
        source_branch: &req.source_branch,
        target_branch: &req.target_branch,
        title: &req.title,
        description: &req.description,
        author: &req.author,
    };
    match merge_request::create(&ctx, &target, new, Locale::DEFAULT).await {
        Ok(mr) => {
            audit_federated(&ctx, &req.author, "merge_request.create", &req.repo, mr.number).await;
            json_response(StatusCode::OK, &MergeRequestMeta { author_uid: None, ..mr })
        }
        Err(e) => merge_request_error("create", &e),
    }
}

#[derive(Deserialize)]
struct CommentMergeRequestBody {
    repo: String,
    number: u64,
    author: String,
    author_uid: Uid,
    body: String,
}

pub async fn handler_mr_comment(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<CommentMergeRequestBody>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let text = validate::trim_blank_lines(&req.body);
    if text.is_empty() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "`body` must not be empty");
    }
    if let Some(refused) = refused_text("body", text) {
        return refused;
    }
    let target = match live_repo_or_404(&ctx, &req.repo).await {
        Ok(target) => target,
        Err(resp) => return *resp,
    };
    if let Err(refused) = check_caller(&ctx, &req.author, &req.author_uid).await {
        return *refused;
    }
    match merge_request::add_comment(&ctx, &target, req.number, &req.author, text, Locale::DEFAULT).await {
        Ok(_) => {
            audit_federated(&ctx, &req.author, "merge_request.comment", &req.repo, req.number).await;
            json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
        }
        Err(e) => merge_request_error("comment", &e),
    }
}

#[derive(Deserialize)]
struct MergeMergeRequestBody {
    repo: String,
    number: u64,
    merged_by: String,
    merged_by_uid: Uid,
    #[serde(default)]
    strategy: gitquarry_wire::MergeStrategy,
    /// The token federation let the request in by; none from one that predates
    /// this field.
    #[serde(default)]
    token: Option<TokenInUse>,
}

/// `target` for a merge federation asks for, which lands only if its account,
/// its token and the repo still allow it then: git may take long over it.
fn guarded_merge(
    ctx: &Arc<AppContext>,
    target: ResolvedRepo,
    (by, by_uid): (&str, Uid),
    token: Option<TokenInUse>,
) -> ResolvedRepo {
    let asked = Arc::new((by.to_string(), by_uid, token, target.uid.clone()));
    let ctx = Arc::clone(ctx);
    let guard = WriteGuard::new(move || {
        let (ctx, asked) = (Arc::clone(&ctx), Arc::clone(&asked));
        REQUEST_BACKEND.scope(ctx.latest_backend(), async move {
            let (by, by_uid, token, uid) = asked.as_ref();
            let backend = ctx.backend();
            if let Some(token) = token
                && !token.is_live(backend.as_ref(), &ctx.cipher).await?
            {
                return Err(AccessLost::Credential.into());
            }
            let user = caller(&ctx, by, by_uid).await?.ok_or(AccessLost::Credential)?;
            let config = ctx.remote_for_uid(uid).find_repo_config().await?;
            let (config, _etag) = config
                .filter(|(config, _etag)| config.deleted_at.is_none())
                .ok_or(AccessLost::Repo)?;
            let held =
                access::effective_permission_for_user(backend.as_ref(), &ctx.cipher, &user, &config.full_name).await?;
            if !merge_request::may_merge(held) {
                return Err(AccessLost::Permission.into());
            }
            if config.archived {
                return Err(AccessLost::Archived.into());
            }
            Ok(())
        })
    });
    ResolvedRepo {
        uid: target.uid,
        remote: target.remote.guarded_by(guard),
    }
}

/// Mirrors federation's own `core_client::MergeResult` (an `untagged` enum)
/// without depending on `gitquarry-federation` — see this module's own doc
/// comment on why the two crates each keep a small local copy of shapes
/// that cross the boundary.
#[derive(Serialize)]
#[serde(untagged)]
enum MergeResultResponse {
    Merged {
        merged: bool,
        sha: String,
    },
    Conflict {
        merged: bool,
        conflicting_paths: Vec<String>,
    },
}

pub async fn handler_mr_merge(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<MergeMergeRequestBody>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let target = match live_repo_or_404(&ctx, &req.repo).await {
        Ok(target) => target,
        Err(resp) => return *resp,
    };
    if let Err(refused) = check_caller(&ctx, &req.merged_by, &req.merged_by_uid).await {
        return *refused;
    }
    let target = guarded_merge(&ctx, target, (&req.merged_by, req.merged_by_uid), req.token);
    match merge_request::merge(&ctx, &target, req.number, &req.merged_by, req.strategy, Locale::DEFAULT).await {
        Ok(merge_request::MergeOutcome::Merged(sha)) => {
            audit_federated(&ctx, &req.merged_by, "merge_request.merge", &req.repo, req.number).await;
            json_response(StatusCode::OK, &MergeResultResponse::Merged { merged: true, sha })
        }
        Ok(merge_request::MergeOutcome::Conflict(conflicting_paths)) => json_response(
            StatusCode::OK,
            &MergeResultResponse::Conflict {
                merged: false,
                conflicting_paths,
            },
        ),
        Err(e) => merge_request_error("merge", &e),
    }
}

#[derive(Deserialize)]
struct ForkFromRemoteRequest {
    source_git_base_url: String,
    source_repo_name: String,
    dest_full_name: String,
    /// `"user"` or `"group"` — matches [`OwnerRef`]'s own
    /// `#[serde(rename_all = "lowercase")]` tag, since `gitquarry-federation`
    /// has no direct dependency on this crate's storage types and sends the
    /// tag as a plain string instead.
    dest_owner_kind: String,
    dest_owner_uid: Uid,
    description: Option<String>,
    peer_label: String,
    acting_username: String,
    /// The account that asked for the fork: the name may be another's before it ends.
    acting_uid: Uid,
}

#[derive(Serialize)]
struct ForkOutcomeResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

fn fork_rejected(reason: impl Into<String>) -> Response {
    json_response(
        StatusCode::OK,
        &ForkOutcomeResponse {
            ok: false,
            repo_uid: None,
            reason: Some(reason.into()),
        },
    )
}

/// What the user who asked for the fork is told. A fetch failure carries
/// git's command line and stderr, the peer's address and local paths, so
/// only this server being busy (with fetches or with copies), the repo being
/// empty, the owner's quotas and a lost namespace are passed on as they are.
fn fork_failure_reason(peer: &str, repo: &str, error: &anyhow::Error) -> String {
    if let Some(busy) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::mirror::peer::PeerFetchBusy>())
    {
        return busy.to_string();
    }
    if let Some(busy) = error.downcast_ref::<TooManyCopies>() {
        return busy.to_string();
    }
    if let Some(empty) = error.downcast_ref::<EmptySource>() {
        return empty.to_string();
    }
    if let Some(over_quota) = error.downcast_ref::<OverQuota>() {
        return over_quota.to_string();
    }
    if let Some(too_many) = error.downcast_ref::<TooManyRepos>() {
        return too_many.to_string();
    }
    if let Some(lost) = AccessLost::of(error) {
        return lost.to_string();
    }
    tracing::warn!(target: "gitquarry::internal_api", peer, repo, error = %without_contents(error), "couldn't fork from a peer");
    "couldn't copy the repo from the peer, try again later".to_string()
}

/// Where a fork goes, as federation asks for it.
struct ForkDestination {
    /// Without the repo's own name.
    namespace: String,
    owner_kind: String,
    owner_uid: Uid,
}

/// The account `uid` while `username` names it, if it controls `dest`: its own user
/// namespace, any user's for an admin, or a group it holds at
/// least [`Permission::Owner`] on (anywhere in its ancestor chain, same bar
/// [`access::can_manage_group`] applies everywhere else). Checked here,
/// never trusted from the federation side: the account reaches this
/// handler having already authenticated to federation's own public API, but
/// federation itself has no way to know what namespaces that user actually
/// controls in this bucket.
///
/// The account or group is looked up by the namespace and must be the one
/// `dest` names as owner: the two arrive apart, and a repo of one's own under
/// somebody else's name would pass for theirs.
async fn acting_user_controls_namespace(
    ctx: &AppContext,
    (username, uid): (&str, &Uid),
    dest: &ForkDestination,
) -> Result<Option<User>> {
    let backend = ctx.latest_backend();
    let (named, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, username).await?;
    let Some(acting_user) = named.filter(|user| is_account(user, uid)) else {
        return Ok(None);
    };
    let controls = match dest.owner_kind.as_str() {
        "user" => {
            let (holder, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, &dest.namespace).await?;
            holder.is_some_and(|holder| holder.uid == dest.owner_uid)
                && (acting_user.is_admin || acting_user.uid == dest.owner_uid)
        }
        "group" => {
            let (group, _etag) = access::get_group(backend.as_ref(), &ctx.cipher, &dest.namespace).await?;
            let Some(group) = group.filter(|group| group.uid == dest.owner_uid) else {
                return Ok(None);
            };
            let chain = access::ancestor_group_chain(backend.as_ref(), &ctx.cipher, &group.name).await?;
            access::can_manage_group(Some(&acting_user), &chain)
        }
        _ => false,
    };
    Ok(controls.then_some(acting_user))
}

/// `POST /_internal/repos/fork-from-remote` — see `crate::domain::remote_fork`
/// for the actual git/storage mechanic; this handler's whole job is the
/// authorization check [`acting_user_controls_namespace`] performs before
/// ever calling it, plus turning `dest_owner_kind`/`dest_owner_uid` into the
/// [`OwnerRef`] that expects.
///
/// Runs to its end even if the call is dropped: a large repo outlasts the
/// timeouts of the browser and proxies in front of it, and a fork cut
/// half-way would have to start again from nothing.
pub async fn handler_fork_from_remote(State(ctx): State<Arc<AppContext>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<ForkFromRemoteRequest>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let shutdown = ctx.shutdown.clone();
    match shutdown
        .run_to_end(async move { fork_from_remote(&ctx, req).await })
        .await
    {
        Ok(response) => response,
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn fork_from_remote(ctx: &Arc<AppContext>, req: ForkFromRemoteRequest) -> Response {
    let dest_full_name = match validate::sanitize_path(&req.dest_full_name) {
        Ok(name) if name == req.dest_full_name => name,
        _ => return fork_rejected("invalid destination name"),
    };
    let Some((namespace, _name)) = dest_full_name.rsplit_once('/') else {
        return fork_rejected("the destination has no namespace");
    };
    let dest = ForkDestination {
        namespace: namespace.to_string(),
        owner_kind: req.dest_owner_kind,
        owner_uid: req.dest_owner_uid,
    };
    let controls = acting_user_controls_namespace(ctx, (&req.acting_username, &req.acting_uid), &dest).await;
    let acting_user = match controls {
        Ok(Some(user)) => user,
        Ok(None) => {
            return fork_rejected(format!("{} doesn't control that namespace", req.acting_username));
        }
        Err(e) => return internal_failure("checking a fork's destination", &e),
    };
    let dest_owner = match dest.owner_kind.as_str() {
        "user" => OwnerRef::User(dest.owner_uid.clone()),
        "group" => OwnerRef::Group(dest.owner_uid.clone()),
        _ => return json_error(StatusCode::BAD_REQUEST, "invalid dest_owner_kind"),
    };
    let asked = Arc::new((req.acting_username.clone(), req.acting_uid, dest));
    let guard_ctx = Arc::clone(ctx);
    let guard = WriteGuard::new(move || {
        let (ctx, asked) = (Arc::clone(&guard_ctx), Arc::clone(&asked));
        async move {
            let (username, uid, dest) = asked.as_ref();
            match acting_user_controls_namespace(&ctx, (username, uid), dest).await? {
                Some(_) => Ok(()),
                None => Err(AccessLost::Permission.into()),
            }
        }
    });
    let seed = SeedFromRemote {
        source_git_base_url: &req.source_git_base_url,
        source_repo_name: &req.source_repo_name,
        dest_full_name: &dest_full_name,
        dest_owner,
        description: req.description,
        peer_label: &req.peer_label,
        acting_username: &req.acting_username,
        guard: Some(guard),
    };
    let seeded = seed_from_remote(ctx, seed, Locale::DEFAULT);
    match repo_quota::exempt_if(acting_user.is_admin, seeded).await {
        Ok(Some(resolved)) => json_response(
            StatusCode::OK,
            &ForkOutcomeResponse {
                ok: true,
                repo_uid: Some(resolved.uid.as_str().to_string()),
                reason: None,
            },
        ),
        Ok(None) => fork_rejected(format!("{dest_full_name} already exists or is being created")),
        Err(e) => fork_rejected(fork_failure_reason(&req.peer_label, &req.source_repo_name, &e)),
    }
}
