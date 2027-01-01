use super::preview::config;
use super::{IssueNumber, answer, no_such_issue};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::{Gate, tracker_error, wants_time};
use crate::app::AppContext;
use crate::tracker_client;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{
    AssigneeFilter, IssueQuery, IssueStatus, IssueValueFilter, IssueViewRequest, IssueViewSort, MilestoneFilter,
    MilestoneSummaryDto, QuerySort, StateFilter, TimeQuery,
};
use serde::Serialize;
use std::sync::Arc;

/// `?q=` and `?status=` of a list, read at the edge.
struct Filter {
    query: IssueQuery,
    /// `None` keeps open and closed alike.
    status: Option<IssueStatus>,
    /// What the cursor scope binds the page to: the query in its canonical
    /// form, so two spellings of one query share their pages.
    scope: String,
}

fn filter(uri: &Uri, me: &str) -> Result<Filter, ApiError> {
    let mut q = String::new();
    let mut status = None;
    for (key, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "q" => q = value.into_owned(),
            "status" => {
                status = Some(match value.as_ref() {
                    "" | "open" => Some(IssueStatus::Open),
                    "closed" => Some(IssueStatus::Closed),
                    "all" => None,
                    _ => {
                        return Err(ApiError::new(
                            ErrorCode::InvalidParameter,
                            "`status` must be `open`, `closed` or `all`",
                        )
                        .with_hint("omit it for `open`; `is:` in `q` overrides it"));
                    }
                });
            }
            _ => {}
        }
    }
    let mut query: IssueQuery = q.parse().map_err(|e| {
        ApiError::new(ErrorCode::InvalidParameter, format!("`q`: {e}"))
            .with_hint("e.g. `is:open label:bug assignee:me sort:updated-desc login`")
    })?;
    if query.sort == Some(QuerySort::CommentsDesc) {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "`q`: `sort:comments-desc` isn't supported here",
        )
        .with_hint("use `sort:created-desc`, `sort:created-asc` or `sort:updated-desc`"));
    }
    let status = match query.state.take() {
        Some(StateFilter::Open) => Some(IssueStatus::Open),
        Some(StateFilter::Closed) => Some(IssueStatus::Closed),
        None => status.unwrap_or(Some(IssueStatus::Open)),
    };
    if query.assignee == Some(AssigneeFilter::Me) {
        query.assignee = Some(AssigneeFilter::User(me.to_string()));
    }
    if query.author.as_deref() == Some("me") {
        query.author = Some(me.to_string());
    }
    let status_name = match status {
        Some(IssueStatus::Open) => "open",
        Some(IssueStatus::Closed) => "closed",
        None => "all",
    };
    let scope = format!("{status_name}:{query}");
    Ok(Filter { query, status, scope })
}

/// What tracker is asked for: the `limit` issues after the first `skip` that
/// `filter` keeps. `milestones` turns a milestone named by title into numbers.
fn view_request(filter: Filter, milestones: &[MilestoneSummaryDto], skip: usize, limit: usize) -> IssueViewRequest {
    let q = filter.query;
    IssueViewRequest {
        status: filter.status,
        // Resolved to the token's owner by `filter`; as it stands it names nobody.
        matches_nothing: q.assignee == Some(AssigneeFilter::Me),
        labels: q.labels,
        no_label: q.no_label,
        assignee: q.assignee.and_then(|assignee| match assignee {
            AssigneeFilter::None => Some(IssueValueFilter::Unset),
            AssigneeFilter::Me => None,
            AssigneeFilter::User(name) => Some(IssueValueFilter::Is(name)),
        }),
        milestone: q.milestone.map(|milestone| match milestone {
            MilestoneFilter::None => IssueValueFilter::Unset,
            MilestoneFilter::Named(name) => IssueValueFilter::Is(name.parse().map_or_else(
                |_| {
                    milestones
                        .iter()
                        .filter(|m| m.title == name)
                        .map(|m| m.number)
                        .collect()
                },
                |number| vec![number],
            )),
        }),
        author: q.author,
        confidential: q.confidential,
        text: q.text,
        sort: match q.sort {
            Some(QuerySort::CreatedAsc) => IssueViewSort::Oldest,
            Some(QuerySort::UpdatedDesc) => IssueViewSort::Updated,
            _ => IssueViewSort::Newest,
        },
        page_size: limit,
        offset: Some(skip),
        ..IssueViewRequest::default()
    }
}

/// `GET /_api/v1/repos/{uid}/issues[?q=][&status=]`: one page of the
/// repo's issues matching `q`, newest first unless `q` sorts otherwise.
/// Pages are cut by position in the sorted list, so an issue filed or
/// changed between two pages can shift what the next one starts with. An
/// issue that can't be parsed is counted in `unreadable`, and so is a
/// milestone when `q` names one by title, since it may be the one meant.
pub(in crate::api) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    page: PageRequest,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let filter = filter(&uri, &principal.user().username)?;
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let repo_uid = &gate.target.resolved.uid;
    let scope = format!("issues.list:{}:{repo_uid}:{}", principal.token().uid, filter.scope);
    let skip = page
        .position(&ctx.cipher, &scope)?
        .map(|p| {
            p.parse::<usize>().map_err(|_| {
                ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing")
                    .with_hint("pass back `next_cursor` from the previous page unchanged")
            })
        })
        .transpose()?
        .unwrap_or(0);
    let by_title =
        matches!(&filter.query.milestone, Some(MilestoneFilter::Named(name)) if name.parse::<u64>().is_err());
    let (milestones, unread_milestones) = if by_title {
        let listed = tracker_client::list_milestones(gate.link, repo_uid, &gate.viewer)
            .await
            .map_err(|e| tracker_error(&e))?;
        (listed.items, listed.unreadable)
    } else {
        (Vec::new(), 0)
    };
    let status = filter.status;
    let request = view_request(filter, &milestones, skip, page.limit());
    let view = tracker_client::issue_view(gate.link, repo_uid, &gate.viewer, &request)
        .await
        .map_err(|e| tracker_error(&e))?;
    let unreadable = view.unreadable + unread_milestones;
    let total = match status {
        Some(IssueStatus::Open) => view.open,
        Some(IssueStatus::Closed) => view.closed,
        None => view.open + view.closed,
    };
    let end = skip.saturating_add(view.issues.len());
    let more = !view.issues.is_empty() && end < total;
    let items = view
        .issues
        .into_iter()
        .map(|issue| gate.issue(&headers, issue))
        .collect();
    let next_cursor = more
        .then(|| cursor::seal(&ctx.cipher, &scope, &end.to_string()))
        .transpose()?;
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable,
    })
    .into_response())
}

/// `GET /_api/v1/repos/{uid}/issues/{number}`: one issue, with the `ETag`
/// that `If-Match` on its `PATCH` takes back.
pub(in crate::api) async fn view(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let with_time = wants_time(&uri)?;
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let number = number.get()?;
    let mut issue = gate.existing(number).await?;
    let version = issue.version.take();
    let time = if with_time {
        // The totals alone, which are the same for whoever sees the issue.
        let reader = TimeQuery::default();
        let time = tracker_client::issue_time(gate.link, &gate.target.resolved.uid, &gate.viewer, number, &reader)
            .await
            .map_err(|e| tracker_error(&e))?
            .ok_or_else(no_such_issue)?;
        Some(time)
    } else {
        None
    };
    let body = gate.issue_with_time(&headers, issue, time.as_ref());
    answer(StatusCode::OK, &body, version.as_deref())
}

/// One of the repo's issue kinds. `level` is its place in the hierarchy, 1 the
/// highest, `None` for a kind that nests freely.
#[derive(Debug, Serialize)]
struct KindBody {
    id: String,
    name: String,
    level: Option<u8>,
}

/// The answer of `GET /repos/{uid}/issues/kinds`.
#[derive(Debug, Serialize)]
pub(in crate::api) struct KindsBody {
    kinds: Vec<KindBody>,
}

/// `GET /_api/v1/repos/{uid}/issues/kinds`: the kinds an issue of the repo may
/// have, in the order the web UI offers them, the defaults for a repo that
/// never edited its own.
pub(in crate::api) async fn kinds(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
) -> Result<Json<KindsBody>, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let kinds = config(&gate)
        .await?
        .effective_issue_kinds()
        .iter()
        .map(|kind| KindBody {
            id: kind.id.clone(),
            name: kind.name.clone(),
            level: kind.level,
        })
        .collect();
    Ok(Json(KindsBody { kinds }))
}
