//! The list's URL parameters: parsing them, building links that keep them and
//! turning them into what tracker is asked for.

use super::super::fields;
use crate::webui::{AppError, url_encode};
use gitquarry_core::auth::access;
use gitquarry_core::storage::entities::IssueChoice;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{
    AssigneeFilter, IssueQuery, IssueStatus, IssueValueFilter, IssueViewRequest, IssueViewSort, MAX_QUERY_BYTES,
    MAX_QUERY_TERMS, MilestoneFilter as QueryMilestone, MilestoneSummaryDto, QueryError, QueryErrorKind, QuerySort,
    StateFilter,
};
use std::collections::HashMap;

/// Issues on one page of the list.
pub(super) const PAGE_SIZE: usize = 25;

/// The filter value for "has none" on the label, assignee and milestone
/// filters, as on priority and kind.
pub(super) const NONE: &str = "none";

/// The list's order. Ties keep newest first.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IssueSort {
    Newest,
    Oldest,
    /// Latest `updated_at` first.
    Updated,
    /// The repo's priority order, first highest.
    Priority,
}

impl IssueSort {
    /// `None` for a value the list doesn't offer, which the caller refuses.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "" | "newest" => Some(Self::Newest),
            "oldest" => Some(Self::Oldest),
            "updated" => Some(Self::Updated),
            "priority" => Some(Self::Priority),
            _ => None,
        }
    }

    pub(super) fn param(self) -> &'static str {
        match self {
            Self::Newest => "newest",
            Self::Oldest => "oldest",
            Self::Updated => "updated",
            Self::Priority => "priority",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MilestoneFilter {
    /// Issues on no milestone.
    None,
    Number(u64),
}

/// The issue list's query: the free-form `q` (`gitquarry_wire::tracker::IssueQuery`
/// syntax) with the older `label`, `assignee`, `milestone`, `author` and
/// `status` parameters folded into it, so links made before `q` took the
/// syntax keep working.
#[derive(Clone)]
pub struct IssueListQuery {
    /// `"open"`/`"closed"`/`"all"`.
    pub(super) status: &'static str,
    pub(super) q: String,
    /// What `q` parsed to, without its `is:` (the tabs own the state).
    parsed: IssueQuery,
    /// `parsed` plus the older parameters; what narrows the list.
    pub(super) effective: IssueQuery,
    pub(super) q_error: Option<String>,
    pub(super) priority: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) label: Option<String>,
    pub(super) assignee: Option<String>,
    pub(super) milestone: Option<MilestoneFilter>,
    pub(super) author: Option<String>,
    pub(super) sort: IssueSort,
    /// The `sort` parameter alone, which links carry; `sort` also takes `q`'s.
    sort_param: IssueSort,
    pub(super) me: Option<String>,
    /// Only the issues with an open question put to the reader.
    pub(super) asked_me: bool,
    /// 1-based. A page past the last shows the last one.
    page: usize,
}

impl IssueListQuery {
    /// Reads the list's URL parameters. `me` is the logged-in username, which
    /// `assignee:me` resolves to. A malformed `q` is not an error here: it is
    /// kept, with a localized message, so the page can show it beside the
    /// input and the list is empty instead of unfiltered.
    pub(crate) fn from_params(
        params: &HashMap<String, String>,
        me: Option<&str>,
        locale: Locale,
    ) -> Result<Self, AppError> {
        let param = |key: &str| params.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
        let choice = |key: &str| -> Result<Option<String>, AppError> {
            let value = params.get(key).filter(|v| !v.is_empty());
            if let Some(id) = value.filter(|v| *v != NONE) {
                gitquarry_core::validate::validate_issue_choice_id(id).map_err(AppError::bad_request)?;
            }
            Ok(value.cloned())
        };
        let label = param("label");
        if let Some(name) = label {
            crate::validate::validate_label_name(name).map_err(AppError::bad_request)?;
        }
        let assignee = param("assignee");
        if let Some(name) = assignee.filter(|name| *name != NONE && *name != "me") {
            access::validate_username(name).map_err(AppError::bad_request)?;
        }
        let author = param("author");
        if let Some(name) = author {
            access::validate_username(name).map_err(AppError::bad_request)?;
        }
        let milestone = match param("milestone") {
            None => None,
            Some(NONE) => Some(MilestoneFilter::None),
            Some(raw) => Some(MilestoneFilter::Number(raw.parse().map_err(|_| {
                AppError::bad_request(anyhow::anyhow!("invalid milestone filter {raw:?}"))
            })?)),
        };
        let sort_raw = param("sort").unwrap_or("");
        let sort_param = IssueSort::parse(sort_raw)
            .ok_or_else(|| AppError::bad_request(anyhow::anyhow!("unknown task sort {sort_raw:?}")))?;
        let page = match param("page") {
            None => 1,
            Some(raw) => raw
                .parse()
                .ok()
                .filter(|page| *page >= 1)
                .ok_or_else(|| AppError::bad_request(anyhow::anyhow!("invalid page {raw:?}")))?,
        };

        let q = params.get("q").cloned().unwrap_or_default();
        let (mut parsed, mut q_error) = match q.parse::<IssueQuery>() {
            Ok(parsed) => (parsed, None),
            Err(error) => (IssueQuery::default(), Some(describe_error(&error, locale))),
        };
        let q_state = parsed.state.take();
        let status = match q_state {
            Some(StateFilter::Open) => "open",
            Some(StateFilter::Closed) => "closed",
            None => match params.get("status").map(String::as_str) {
                None | Some("open") => "open",
                Some("closed") => "closed",
                Some(_) => "all",
            },
        };

        let mut effective = parsed.clone();
        match label {
            Some(NONE) => effective.no_label = true,
            Some(name) if !effective.labels.iter().any(|l| l == name) => effective.labels.push(name.to_owned()),
            _ => {}
        }
        if effective.assignee.is_none() {
            effective.assignee = assignee.map(|name| match name {
                NONE => AssigneeFilter::None,
                "me" => AssigneeFilter::Me,
                name => AssigneeFilter::User(name.to_owned()),
            });
        }
        if effective.author.is_none() {
            effective.author = author.map(str::to_owned);
        }
        if effective.milestone.is_none() {
            effective.milestone = milestone.map(|m| match m {
                MilestoneFilter::None => QueryMilestone::None,
                MilestoneFilter::Number(number) => QueryMilestone::Named(number.to_string()),
            });
        }
        let sort = match effective.sort {
            None => sort_param,
            Some(QuerySort::CreatedDesc) => IssueSort::Newest,
            Some(QuerySort::CreatedAsc) => IssueSort::Oldest,
            Some(QuerySort::UpdatedDesc) => IssueSort::Updated,
            Some(QuerySort::CommentsDesc) => {
                q_error.get_or_insert_with(|| t::query_sort_unsupported(locale, "comments-desc"));
                sort_param
            }
        };
        let asked_me = param("asked") == Some("me");
        if q_error.is_none() && (asked_me || effective.assignee == Some(AssigneeFilter::Me)) && me.is_none() {
            q_error = Some(t::query_me_needs_login(locale));
        }

        Ok(Self {
            status,
            q,
            parsed,
            effective,
            q_error,
            priority: choice("priority")?,
            kind: choice("kind")?,
            label: label.map(str::to_owned),
            assignee: assignee.map(str::to_owned),
            milestone,
            author: author.map(str::to_owned),
            sort,
            sort_param,
            me: me.map(str::to_owned),
            asked_me,
            page,
        })
    }

    /// The list's URL with `status` and `page` replaced and every other
    /// parameter kept, so a tab or a page link doesn't drop the filters.
    pub(super) fn link(&self, repo_name: &str, status: &str, page: usize) -> String {
        let mut url = format!("/{}?view=issues&status={}", url_encode(repo_name), url_encode(status));
        let q = if self.q_error.is_some() {
            self.q.trim().to_owned()
        } else {
            self.parsed.to_string()
        };
        for (key, value) in [
            ("q", Some(q.as_str()).filter(|q| !q.is_empty())),
            ("priority", self.priority.as_deref()),
            ("kind", self.kind.as_deref()),
            ("label", self.label.as_deref()),
            ("assignee", self.assignee.as_deref()),
            ("author", self.author.as_deref()),
            ("asked", self.asked_me.then_some("me")),
        ] {
            if let Some(value) = value {
                url.push_str(&format!("&{key}={}", url_encode(value)));
            }
        }
        match self.milestone {
            Some(MilestoneFilter::None) => url.push_str("&milestone=none"),
            Some(MilestoneFilter::Number(number)) => url.push_str(&format!("&milestone={number}")),
            None => {}
        }
        if self.sort_param != IssueSort::Newest {
            url.push_str(&format!("&sort={}", self.sort_param.param()));
        }
        if page > 1 {
            url.push_str(&format!("&page={page}"));
        }
        url
    }

    /// Whether anything besides the status tab narrows the list.
    pub(super) fn filtered(&self) -> bool {
        self.q_error.is_some()
            || self.asked_me
            || self.effective != IssueQuery::default()
            || self.priority.is_some()
            || self.kind.is_some()
    }

    pub(super) fn narrowed(&self) -> bool {
        self.status != "open" || self.filtered()
    }

    /// This query with the assignee (and the older `assignee` parameter)
    /// replaced, for a link that toggles it.
    pub(super) fn with_assignee(&self, assignee: Option<AssigneeFilter>) -> Self {
        let mut other = self.clone();
        other.parsed.assignee = assignee;
        other.assignee = None;
        other
    }

    pub(super) fn with_asked_me(&self, asked_me: bool) -> Self {
        let mut other = self.clone();
        other.asked_me = asked_me;
        other
    }

    pub(super) fn with_author(&self, author: Option<String>) -> Self {
        let mut other = self.clone();
        other.parsed.author = author;
        other.author = None;
        other
    }

    /// This query ordered by `sort`, which also takes the place of a `sort:`
    /// term in `q`, for a column header's link.
    pub(super) fn with_sort(&self, sort: IssueSort) -> Self {
        let mut other = self.clone();
        other.parsed.sort = None;
        other.sort_param = sort;
        other
    }

    /// The effective filter as a query string, state included, for display.
    pub(super) fn active_filter(&self) -> String {
        let mut shown = self.effective.clone();
        shown.state = match self.status {
            "open" => Some(StateFilter::Open),
            "closed" => Some(StateFilter::Closed),
            _ => None,
        };
        if shown.sort.is_none() && self.sort != IssueSort::Newest {
            shown.sort = match self.sort {
                IssueSort::Oldest => Some(QuerySort::CreatedAsc),
                IssueSort::Updated => Some(QuerySort::UpdatedDesc),
                IssueSort::Newest | IssueSort::Priority => None,
            };
        }
        shown.to_string()
    }

    /// What tracker is asked for. `milestones` turns a milestone named by
    /// title into numbers; `priorities` is the repo's order, highest first.
    pub(super) fn request(&self, milestones: &[MilestoneSummaryDto], priorities: &[IssueChoice]) -> IssueViewRequest {
        let q = &self.effective;
        let mut matches_nothing = self.q_error.is_some();
        let assignee = match &q.assignee {
            None => None,
            Some(AssigneeFilter::None) => Some(IssueValueFilter::Unset),
            Some(AssigneeFilter::User(name)) => Some(IssueValueFilter::Is(name.clone())),
            Some(AssigneeFilter::Me) => {
                matches_nothing |= self.me.is_none();
                self.me.clone().map(IssueValueFilter::Is)
            }
        };
        let milestone = q.milestone.as_ref().map(|filter| match filter {
            QueryMilestone::None => IssueValueFilter::Unset,
            QueryMilestone::Named(name) => IssueValueFilter::Is(
                name.parse()
                    .ok()
                    .into_iter()
                    .chain(milestones.iter().filter(|m| m.title == *name).map(|m| m.number))
                    .collect(),
            ),
        });
        let choice = |value: &Option<String>| {
            value.as_ref().map(|id| match id.as_str() {
                fields::NONE => IssueValueFilter::Unset,
                _ => IssueValueFilter::Is(id.clone()),
            })
        };
        IssueViewRequest {
            status: match self.status {
                "open" => Some(IssueStatus::Open),
                "closed" => Some(IssueStatus::Closed),
                _ => None,
            },
            matches_nothing,
            labels: q.labels.clone(),
            no_label: q.no_label,
            assignee,
            milestone,
            author: q.author.clone(),
            numbers: None,
            confidential: q.confidential,
            priority: choice(&self.priority),
            kind: choice(&self.kind),
            text: q.text.clone(),
            sort: match self.sort {
                IssueSort::Newest => IssueViewSort::Newest,
                IssueSort::Oldest => IssueViewSort::Oldest,
                IssueSort::Updated => IssueViewSort::Updated,
                IssueSort::Priority => IssueViewSort::Priority(priorities.iter().map(|c| c.id.clone()).collect()),
            },
            page: self.page,
            page_size: PAGE_SIZE,
            offset: None,
        }
    }
}

fn describe_error(error: &QueryError, locale: Locale) -> String {
    let detail = match &error.kind {
        QueryErrorKind::TooLong => t::query_too_long(locale, MAX_QUERY_BYTES),
        QueryErrorKind::TooManyTerms => t::query_too_many_terms(locale, MAX_QUERY_TERMS),
        QueryErrorKind::UnterminatedQuote => t::query_unterminated_quote(locale),
        QueryErrorKind::BadEscape => t::query_bad_escape(locale),
        QueryErrorKind::UnexpectedQuote => t::query_unexpected_quote(locale),
        QueryErrorKind::ExpectedSpace => t::query_expected_space(locale),
        QueryErrorKind::UnknownKey(key) => t::query_unknown_key(locale, key),
        QueryErrorKind::EmptyValue => t::query_empty_value(locale),
        QueryErrorKind::BadValue { key, value } => t::query_bad_value(locale, key, value),
        QueryErrorKind::DuplicateKey(key) => t::query_duplicate_key(locale, key),
        QueryErrorKind::Conflict(why) => t::query_conflict(locale, why),
        // `QueryErrorKind` may grow; its own wording beats hiding the fault.
        _ => return t::query_invalid(locale, &error.to_string()),
    };
    t::query_invalid(locale, &t::query_at_byte(locale, error.position, &detail))
}
