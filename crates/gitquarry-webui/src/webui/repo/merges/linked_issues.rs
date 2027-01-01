//! The tasks of a merge request page: the issues linked to it by hand and
//! those its text closes, each with whether merging closes it.

use super::handlers::{mr_error, require_manage_permission, resolve_target};
use super::mutation_url;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::repo::issues::{confidential_badge, parse_issue_numbers};
use crate::webui::{
    AppError, PreEscaped, State_, csrf_field, effective_locale, repo_link, require_csrf, require_login, tracker_client,
    url_encode,
};
use anyhow::Result;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::{ResolvedRepo, TrackerLink};
use gitquarry_core::domain::merge_request::{self as mrs, ClosingBranches};
use gitquarry_core::storage::merge_requests::{MergeRequestMeta, MrStatus};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::{issues as issues_t, merges as t};
use gitquarry_wire::tracker::{
    EditMergeRequestIssuesRequest, IssueStatus, LinkIssueDto, MergeRequestIssueDto, MergeRequestIssuesDto, Viewer,
};
use maud::{Html, html};
use std::collections::BTreeSet;

pub(super) struct LinkedIssues<'a> {
    mr: &'a MergeRequestMeta,
    issues: MergeRequestIssuesDto,
    branch_closes: bool,
}

/// `None` from a tracker older than the links.
pub(super) async fn load<'a>(
    tracker: &TrackerLink,
    target: &ResolvedRepo,
    viewer: &Viewer,
    mr: &'a MergeRequestMeta,
) -> Result<Option<LinkedIssues<'a>>> {
    let Some(issues) = tracker_client::merge_request_issues(tracker, &target.uid, viewer, mr.number).await? else {
        return Ok(None);
    };
    Ok(Some(LinkedIssues {
        mr,
        issues,
        branch_closes: ClosingBranches::of(target).await?.contains(&mr.target_branch),
    }))
}

/// Whether something is left undone in it that closing it doesn't settle.
fn unfinished(entry: &MergeRequestIssueDto) -> bool {
    blocked(entry) || open_subtasks(entry) > 0
}

fn blocked(entry: &MergeRequestIssueDto) -> bool {
    around(entry).is_some_and(|around| around.blocked)
}

fn open_subtasks(entry: &MergeRequestIssueDto) -> usize {
    around(entry).map_or(0, |around| around.total.saturating_sub(around.closed))
}

fn around(entry: &MergeRequestIssueDto) -> Option<&gitquarry_wire::tracker::IssueChildAroundDto> {
    entry.issue.child.as_ref()?.around.as_ref()
}

fn csv(numbers: impl Iterator<Item = u64>) -> String {
    let numbers: Vec<String> = numbers.map(|number| number.to_string()).collect();
    numbers.join(",")
}

const UNLINK_FORM: &str = "mr-issue-unlink";

impl LinkedIssues<'_> {
    /// Nothing at all when there is no task to show and the reader can't link
    /// one.
    pub(super) fn render(
        &self,
        repo_name: &str,
        repo_uid: &str,
        can_manage: bool,
        headers: &HeaderMap,
        locale: Locale,
    ) -> Html {
        let entries = &self.issues.issues;
        let editable = can_manage && self.mr.status != MrStatus::Merged;
        if entries.is_empty() && !editable && self.issues.unreadable == 0 {
            return html! {};
        }
        let action = mutation_url("issues", repo_name);
        let ids = html! {
            (PreEscaped(csrf_field(headers)))
            input type="hidden" name="number" value=(self.mr.number);
            input type="hidden" name="repo_uid" value=(repo_uid);
        };
        html! {
            section id="mr-issues" {
                h4 { (t::linked_issues_heading(locale)) }
                (unreadable_notice(self.issues.unreadable, issues_t::unreadable_links_warning, locale))
                @if editable {
                    form method="post" action=(action) {
                        (ids)
                        // What the reader saw: saving sends only what they changed, and
                        // leaves alone a link somebody else made or edited meanwhile.
                        input type="hidden" name="shown" value=(csv(entries.iter().map(|e| e.issue.number)));
                        input type="hidden" name="was" value=(csv(entries.iter().filter(|e| e.closes).map(|e| e.issue.number)));
                        (self.table(true, repo_name, locale))
                        p {
                            label for="mr-link-issue" { (t::link_issue_label(locale)) } " "
                            input id="mr-link-issue" name="link" size="12" placeholder="#";
                            " " button type="submit" { (t::save_button(locale)) }
                        }
                    }
                    // A form of its own, or pressing Enter in the field above would
                    // press the first of its buttons.
                    form method="post" action=(action) id=(UNLINK_FORM) { (ids) }
                } @else {
                    (self.table(false, repo_name, locale))
                }
                (self.outcome(repo_name, locale))
            }
        }
    }

    fn table(&self, editable: bool, repo_name: &str, locale: Locale) -> Html {
        html! {
            @if !self.issues.issues.is_empty() {
                div class="scroll-x" {
                    table class="list linked-issues" {
                        thead {
                            tr {
                                th scope="col" { (t::linked_issue_column(locale)) }
                                th scope="col" { (t::linked_issue_origin_column(locale)) }
                                th scope="col" { (t::linked_issue_closes_column(locale)) }
                                @if editable { th scope="col" {} }
                            }
                        }
                        tbody { @for entry in &self.issues.issues { (row(entry, editable, repo_name, locale)) } }
                    }
                }
                @if self.issues.partial { p class="muted" { (issues_t::list_partial_hint(locale)) } }
            }
        }
    }

    /// What merging it now closes; nothing once it isn't open.
    fn outcome(&self, repo_name: &str, locale: Locale) -> Html {
        if self.mr.status != MrStatus::Open {
            return html! {};
        }
        if !self.branch_closes {
            return html! { p class="muted" id="mr-will-close" { (t::closes_nothing_here(locale)) } };
        }
        let closing: Vec<&MergeRequestIssueDto> = self
            .issues
            .issues
            .iter()
            .filter(|entry| entry.closes && entry.issue.status == IssueStatus::Open)
            .collect();
        html! {
            p class="muted" id="mr-will-close" {
                (t::will_close_prefix(locale)) " " code { (self.mr.target_branch) } " "
                @if closing.is_empty() {
                    (t::closes_nothing_suffix(locale))
                } @else {
                    (t::will_close_suffix(locale))
                    @for (i, entry) in closing.iter().enumerate() {
                        @if i > 0 { "," }
                        " " (issue_link(entry, repo_name, None, locale))
                    }
                }
            }
            @if closing.iter().any(|entry| unfinished(entry)) {
                p class="alert alert-warn" id="mr-closes-unfinished" { (t::will_close_with_notice(locale)) }
            }
        }
    }
}

fn issue_link(entry: &MergeRequestIssueDto, repo_name: &str, title: Option<&str>, locale: Locale) -> Html {
    let number = entry.issue.number;
    html! {
        a href=(repo_link(repo_name, "issue", "").number(number).to_string()) {
            "#" (number) @if let Some(title) = title { " " (title) }
        }
        (confidential_badge(entry.issue.confidential, locale))
    }
}

fn row(entry: &MergeRequestIssueDto, editable: bool, repo_name: &str, locale: Locale) -> Html {
    let number = entry.issue.number;
    html! {
        tr {
            td {
                (issue_link(entry, repo_name, Some(&entry.issue.title), locale))
                @if entry.issue.status == IssueStatus::Closed {
                    " " span class="badge" { (issues_t::closed_status(locale)) }
                } @else {
                    @if blocked(entry) { " " span class="badge warn" { (issues_t::subtask_blocked_badge(locale)) } }
                    @let open = open_subtasks(entry);
                    @if open > 0 { " " span class="badge warn" { (t::linked_issue_open_subtasks(locale, open)) } }
                }
            }
            td class="muted" {
                @if entry.linked { (t::linked_issue_by_link(locale)) }
                @if entry.linked && entry.by_keyword { ", " }
                @if entry.by_keyword { (t::linked_issue_by_text(locale, number)) }
            }
            td class="linked-issue-closes" {
                @if editable {
                    input type="checkbox" name="closes" value=(number) checked[entry.closes] aria-label=(t::linked_issue_closes_label(locale, number));
                } @else if entry.closes {
                    (t::linked_issue_yes(locale))
                } @else {
                    (t::linked_issue_no(locale))
                }
            }
            @if editable {
                td {
                    @if entry.linked {
                        button type="submit" class="small" form=(UNLINK_FORM) name="unlink" value=(number) aria-label=(t::unlink_issue_label(locale, number)) {
                            (t::unlink_issue_button(locale))
                        }
                    }
                }
            }
        }
    }
}

/// Read by hand for the same reason as
/// [`BulkForm`](crate::webui::repo::bulk::BulkForm): `closes` comes once per
/// ticked row.
#[derive(Default)]
struct LinksForm {
    repo_uid: String,
    number: u64,
    /// The rows of the page, and which of them were ticked when it was
    /// rendered.
    shown: BTreeSet<u64>,
    was: BTreeSet<u64>,
    closes: BTreeSet<u64>,
    /// Comma-separated issue numbers, each with or without `#`.
    link: String,
    unlink: Option<u64>,
    csrf: String,
}

impl LinksForm {
    fn parse(body: &[u8]) -> Self {
        let numbers = |csv: &str| csv.split(',').filter_map(|raw| raw.parse().ok()).collect();
        let mut form = Self::default();
        for (key, value) in form_urlencoded::parse(body) {
            match key.as_ref() {
                "repo_uid" => form.repo_uid = value.into_owned(),
                // 0 names no merge request.
                "number" => form.number = value.parse().unwrap_or_default(),
                "shown" => form.shown = numbers(&value),
                "was" => form.was = numbers(&value),
                "closes" => form.closes.extend(value.parse::<u64>().ok()),
                "link" => form.link = value.into_owned(),
                "unlink" => form.unlink = value.parse().ok(),
                "csrf" => form.csrf = value.into_owned(),
                _ => {}
            }
        }
        form
    }

    fn edit(&self, actor: String, locale: Locale) -> Result<EditMergeRequestIssuesRequest, AppError> {
        let mut add: Vec<LinkIssueDto> = self
            .shown
            .iter()
            .filter(|number| self.closes.contains(number) != self.was.contains(number))
            .map(|&number| LinkIssueDto {
                number,
                closes: Some(self.closes.contains(&number)),
            })
            .collect();
        for number in parse_issue_numbers(&self.link, locale)? {
            if !add.iter().any(|link| link.number == number) {
                add.push(LinkIssueDto { number, closes: None });
            }
        }
        Ok(EditMergeRequestIssuesRequest {
            actor,
            add,
            remove: self.unlink.into_iter().collect(),
            dry_run: false,
        })
    }
}

/// Same author-or-`Developer` bar as editing the merge request, and only until
/// it is merged.
pub(crate) async fn handler_linked_issues_post(
    State(ctx): State_,
    Path(repo): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let form = LinksForm::parse(&body);
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &repo, &form.repo_uid, locale).await?;
    let mr = require_manage_permission(&ctx, &me, &resolved, &name, form.number, locale).await?;
    let refused = mr_error(&headers, &name, form.number);
    mrs::require_links_editable(&mr, locale).map_err(&refused)?;
    let Some(tracker) = &ctx.tracker else {
        return Err(AppError::service_unavailable(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::tracker::tracker_not_configured(locale)
        )));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let page = repo_link(&name, "merge", "").number(form.number).to_string();
    let edit = form.edit(me.username, locale)?;
    if edit.add.is_empty() && edit.remove.is_empty() {
        return Ok(Redirect::to(&page).into_response());
    }
    tracker_client::edit_merge_request_issues(tracker, &resolved.uid, &viewer, form.number, &edit)
        .await
        .map_err(|e| {
            let invalid = e
                .downcast_ref::<tracker_client::TrackerRefusal>()
                .is_some_and(|refusal| refusal.status == StatusCode::BAD_REQUEST);
            if invalid {
                refused(e)
            } else {
                tracker_client::app_error(e)
            }
        })?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &edit.actor,
        "merge_request.issues",
        &format!("{name}!{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&page).into_response())
}
