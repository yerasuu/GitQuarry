//! `GET /_api/v1/search` (kb #438): one query across the repos the token
//! names or has a place holding, for an agent or `gq search`.
//!
//! Only what is cheap to read for many repos at once is searched across
//! them: a repo's own config (`type=repos`), its merge requests
//! (`type=merges`) and the commit subjects of its stored search index
//! (`type=commits`, `storage::search_index`, built after each push). Code is
//! not in that index, so `type=code` needs `repo` and is the per-repo
//! `GET /repos/{uid}/search`, answered here as it answers there: a request
//! never runs git over every repo a token names.
//!
//! Every hit passes the same gate as reading its repo by uid
//! ([`super::repos::repo`]): a repo the token doesn't reach, can't read, or
//! that is gone adds nothing, not even to a count. Merge requests and
//! commits span the whole tree, so a repo where the token is confined to
//! paths adds none of them, as its own merge request list refuses it.
//! [`MAX_SEARCH_REPOS`] bounds the repos one request examines; past it the
//! page ends with a cursor at the next repo.

use super::auth::{ApiPrincipal, Area};
use super::code;
use super::cursor::{self, PageRequest};
use super::error::{ApiError, ErrorCode};
use super::limits::MAX_SEARCH_REPOS;
use super::merges::{self, MrBody};
use super::repos::{RepoBody, RepoUid, Target, parse_uid, repo};
use super::resource::{Operation, Resource};
use super::revision::RevisionRequest;
use crate::app::AppContext;
use crate::auth::domain::pat;
use crate::auth::entities::Permission;
use crate::client_url;
use crate::domain::merge_request::StatusFilter;
use crate::storage::entities::RepoConfig;
use crate::storage::search_index;
use crate::storage::uid::Uid;
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::PartialListing;
use serde::Serialize;
use std::borrow::Cow;
use std::ops::Bound;
use std::sync::Arc;

/// What `type=` asks for, besides `code`, which is not scanned here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scan {
    Repos,
    Merges,
    Commits,
}

impl Scan {
    fn as_str(self) -> &'static str {
        match self {
            Scan::Repos => "repos",
            Scan::Merges => "merges",
            Scan::Commits => "commits",
        }
    }

    /// Whether a hit shows what lies outside a token's path list.
    fn spans_tree(self) -> bool {
        self != Scan::Repos
    }

    /// What a token needs read on for its hits.
    fn area(self) -> Area {
        match self {
            Scan::Repos => Area::Repo,
            Scan::Merges => Area::MergeRequests,
            Scan::Commits => Area::Contents,
        }
    }
}

enum Type {
    Code,
    Scan(Scan),
}

impl Type {
    fn area(&self) -> Area {
        match self {
            Type::Code => Area::Contents,
            Type::Scan(scan) => scan.area(),
        }
    }
}

/// The query string, checked at the edge; empty and absent are the same.
struct Query {
    kind: Type,
    q: String,
    status: StatusFilter,
    status_raw: &'static str,
    namespace: Option<String>,
    /// As sent: [`repo`] answers a malformed one as a missing repo.
    repo: Option<String>,
}

fn invalid(message: impl Into<Cow<'static, str>>, hint: &'static str) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message).with_hint(hint)
}

fn query(uri: &Uri) -> Result<Query, ApiError> {
    let mut kind = None;
    let mut q = None;
    let mut status = (StatusFilter::Open, "open");
    let mut namespace = None;
    let mut repo = None;
    for (key, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "type" => {
                kind = match value.as_ref() {
                    "" => None,
                    "repos" => Some(Type::Scan(Scan::Repos)),
                    "merges" => Some(Type::Scan(Scan::Merges)),
                    "commits" => Some(Type::Scan(Scan::Commits)),
                    "code" => Some(Type::Code),
                    _ => return Err(type_missing()),
                }
            }
            "q" => q = (!value.is_empty()).then(|| value.into_owned()),
            "status" => status = merges::status(&value)?,
            "namespace" if value.is_empty() => namespace = None,
            "namespace" => {
                let clean = validate::sanitize_path(&value).map_err(|e| {
                    invalid(
                        format!("`namespace`: {e}"),
                        "pass a username or group path such as `alice` or `team/sub`",
                    )
                })?;
                namespace = Some(clean);
            }
            "repo" => repo = (!value.is_empty()).then(|| value.into_owned()),
            _ => {}
        }
    }
    let kind = kind.ok_or_else(type_missing)?;
    let q = q.unwrap_or_default();
    validate::validate_query(&q).map_err(|e| {
        invalid(
            format!("`q`: {e}"),
            "pass the text to find as `q`; it is matched as a fixed string, ignoring ASCII case",
        )
    })?;
    Ok(Query {
        kind,
        q,
        status: status.0,
        status_raw: status.1,
        namespace,
        repo,
    })
}

fn type_missing() -> ApiError {
    invalid(
        "`type` must be `repos`, `merges`, `commits` or `code`",
        "`code` also needs `repo`, the uid of the one repo to search",
    )
}

/// Where a page resumes: the repo to start at, and how many of its hits
/// earlier pages answered.
struct Position {
    repo: Uid,
    skip: usize,
}

impl Position {
    fn seal(&self, ctx: &AppContext, scope: &str) -> Result<String, ApiError> {
        cursor::seal(&ctx.cipher, scope, &format!("{} {}", self.repo, self.skip))
    }

    fn open(ctx: &AppContext, page: &PageRequest, scope: &str) -> Result<Option<Position>, ApiError> {
        let Some(raw) = page.position(&ctx.cipher, scope)? else {
            return Ok(None);
        };
        raw.split_once(' ')
            .and_then(|(repo, skip)| {
                Some(Position {
                    repo: parse_uid(repo)?,
                    skip: skip.parse().ok()?,
                })
            })
            .map(Some)
            .ok_or_else(|| {
                ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this search")
                    .with_hint("pass back `next_cursor` from the previous page unchanged")
            })
    }
}

/// The repo a merge request or commit hit lives in.
#[derive(Debug, Clone, Serialize)]
struct RepoRef {
    uid: Uid,
    url: Option<String>,
    full_name: String,
}

impl RepoRef {
    fn of(headers: &HeaderMap, target: &Target) -> RepoRef {
        let uid = target.resolved.uid.clone();
        RepoRef {
            url: client_url::base_url(headers).map(|base| format!("{base}{}/repos/{uid}", super::PREFIX)),
            uid,
            full_name: target.full_name.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
struct MergeHit {
    #[serde(flatten)]
    mr: Resource<MrBody>,
    repo: RepoRef,
}

#[derive(Debug, Serialize)]
struct CommitHit {
    repo: RepoRef,
    sha: String,
    subject: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Hit {
    Repo(Resource<RepoBody>),
    Merge(MergeHit),
    Commit(CommitHit),
}

#[derive(Debug, Serialize)]
struct Hits {
    #[serde(rename = "type")]
    kind: &'static str,
    query: String,
    items: Vec<Hit>,
    next_cursor: Option<String>,
    /// The page stopped at [`MAX_SEARCH_REPOS`], not at `limit`.
    budget_exhausted: bool,
    /// Merge requests that can't be parsed, over the repos this page examined.
    unreadable: usize,
}

/// `GET /_api/v1/search?type=&q=[&status=&namespace=&repo=&limit=&cursor=]`:
/// one page of the hits of `q` across the repos the token reaches and may
/// read, in repo uid order, newest first within a repo. `type=code` is
/// `GET /repos/{repo}/search` with this query string.
pub(super) async fn search(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    rev: RevisionRequest,
    page: PageRequest,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let query = query(&uri)?;
    if principal.scope_ceiling(query.kind.area()).is_none() {
        let needed = match query.kind.area() {
            Area::MergeRequests => "merge_requests:read",
            Area::Repo
            | Area::Contents
            | Area::Refs
            | Area::Rules
            | Area::TrackerSettings
            | Area::Webhooks(_)
            | Area::Members(_)
            | Area::Merge
            | Area::Releases
            | Area::Tracker => "contents:read",
        };
        return Err(
            ApiError::new(ErrorCode::Forbidden, format!("this needs the `{needed}` permission"))
                .with_hint(format!("use a token with `{needed}` over the repos to search")),
        );
    }
    let scan = match query.kind {
        Type::Scan(scan) => scan,
        Type::Code => {
            let Some(raw) = query.repo.as_deref() else {
                return Err(invalid(
                    "`type=code` needs `repo`",
                    "code isn't indexed across repos: pass the uid of the repo to search as `repo`",
                ));
            };
            return code::search(State(ctx), principal, rev, page, RepoUid::parse(raw), uri).await;
        }
    };
    // Bound to the token and every filter, so a cursor resumes only the
    // search that issued it.
    let scope = format!(
        "search:{}:{}:{}:{}\0{}\0{}",
        principal.token().uid,
        scan.as_str(),
        query.status_raw,
        query.namespace.as_deref().unwrap_or_default(),
        query.repo.as_deref().unwrap_or_default(),
        query.q,
    );
    let start = Position::open(&ctx, &page, &scope)?;
    let mut items = Vec::with_capacity(page.limit());
    let mut next = None;
    let mut budget_exhausted = false;
    let mut unreadable = 0;
    if let Some(raw) = query.repo.as_deref() {
        let (target, permission) = repo(&ctx, &principal, scan.area(), RepoUid::parse(raw), Operation::Read).await?;
        if scan.spans_tree() {
            principal.require_whole_repo(&target.resolved.uid, "its merge requests and commits span")?;
        }
        let uid = target.resolved.uid.clone();
        let found = hits(&ctx, &principal, &headers, &query, scan, target, permission).await?;
        let skip = start.map_or(0, |p| p.skip);
        unreadable = found.unreadable;
        next = take(found.items, skip, page.limit(), &mut items).map(|skip| Position { repo: uid, skip });
    } else {
        let lower = start.as_ref().map_or(Bound::Unbounded, |p| Bound::Included(&p.repo));
        let candidates = pat::candidate_repos(&ctx, principal.token())
            .await
            .map_err(|e| ApiError::internal(&e))?;
        let mut named = candidates.range::<Uid, _>((lower, Bound::Unbounded)).peekable();
        let mut examined = 0;
        while let Some(uid) = named.next() {
            if examined == MAX_SEARCH_REPOS {
                next = Some(Position {
                    repo: uid.clone(),
                    skip: 0,
                });
                budget_exhausted = true;
                break;
            }
            examined += 1;
            let found = readable_hits(&ctx, &principal, &headers, &query, scan, uid).await?;
            let skip = start.as_ref().filter(|p| &p.repo == uid).map_or(0, |p| p.skip);
            unreadable += found.unreadable;
            if let Some(skip) = take(found.items, skip, page.limit() - items.len(), &mut items) {
                next = Some(Position {
                    repo: uid.clone(),
                    skip,
                });
                break;
            }
            if items.len() == page.limit() {
                next = named.peek().map(|uid| Position {
                    repo: (*uid).clone(),
                    skip: 0,
                });
                break;
            }
        }
    }
    let next_cursor = next.map(|p| p.seal(&ctx, &scope)).transpose()?;
    Ok(Json(Hits {
        kind: scan.as_str(),
        query: query.q,
        items,
        next_cursor,
        budget_exhausted,
        unreadable,
    })
    .into_response())
}

/// Moves up to `room` of `found` after the first `skip` into `items`; the
/// new skip when some are left over.
fn take(found: Vec<Hit>, skip: usize, room: usize, items: &mut Vec<Hit>) -> Option<usize> {
    let total = found.len();
    let taken = total.saturating_sub(skip).min(room);
    items.extend(found.into_iter().skip(skip).take(room));
    (skip + taken < total).then_some(skip + taken)
}

/// Hits of a scan that leaves nothing out.
fn all(items: Vec<Hit>) -> PartialListing<Hit> {
    PartialListing { items, unreadable: 0 }
}

/// The hits in the repo `uid`, none when this token may not see them.
async fn readable_hits(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    headers: &HeaderMap,
    query: &Query,
    scan: Scan,
    uid: &Uid,
) -> Result<PartialListing<Hit>, ApiError> {
    let (target, permission) = match repo(
        ctx,
        principal,
        scan.area(),
        RepoUid::parse(uid.as_str()),
        Operation::Read,
    )
    .await
    {
        Ok(found) => found,
        Err(e) if matches!(e.code(), ErrorCode::NotFound | ErrorCode::Forbidden) => return Ok(all(Vec::new())),
        Err(e) => return Err(e),
    };
    if scan.spans_tree() && principal.confined_to(uid).is_some() {
        return Ok(all(Vec::new()));
    }
    hits(ctx, principal, headers, query, scan, target, permission).await
}

/// The hits in `target`, which the token may read whole when `scan` spans
/// the tree.
async fn hits(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    headers: &HeaderMap,
    query: &Query,
    scan: Scan,
    target: Target,
    permission: Permission,
) -> Result<PartialListing<Hit>, ApiError> {
    if let Some(ns) = &query.namespace
        && target.full_name.rsplit_once('/').map(|(n, _)| n) != Some(ns.as_str())
    {
        return Ok(all(Vec::new()));
    }
    match scan {
        Scan::Repos => {
            if !matches_repo(target.config(), &query.q) {
                return Ok(all(Vec::new()));
            }
            Ok(all(vec![Hit::Repo(
                target.resource(principal, ctx, headers, permission).await?,
            )]))
        }
        Scan::Merges => {
            let repo = RepoRef::of(headers, &target);
            let found = merges::matching(ctx, headers, target, permission, query.status, &query.q).await?;
            Ok(PartialListing {
                items: found
                    .items
                    .into_iter()
                    .map(|mr| Hit::Merge(MergeHit { mr, repo: repo.clone() }))
                    .collect(),
                unreadable: found.unreadable,
            })
        }
        Scan::Commits => {
            let (index, _) = search_index::get_search_index(ctx.backend().as_ref(), &ctx.cipher, &target.resolved.uid)
                .await
                .map_err(|e| ApiError::internal(&e))?;
            // A repo not pushed to since indexing shipped has no index; it is
            // left out rather than read with git.
            let Some(index) = index.filter(|index| index.last_indexed_sha.is_some()) else {
                return Ok(all(Vec::new()));
            };
            let repo = RepoRef::of(headers, &target);
            let hits = index.into_matching_commits(&query.q).map(|commit| {
                Hit::Commit(CommitHit {
                    repo: repo.clone(),
                    sha: commit.sha,
                    subject: commit.subject,
                })
            });
            Ok(all(hits.collect()))
        }
    }
}

/// Whether `q` is in the repo's name, display name, description or a
/// topic, ignoring ASCII case: the fields the web UI's repo index and peer
/// search match.
fn matches_repo(config: &RepoConfig, q: &str) -> bool {
    let q = q.to_ascii_lowercase();
    let has = |text: &str| text.to_ascii_lowercase().contains(&q);
    has(&config.full_name)
        || config.display_name.as_deref().is_some_and(has)
        || config.description.as_deref().is_some_and(has)
        || config.topics.iter().any(|topic| has(topic))
}
