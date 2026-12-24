use super::{IssueNumber, answer};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::{Gate, tracker_error};
use crate::app::AppContext;
use crate::tracker_client;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{
    AssigneeFilter, IssueQuery, IssueStatus, IssueSummary, MilestoneFilter, MilestoneSummaryDto, QuerySort, StateFilter,
};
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

/// Whether `issue` passes every filter of `q` but its state and sort,
/// as the web UI's issue list (tracker's `/_internal/issues/view`) does.
fn keeps(q: &IssueQuery, issue: &IssueSummary, milestones: &[MilestoneSummaryDto]) -> bool {
    let assigned = |name: &str| issue.assignees.iter().any(|a| a == name);
    q.labels.iter().all(|l| issue.labels.contains(l))
        && (!q.no_label || issue.labels.is_empty())
        && match &q.assignee {
            None => true,
            Some(AssigneeFilter::None) => issue.assignees.is_empty(),
            // Resolved to the token's owner by `filter`.
            Some(AssigneeFilter::Me) => false,
            Some(AssigneeFilter::User(name)) => assigned(name),
        }
        && match (&q.milestone, issue.milestone) {
            (None, _) => true,
            (Some(MilestoneFilter::None), milestone) => milestone.is_none(),
            (Some(MilestoneFilter::Named(_)), None) => false,
            (Some(MilestoneFilter::Named(name)), Some(number)) => {
                name.parse() == Ok(number) || milestones.iter().any(|m| m.number == number && m.title == *name)
            }
        }
        && q.author.as_ref().is_none_or(|author| issue.author == *author)
        && q.text.iter().all(|word| {
            let word = word.to_ascii_lowercase();
            issue.title.to_ascii_lowercase().contains(&word) || issue.body.to_ascii_lowercase().contains(&word)
        })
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
    let status = filter.status.map(|s| match s {
        IssueStatus::Open => "open",
        IssueStatus::Closed => "closed",
    });
    let listed = tracker_client::list_issues(gate.link, repo_uid, status)
        .await
        .map_err(|e| tracker_error(&e))?;
    let (mut issues, mut unreadable) = (listed.items, listed.unreadable);
    let by_title =
        matches!(&filter.query.milestone, Some(MilestoneFilter::Named(name)) if name.parse::<u64>().is_err());
    let milestones = if by_title {
        let listed = tracker_client::list_milestones(gate.link, repo_uid)
            .await
            .map_err(|e| tracker_error(&e))?;
        unreadable += listed.unreadable;
        listed.items
    } else {
        Vec::new()
    };
    issues.retain(|issue| keeps(&filter.query, issue, &milestones));
    match filter.query.sort {
        Some(QuerySort::CreatedAsc) => issues.sort_by_key(|issue| issue.number),
        Some(QuerySort::UpdatedDesc) => {
            issues.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| b.number.cmp(&a.number)))
        }
        _ => issues.sort_by_key(|issue| std::cmp::Reverse(issue.number)),
    }
    let total = issues.len();
    let end = skip.saturating_add(page.limit()).min(total);
    let items = issues
        .into_iter()
        .skip(skip)
        .take(page.limit())
        .map(|issue| gate.issue(&headers, issue))
        .collect();
    let next_cursor = (end < total)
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
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let mut issue = gate.existing(number.get()?).await?;
    let version = issue.version.take();
    answer(StatusCode::OK, &gate.issue(&headers, issue), version.as_deref())
}
