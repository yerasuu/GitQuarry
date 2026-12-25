use super::{Access, Gate, MrBody, MrNumber, Verdict, domain_error, no_such_mr};
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::Resource;
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::merge_request::{self as mrs, StatusFilter};
use crate::storage::entities::Visibility;
use crate::storage::merge_requests::{CommentAnchor, DiffSide, MrComment, MrStatus};
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::sync::Arc;

/// `?status=` and `?q=` of a list, checked at the edge.
struct Filter {
    status: StatusFilter,
    /// As sent, for the cursor scope.
    status_raw: &'static str,
    q: Option<String>,
}

fn filter(uri: &Uri) -> Result<Filter, ApiError> {
    let mut filter = Filter {
        status: StatusFilter::Open,
        status_raw: "open",
        q: None,
    };
    for (key, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "status" => (filter.status, filter.status_raw) = status(&value)?,
            "q" if value.is_empty() => filter.q = None,
            "q" => {
                validate::validate_query(&value).map_err(|e| super::invalid("q", &e))?;
                filter.q = Some(value.into_owned());
            }
            _ => {}
        }
    }
    Ok(filter)
}

/// `?status=` of a merge request list or search, and its name as sent;
/// empty is `open`.
pub(in crate::api) fn status(raw: &str) -> Result<(StatusFilter, &'static str), ApiError> {
    match raw {
        "" | "open" => Ok((StatusFilter::Open, "open")),
        "closed" => Ok((StatusFilter::NotOpen, "closed")),
        "all" => Ok((StatusFilter::All, "all")),
        _ => Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "`status` must be `open`, `closed` or `all`",
        )
        .with_hint("`closed` lists closed and merged ones; omit it for `open`")),
    }
}

/// `GET /_api/v1/repos/{uid}/merges[?status=open|closed|all][&q=]`: one
/// page of the repo's merge requests, newest first. `closed` keeps closed
/// and merged ones; `q` keeps those whose title or description contains it,
/// ignoring ASCII case. One that can't be parsed is counted in `unreadable`.
pub(in crate::api) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    page: PageRequest,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let filter = filter(&uri)?;
    let gate = Gate::open(&ctx, &principal, uid, Access::Read).await?;
    let resolved = &gate.target.resolved;
    let scope = format!(
        "merges.list:{}:{}:{}:{}",
        principal.token().uid,
        resolved.uid,
        filter.status_raw,
        filter.q.as_deref().unwrap_or_default()
    );
    let before = page
        .position(&ctx.cipher, &scope)?
        .map(|p| {
            p.parse::<u64>().map_err(|_| {
                ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing")
                    .with_hint("pass back `next_cursor` from the previous page unchanged")
            })
        })
        .transpose()?;
    let found = mrs::search(&ctx, resolved, filter.status, filter.q.as_deref())
        .await
        .map_err(|e| domain_error(&e))?;
    let mut mrs = found
        .items
        .into_iter()
        .filter(|mr| before.is_none_or(|b| mr.number < b))
        .peekable();
    let mut items = Vec::with_capacity(page.limit());
    let mut last = None;
    while items.len() < page.limit()
        && let Some(mr) = mrs.next()
    {
        last = Some(mr.number);
        items.push(gate.resource(&headers, mr));
    }
    let next_cursor = match (mrs.peek(), last) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, &last.to_string())?),
        _ => None,
    };
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable: found.unreadable,
    })
    .into_response())
}

#[derive(Debug, Serialize)]
pub(super) struct ViewBody {
    #[serde(flatten)]
    mr: MrBody,
    /// The source repo's full name; `null` when it is gone or this token
    /// can't see it.
    source_repo: Option<String>,
    /// The commit the source branch points at now, the one a review must
    /// name; `null` when the branch or its fork is gone.
    head_sha: Option<String>,
    /// `null` unless the merge request is open and its source still there.
    mergeability: Option<Mergeability>,
    reviews: Reviews,
    /// The oldest ones, as many as fit in the answer; [`comments`] lists all.
    comments: Vec<CommentBody>,
    /// Comments there are, damaged ones aside. Also what makes the `ETag`
    /// change when one is added that `comments` has no room for.
    comments_total: usize,
    /// Stored reviews and comments left out because they are damaged.
    unreadable: usize,
    /// Whether this token may edit, close, reopen or flip the draft flag
    /// of this merge request, and whether it may merge it.
    can_manage: bool,
    can_merge: bool,
}

#[derive(Debug, Serialize)]
struct Mergeability {
    /// The paths a merge would conflict in; empty when the probe found
    /// none or couldn't run.
    conflicts: Vec<String>,
    /// Whether the target branch could move to the source as it is.
    fast_forwardable: bool,
}

#[derive(Debug, Serialize)]
struct Reviews {
    /// Reviewers with a grant on the repo whose latest review approves the
    /// current `head_sha`.
    approved_by: Vec<String>,
    /// Reviewers with any permission on the repo whose latest review requests
    /// changes, whichever head it was made on; any blocks a merge.
    changes_requested_by: Vec<String>,
    /// Every review, oldest first.
    items: Vec<ReviewBody>,
}

#[derive(Debug, Serialize)]
pub(super) struct ReviewBody {
    pub(super) author: String,
    pub(super) verdict: Verdict,
    pub(super) body: String,
    pub(super) created_at: String,
    pub(super) head_sha: Option<String>,
    /// Made on the current `head_sha`.
    pub(super) current: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct CommentBody {
    /// The comment's key in its thread; `null` in the answer to the
    /// request that adds it, which the store doesn't hand back.
    pub(super) id: Option<String>,
    pub(super) author: String,
    pub(super) body: String,
    pub(super) created_at: String,
    /// `null` for a comment on the thread rather than a diff line.
    pub(super) anchor: Option<AnchorBody>,
}

#[derive(Debug, Serialize)]
pub(super) struct AnchorBody {
    pub(super) path: String,
    pub(super) side: &'static str,
    pub(super) line: u32,
}

impl From<(String, MrComment)> for CommentBody {
    fn from((id, comment): (String, MrComment)) -> Self {
        CommentBody {
            id: Some(id),
            author: comment.author,
            body: comment.body,
            created_at: comment.created_at,
            anchor: comment.anchor.as_ref().map(AnchorBody::from),
        }
    }
}

/// Bytes left in an answer for the comments it lists.
struct Room(usize);

/// Kept free of comments for what surrounds them: the resource envelope, or a
/// page's cursor and count.
const ENVELOPE_BYTES: usize = 1024;

impl Room {
    /// What the response cap leaves beside `others`, the rest of the answer.
    fn beside<T: Serialize>(ctx: &AppContext, others: &T) -> Result<Room, ApiError> {
        let taken = json_len(others)? + ENVELOPE_BYTES;
        Ok(Room(ctx.api_limits.max_response_bytes().saturating_sub(taken)))
    }

    /// Whether `comment` still fits, taking its room if it does.
    fn take(&mut self, comment: &CommentBody) -> Result<bool, ApiError> {
        let left = self.0.checked_sub(json_len(comment)? + 1);
        self.0 = left.unwrap_or(0);
        Ok(left.is_some())
    }
}

fn json_len<T: Serialize>(value: &T) -> Result<usize, ApiError> {
    serde_json::to_vec(value)
        .map(|json| json.len())
        .map_err(|e| ApiError::internal(&anyhow::Error::new(e)))
}

impl From<&CommentAnchor> for AnchorBody {
    fn from(anchor: &CommentAnchor) -> Self {
        AnchorBody {
            path: anchor.path.clone(),
            side: match anchor.side {
                DiffSide::Old => "old",
                DiffSide::New => "new",
            },
            line: anchor.line,
        }
    }
}

/// `GET /_api/v1/repos/{uid}/merges/{number}/comments`: one page of the merge
/// request's comments, oldest first. A page ends before `limit` rather than
/// go over the response cap.
pub(in crate::api) async fn comments(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MrNumber,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Access::Read).await?;
    let target = &gate.target.resolved;
    let number = number.get()?;
    let scope = format!("merges.comments:{}:{}:{number}", principal.token().uid, target.uid);
    // The last comment's key: they sort by the time they were made, and a
    // comment deleted between two pages moves no other.
    let after = page.position(&ctx.cipher, &scope)?;
    let internal = |e: anyhow::Error| ApiError::internal(&e);
    mrs::get(&ctx, target, number)
        .await
        .map_err(internal)?
        .ok_or_else(no_such_mr)?;
    let listed = mrs::list_readable_comments(&ctx, target, number)
        .await
        .map_err(internal)?;
    let mut comments = listed
        .items
        .into_iter()
        .filter(|(id, _)| after.as_ref().is_none_or(|after| id > after))
        .map(CommentBody::from)
        .peekable();
    let mut room = Room::beside(&ctx, &())?;
    let mut items: Vec<CommentBody> = Vec::with_capacity(page.limit());
    while items.len() < page.limit()
        && let Some(comment) = comments.peek()
    {
        // The first one goes in regardless, or its page would never advance.
        if !room.take(comment)? && !items.is_empty() {
            break;
        }
        items.extend(comments.next());
    }
    let next_cursor = match (comments.peek(), items.last().and_then(|c| c.id.as_deref())) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, last)?),
        _ => None,
    };
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable: listed.unreadable,
    })
    .into_response())
}

/// `GET /_api/v1/repos/{uid}/merges/{number}`: the merge request with its
/// reviews, comments, source head and, while open, whether it would merge
/// cleanly, with an `ETag` that `If-Match` on its writes takes back.
pub(in crate::api) async fn view(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MrNumber,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Access::Read).await?;
    let number = number.get()?;
    view_resource(&ctx, &principal, &gate, number, &headers)
        .await?
        .tagged(StatusCode::OK)
}

/// Merge request `number` as its `GET` answers it, so a write's `If-Match`
/// compares against the very body, and so the tag, a `GET` gives.
///
/// # Errors
///
/// `not_found` for a number the repo has no merge request under,
/// `internal` on storage or git failures.
pub(super) async fn view_resource(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    gate: &Gate,
    number: u64,
    headers: &HeaderMap,
) -> Result<Resource<ViewBody>, ApiError> {
    let target = &gate.target.resolved;
    let mr = mrs::get(ctx, target, number)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_mr)?;
    let internal = |e: anyhow::Error| ApiError::internal(&e);

    let head_sha = mrs::source_head(ctx, target, &mr).await.map_err(internal)?;
    let source_repo = if mr.source_repo == target.uid {
        Some(gate.target.full_name.clone())
    } else {
        let found = ctx
            .remote_for_uid(&mr.source_repo)
            .find_repo_config()
            .await
            .map_err(internal)?;
        // Reading the target says nothing about the source: a fork this
        // token can't see stays unnamed, as `no_such_repo` keeps it elsewhere.
        match found {
            Some((config, _etag))
                if config.deleted_at.is_none()
                    && (matches!(config.visibility, Visibility::Public | Visibility::Limited)
                        || principal
                            .permission_on(ctx, Area::Repo, &mr.source_repo, &config.full_name)
                            .await
                            .map_err(internal)?
                            >= Some(Permission::Reporter)) =>
            {
                Some(config.full_name)
            }
            _ => None,
        }
    };
    let mergeability = if mr.status == MrStatus::Open && head_sha.is_some() {
        let mirror = ctx.open_mirror_read(target).await.map_err(internal)?;
        let conflicts = mrs::conflicts(ctx, target, &mirror.path, &mr)
            .await
            .map_err(internal)?
            .unwrap_or_default();
        let fast_forwardable = mrs::fast_forwardable(ctx, target, &mirror.path, &mr)
            .await
            .map_err(internal)?;
        Some(Mergeability {
            conflicts,
            fast_forwardable,
        })
    } else {
        None
    };

    // Showing what can be read is safe: a merge reads the reviews again and
    // refuses on a damaged one.
    let listed_reviews = mrs::list_readable_reviews(ctx, target, number)
        .await
        .map_err(internal)?;
    let mut unreadable = listed_reviews.unreadable;
    let reviews = listed_reviews.items;
    let summary = mrs::counted_reviews(ctx, target, &gate.target.full_name, &reviews, head_sha.as_deref())
        .await
        .map_err(internal)?
        .counted;
    let reviews = Reviews {
        approved_by: summary.approved_by,
        changes_requested_by: summary.changes_requested_by,
        items: reviews
            .into_iter()
            .map(|review| ReviewBody {
                current: mrs::review_is_current(&review, head_sha.as_deref()),
                author: review.author,
                verdict: review.verdict.into(),
                body: review.body,
                created_at: review.created_at,
                head_sha: review.head_sha,
            })
            .collect(),
    };
    let listed_comments = mrs::list_readable_comments(ctx, target, number)
        .await
        .map_err(internal)?;
    unreadable += listed_comments.unreadable;

    let can_write = principal.ceiling(Area::Repo, &target.uid) >= Some(Permission::Developer);
    let can_manage = can_write && mrs::may_manage(&mr.author, &principal.user().username, Some(gate.permission));
    let can_merge = gate.can_merge(ctx, principal).await?;
    let (id, stamps) = gate.identity(&mr);
    let mut body = ViewBody {
        mr: MrBody::from(mr),
        source_repo,
        head_sha,
        mergeability,
        reviews,
        comments: Vec::new(),
        comments_total: listed_comments.items.len(),
        unreadable,
        can_manage,
        can_merge,
    };
    let mut room = Room::beside(ctx, &body)?;
    for comment in listed_comments.items.into_iter().map(CommentBody::from) {
        if !room.take(&comment)? {
            break;
        }
        body.comments.push(comment);
    }
    Ok(Resource::new(headers, id, stamps, Some(gate.permission), body))
}
