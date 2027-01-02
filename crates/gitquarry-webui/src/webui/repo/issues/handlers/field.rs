//! `/_issues/field`: the sidebar pickers on an issue page, each saving one
//! field through tracker's single-field change (one read and one CAS write,
//! no other field touched).

use super::{require_manage_permission, resolve_target, tracker_unavailable};
use crate::validate;
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_i18n::web::repo::time as time_t;
use gitquarry_wire::tracker::{IssueChangeRequest, IssueFieldChange, MAX_ISSUE_TIME_ESTIMATE, parse_duration};

/// Read by hand from the raw body: the label picker sends one `label` per
/// checked box, which axum's `Form` can't collect into a `Vec`.
#[derive(Default)]
struct FieldForm {
    repo: String,
    number: Option<u64>,
    field: String,
    labels: Vec<String>,
    value: std::collections::HashMap<String, String>,
    csrf: String,
}

impl FieldForm {
    fn parse(body: &[u8]) -> Self {
        let mut form = Self::default();
        for (key, value) in form_urlencoded::parse(body) {
            match key.as_ref() {
                "repo" => form.repo = value.into_owned(),
                "number" => form.number = value.parse().ok(),
                "field" => form.field = value.into_owned(),
                "csrf" => form.csrf = value.into_owned(),
                "label" => form.labels.push(value.trim().to_string()),
                _ => {
                    form.value.insert(key.into_owned(), value.trim().to_string());
                }
            }
        }
        form
    }

    fn scalar(&self, key: &str) -> Option<&str> {
        self.value.get(key).map(String::as_str).filter(|v| !v.is_empty())
    }

    /// The change the form asks for, checked for shape only; the repo's own
    /// vocabularies (labels, users, priorities, milestones) are tracker's to
    /// refuse.
    fn change(&self, locale: Locale) -> Result<IssueFieldChange, AppError> {
        let bad = AppError::bad_request;
        Ok(match self.field.as_str() {
            "labels" => {
                self.labels
                    .iter()
                    .filter(|name| !name.is_empty())
                    .try_for_each(|name| validate::validate_label_name(name).map_err(AppError::bad_request))?;
                IssueFieldChange::SetLabels(self.labels.iter().filter(|n| !n.is_empty()).cloned().collect())
            }
            "assignees" => {
                let usernames: Vec<String> = self
                    .value
                    .get("assignees")
                    .map(String::as_str)
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .collect();
                for name in &usernames {
                    gitquarry_core::auth::access::validate_username(name).map_err(bad)?;
                }
                IssueFieldChange::SetAssignees(usernames)
            }
            "milestone" => IssueFieldChange::SetMilestone(match self.scalar("milestone") {
                None => None,
                Some(raw) => Some(
                    raw.parse()
                        .map_err(|_| bad(anyhow::anyhow!("invalid milestone number {raw:?}")))?,
                ),
            }),
            "priority" => IssueFieldChange::SetPriority(self.scalar("priority").map(str::to_string)),
            "kind" => IssueFieldChange::SetKind(self.scalar("kind").map(str::to_string)),
            "estimate" => IssueFieldChange::SetEstimate(match self.scalar("estimate") {
                None => None,
                Some(raw) => Some(
                    raw.parse()
                        .map_err(|_| bad(anyhow::anyhow!("{}", t::estimate_not_a_number(locale, raw))))?,
                ),
            }),
            "time_estimate" => IssueFieldChange::SetTimeEstimate(match self.scalar("time_estimate") {
                None => None,
                Some(raw) => Some(time_estimate(raw, locale)?),
            }),
            other => {
                return Err(bad(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::unknown_action(locale, other)
                )));
            }
        })
    }
}

/// The minutes of a typed time estimate, held to what the tracker takes so that
/// the refusal is in the reader's language.
fn time_estimate(raw: &str, locale: Locale) -> Result<u32, AppError> {
    let refused = |message: String| AppError::bad_request(anyhow::anyhow!("{message}"));
    let minutes = parse_duration(raw).ok_or_else(|| refused(time_t::bad_duration(locale, raw)))?;
    if !(1..=MAX_ISSUE_TIME_ESTIMATE).contains(&minutes) {
        let max = t::duration(u64::from(MAX_ISSUE_TIME_ESTIMATE));
        return Err(refused(time_t::estimate_out_of_range(locale, &max)));
    }
    Ok(minutes)
}

/// Same author-or-`Developer` bar as editing the issue as a whole.
pub(crate) async fn handler_field_post(
    State(ctx): State_,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let form = FieldForm::parse(&body);
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    let Some(number) = form.number else {
        return Err(AppError::bad_request(anyhow::anyhow!("missing task number")));
    };
    require_manage_permission(&ctx, &me, &resolved, &name, number, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let change = IssueChangeRequest {
        actor: me.username.clone(),
        change: form.change(locale)?,
        confirmed_version: None,
    };

    // A first time estimate raises the bucket's reader floor; any other field never asks for it.
    let send = || tracker_client::change_issue(tracker, &resolved.uid, &viewer, number, &change);
    let ok = tracker_client::admitting_confidential(&ctx, send)
        .await
        .map_err(tracker_client::app_error)?;
    if !ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::cas_conflict(locale)
        )));
    }

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "issue.edit",
        &format!("{name}#{number}"),
        Some(form.field),
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "issue", "").number(number).to_string()).into_response())
}
