//! `/_issues/bulk`: one action applied to every issue selected on the list.

use super::{resolve_target, tracker_unavailable};
use crate::validate;
use crate::webui::repo::bulk::BulkForm;
use crate::webui::{AppError, State_, effective_locale, require_csrf, require_login, tracker_client, url_encode};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use futures::stream::{self, StreamExt};
use gitquarry_core::app::{AppContext, TrackerLink};
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{IssueChangeRequest, IssueFieldChange, Viewer};
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;

/// `Err` if `me` isn't `Developer`+ on `repo_name` — unlike
/// [`require_manage_permission`], no per-issue author exemption: a bulk
/// selection can span issues filed by different people, so this checks the
/// one thing that's true (or not) for the whole batch at once, same
/// `Developer`+ bar `render_issues_list`'s own checkbox column is gated on.
async fn require_developer_permission(
    ctx: &AppContext,
    me: &User,
    repo_name: &str,
    locale: Locale,
) -> Result<(), AppError> {
    let perm =
        gitquarry_core::auth::access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, me, repo_name)
            .await?;
    if perm < Some(Permission::Developer) {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::write_permission_required(locale)
        )));
    }
    Ok(())
}

/// Issues one bulk post changes at a time; the rest of the selection (at
/// most `MAX_BULK_ITEMS`) waits its turn rather than all hitting tracker at
/// once.
const BULK_CONCURRENCY: usize = 8;

/// What a bulk post asks for, checked before any issue is touched.
enum BulkAction {
    Close,
    Reopen,
    Change(IssueChangeRequest),
}

impl BulkAction {
    /// Reads the action's own fields (`label`, `assignee`, `milestone`,
    /// `priority`, `kind`)
    /// from the raw body, which [`BulkForm`] leaves alone since only this
    /// list has them.
    fn parse(action: &str, body: &[u8], actor: &str, locale: Locale) -> Result<Self, AppError> {
        let field = |key: &str| {
            form_urlencoded::parse(body)
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default()
        };
        let bad = |e: anyhow::Error| AppError::bad_request(e);
        let label = || -> Result<String, AppError> {
            let name = field("label");
            if name.is_empty() {
                return Err(bad(anyhow::anyhow!("{}", t::bulk_label_required(locale))));
            }
            validate::validate_label_name(&name).map_err(bad)?;
            Ok(name)
        };
        let change = |change| {
            Self::Change(IssueChangeRequest {
                actor: actor.to_string(),
                change,
                confirmed_version: None,
            })
        };
        // Whether the repo has such an entry, and fits it, is tracker's to say.
        let choice = |key: &str| -> Result<Option<String>, AppError> {
            let id = Some(field(key)).filter(|id| !id.is_empty());
            if let Some(id) = &id {
                gitquarry_core::validate::validate_issue_choice_id(id).map_err(bad)?;
            }
            Ok(id)
        };
        Ok(match action {
            "close" => Self::Close,
            "reopen" => Self::Reopen,
            "add_label" => change(IssueFieldChange::AddLabel(label()?)),
            "remove_label" => change(IssueFieldChange::RemoveLabel(label()?)),
            "set_assignee" => {
                let username = Some(field("assignee")).filter(|name| !name.is_empty());
                if let Some(name) = &username {
                    gitquarry_core::auth::access::validate_username(name).map_err(bad)?;
                }
                change(IssueFieldChange::SetAssignee(username))
            }
            "set_milestone" => {
                let raw = field("milestone");
                let milestone = if raw.is_empty() {
                    None
                } else {
                    Some(
                        raw.parse()
                            .map_err(|_| bad(anyhow::anyhow!("invalid milestone number {raw:?}")))?,
                    )
                };
                change(IssueFieldChange::SetMilestone(milestone))
            }
            "set_priority" => change(IssueFieldChange::SetPriority(choice("priority")?)),
            "set_kind" => change(IssueFieldChange::SetKind(choice("kind")?)),
            other => {
                return Err(bad(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::unknown_action(locale, other)
                )));
            }
        })
    }

    /// What the audit entry records besides the counts.
    fn detail(&self) -> String {
        let Self::Change(request) = self else {
            return String::new();
        };
        match &request.change {
            IssueFieldChange::AddLabel(name) | IssueFieldChange::RemoveLabel(name) => format!(", label {name}"),
            IssueFieldChange::SetAssignee(name) => format!(", assignee {}", name.as_deref().unwrap_or("none")),
            IssueFieldChange::SetMilestone(number) => {
                format!(
                    ", milestone {}",
                    number.map_or_else(|| "none".to_string(), |n| n.to_string())
                )
            }
            IssueFieldChange::SetPriority(id) => format!(", priority {}", id.as_deref().unwrap_or("none")),
            IssueFieldChange::SetKind(id) => format!(", kind {}", id.as_deref().unwrap_or("none")),
            _ => String::new(),
        }
    }
}

/// `Err` holds the reason shown for this issue: tracker's own refusal, a
/// lost race, or a generic sentence for a failure whose text stays in the
/// log.
async fn apply(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    action: &BulkAction,
    actor: &str,
    locale: Locale,
) -> Result<(), String> {
    let result = match action {
        BulkAction::Close => tracker_client::close_issue(tracker, uid, viewer, number, actor).await,
        BulkAction::Reopen => tracker_client::reopen_issue(tracker, uid, viewer, number, actor).await,
        BulkAction::Change(change) => tracker_client::change_issue(tracker, uid, viewer, number, change).await,
    };
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(gitquarry_i18n::shared::cas_conflict(locale)),
        Err(e) => match e.downcast_ref::<tracker_client::TrackerRefusal>() {
            Some(rejected) => Err(rejected.to_string()),
            None => {
                tracing::warn!(target: "gitquarry_webui::repo::issues", issue = number, error = %without_contents(&e), "bulk action on an issue failed");
                Err(gitquarry_i18n::shared::internal_error(locale))
            }
        },
    }
}

/// Best-effort per issue: one refused or failed issue doesn't stop the rest,
/// since most of a large selection succeeding is more useful than an
/// all-or-nothing pass over unrelated issues. The list it redirects back to
/// says how many changed and, for each one that didn't, its number and why.
/// Every issue goes through tracker's own checks (a closed milestone, an
/// unknown label or user), so a refusal there fails only that issue.
pub(crate) async fn handler_bulk_post(
    State(ctx): State_,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let form = BulkForm::parse(&body);
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    form.require_within_cap()?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let action = BulkAction::parse(&form.action, &body, &me.username, locale)?;

    let numbers: BTreeSet<u64> = form.numbers.iter().copied().collect();
    let mut outcomes: Vec<(u64, Result<(), String>)> = stream::iter(numbers)
        .map(|number| {
            let action = &action;
            let (uid, viewer) = (&resolved.uid, &viewer);
            let actor = me.username.clone();
            async move {
                (
                    number,
                    apply(tracker, uid, viewer, number, action, &actor, locale).await,
                )
            }
        })
        .buffer_unordered(BULK_CONCURRENCY)
        .collect()
        .await;
    outcomes.sort_unstable_by_key(|(number, _)| *number);
    let total = outcomes.len();
    let failures: Vec<String> = outcomes
        .iter()
        .filter_map(|(number, outcome)| outcome.as_ref().err().map(|reason| format!("#{number} ({reason})")))
        .collect();
    let changed = total - failures.len();

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        &format!("issue.bulk_{}", form.action),
        &name,
        Some(format!("{changed}/{total} issue(s){}", action.detail())),
    )
    .await;
    let back = format!("/{}?view=issues", url_encode(&name));
    Ok(if failures.is_empty() {
        crate::webui::flash::redirect(&headers, &back, true, &t::bulk_applied(locale, changed, total))
    } else {
        let message = t::bulk_partly_applied(locale, changed, total, &failures.join(", "));
        crate::webui::flash::redirect(&headers, &back, false, &message)
    })
}
