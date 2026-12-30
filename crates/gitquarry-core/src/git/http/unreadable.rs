//! What a request is told about a repo that is missing or has moved.

use super::auth::{Authz, Denial, authenticate, authorize, unknown_asker};
use super::route::{Kind, classify, query_param};
use super::{MAX_LFS_BATCH_BYTES, read_capped};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::repo_lookup::{Asker, NamedRepo, RepoLookup};
use crate::storage::entities::Visibility;
use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// Answers a git or LFS request for a repo that doesn't exist step by step
/// as [`handle`](super::handle) answers one the caller can't read, so that neither tells
/// them which names are taken: whoever sent no valid credential is asked for
/// one, as git needs to ever send any, and whoever did gets a 404.
///
/// `lookup` is the one that found no repo.
pub(super) async fn refuse_missing(
    ctx: &AppContext,
    lookup: &mut RepoLookup<'_>,
    kind: Kind,
    client_key: &str,
    req: Request,
) -> Result<Response> {
    let headers = req.headers().clone();
    if kind == Kind::LfsBatch {
        read_capped(req.into_body(), MAX_LFS_BATCH_BYTES, "reading LFS batch body").await?;
    }
    let asker = unknown_asker(&headers);
    if matches!(asker, Asker::Refused) {
        lookup.check_asked_groups().await?;
    }
    let denial = match authenticate(ctx, lookup, &headers, client_key, None).await? {
        Ok(caller) => {
            lookup.refuse(Asker::User(caller.user())).await?;
            Denial::NotFound
        }
        Err(denial) => {
            lookup.refuse(asker).await?;
            denial
        }
    };
    Ok(denial.into_response_for(kind))
}

/// Answers a git or LFS request for a name the repo had before a move.
/// Whoever may read the repo under the name it has now is sent there, or told
/// where it went if they are pushing: a push must not land in a repo other
/// than the one its remote names. Anyone else gets what
/// [`refuse_missing`] answers, so the name gives away neither that a repo
/// they can't see moved nor where to. Nobody reads an unlisted repo this way
/// without a grant on it.
pub(super) async fn answer_moved(
    ctx: &AppContext,
    lookup: &mut RepoLookup<'_>,
    moved: &NamedRepo,
    kind: Kind,
    client_key: &str,
    req: Request,
) -> Result<Response> {
    let (parts, body) = req.into_parts();
    if kind == Kind::LfsBatch {
        read_capped(body, MAX_LFS_BATCH_BYTES, "reading LFS batch body").await?;
    }
    // An unlisted repo is read by whoever has its address, and a rename is how
    // that address is taken back: the former one must not give out the new.
    let visibility = match moved.config.visibility {
        Visibility::Unlisted => Visibility::Private,
        other => other,
    };
    let authz = authorize(
        ctx,
        lookup,
        &parts.headers,
        client_key,
        moved,
        visibility,
        Permission::Reporter,
    )
    .await?;
    let denial = match authz {
        Authz::Allowed(_) if lookup.still_leads(moved).await? => None,
        Authz::Allowed(Some(caller)) => Some(caller.missing_repo(ctx, client_key)),
        Authz::Allowed(None) => {
            let req = Request::from_parts(parts, Body::empty());
            return refuse_missing(ctx, lookup, kind, client_key, req).await;
        }
        // "No permission" would say that there is a repo.
        Authz::Denied(Denial::Forbidden) => Some(Denial::NotFound),
        Authz::Denied(denial) => Some(denial),
    };
    if let Some(denial) = denial {
        return Ok(denial.into_response_for(kind));
    }
    let query = parts.uri.query();
    let is_push =
        kind == Kind::ReceivePack || query.is_some_and(|q| query_param(q, "service") == Some("git-receive-pack"));
    if is_push {
        let message = format!(
            "this repository moved to '{}': point the remote at its new address to push",
            moved.full_name
        );
        return Ok((StatusCode::FORBIDDEN, message).into_response());
    }
    let path = parts.uri.path();
    let (asked, ..) = classify(path).context("a git request whose path names no endpoint")?;
    // `asked` is the path without its leading `/`, up to the endpoint.
    let endpoint = &path.strip_prefix('/').unwrap_or(path)[asked.len()..];
    let query = query.map(|q| format!("?{q}")).unwrap_or_default();
    let location = format!("/{}{endpoint}{query}", moved.full_name);
    // 301 lets a client turn a POST into a GET; git only follows the redirect
    // of its first GET, git-lfs repeats the request on a 307.
    let status = if parts.method == Method::GET {
        StatusCode::MOVED_PERMANENTLY
    } else {
        StatusCode::TEMPORARY_REDIRECT
    };
    // A stored redirect would outlive the former name's reuse.
    let headers = [
        (header::LOCATION, location),
        (header::CACHE_CONTROL, "no-store".to_string()),
    ];
    Ok((status, headers).into_response())
}
