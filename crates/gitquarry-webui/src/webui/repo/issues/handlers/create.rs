//! `POST /_issues`: files an issue with everything the new-issue form holds,
//! in one write.

use super::relations::parse_issue_number;
use super::{require_manage_permission, resolve_target, tracker_unavailable};
use crate::auth::web::login;
use crate::validate;
use crate::webui::repo::issues::{NewIssueDraft, NewIssuePage, open_milestones, render_new_issue_form};
use crate::webui::{
    AppError, State_, effective_locale, flash, layout_for_viewer, repo_link, require_csrf, require_login,
    tracker_client, url_encode,
};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::User;
use gitquarry_core::validate::normalize_newlines;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::CreateIssueRequest;

/// Read by hand from the raw body: the label boxes send one `label` each,
/// which axum's `Form` can't collect into a `Vec`.
#[derive(Default)]
struct NewIssueForm {
    repo: String,
    title: String,
    body: String,
    /// Empty is "none"; any other id is checked by tracker against the
    /// repo's effective list.
    priority: String,
    kind: String,
    /// Comma-separated usernames.
    assignees: String,
    assign_me: bool,
    labels: Vec<String>,
    milestone: String,
    estimate: String,
    parent: String,
    /// "Create and add another" was the button pressed.
    another: bool,
    csrf: String,
}

impl NewIssueForm {
    fn parse(body: &[u8]) -> Self {
        let mut form = Self::default();
        for (key, value) in form_urlencoded::parse(body) {
            let value = value.into_owned();
            match key.as_ref() {
                "repo" => form.repo = value,
                "title" => form.title = value,
                "body" => form.body = normalize_newlines(&value).into_owned(),
                "priority" => form.priority = value,
                "kind" => form.kind = value,
                "assignees" => form.assignees = value,
                "assign_me" => form.assign_me = true,
                "label" => form.labels.push(value),
                "milestone" => form.milestone = value,
                "estimate" => form.estimate = value,
                "parent" => form.parent = value,
                "another" => form.another = true,
                "csrf" => form.csrf = value,
                _ => {}
            }
        }
        form
    }

    fn draft(&self) -> NewIssueDraft<'_> {
        NewIssueDraft {
            title: &self.title,
            body: &self.body,
            priority: super::super::fields::submitted(&self.priority),
            kind: super::super::fields::submitted(&self.kind),
            assignees: &self.assignees,
            assign_me: self.assign_me,
            labels: &self.labels,
            milestone: self.milestone.trim().parse().ok(),
            estimate: &self.estimate,
            parent: &self.parent,
        }
    }

    /// The request the form asks for, checked for shape only; the repo's own
    /// vocabularies are tracker's to refuse.
    fn request(&self, me: &str, locale: Locale) -> Result<CreateIssueRequest, AppError> {
        let bad = AppError::bad_request;
        let filled = |raw: &str| Some(raw.trim().to_string()).filter(|v| !v.is_empty());
        let mut assignees: Vec<String> = self.assignees.split(',').filter_map(filled).collect();
        for name in &assignees {
            gitquarry_core::auth::access::validate_username(name).map_err(bad)?;
        }
        if self.assign_me && !assignees.iter().any(|name| name == me) {
            assignees.push(me.to_string());
        }
        for name in &self.labels {
            validate::validate_label_name(name).map_err(bad)?;
        }
        let milestone = filled(&self.milestone)
            .map(|raw| {
                raw.parse()
                    .map_err(|_| bad(anyhow::anyhow!("invalid milestone number {raw:?}")))
            })
            .transpose()?;
        let estimate = filled(&self.estimate)
            .map(|raw| {
                raw.parse()
                    .map_err(|_| bad(anyhow::anyhow!("{}", t::estimate_not_a_number(locale, &raw))))
            })
            .transpose()?;
        let parent = filled(&self.parent)
            .map(|raw| parse_issue_number(&raw, locale))
            .transpose()?;
        Ok(CreateIssueRequest {
            title: self.title.clone(),
            body: self.body.clone(),
            actor: me.to_string(),
            priority: super::super::fields::submitted(&self.priority).map(str::to_string),
            kind: super::super::fields::submitted(&self.kind).map(str::to_string),
            parent,
            labels: self.labels.clone(),
            assignees,
            milestone,
            estimate,
        })
    }
}

/// Anyone who can see the repo may file an issue and, as its author, set any
/// of its fields; filing it under a parent also needs the right to edit that
/// one, as the subtask forms do.
pub(crate) async fn handler_create_post(
    State(ctx): State_,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let form = NewIssueForm::parse(&body);
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let request = match form.request(&me.username, locale) {
        Ok(request) => check_parent(&ctx, &me, &resolved, &name, request.parent, locale)
            .await
            .map(|()| request),
        Err(e) => Err(e),
    };
    let request = match request {
        Ok(request) => request,
        // What was typed stays on screen; a refusal to touch the parent doesn't.
        Err(e) if e.is_bad_request() || e.is_not_found() => {
            let reason = e.cause().to_string();
            return refused_page(&ctx, &headers, &resolved, &name, &form, &reason, locale).await;
        }
        Err(e) => return Err(e),
    };
    let issue = match tracker_client::create_issue(tracker, &resolved.uid, &request).await {
        Ok(issue) => issue,
        Err(e) if !e.is::<tracker_client::TrackerRefusal>() => return Err(AppError::from(e)),
        Err(e) => return refused_page(&ctx, &headers, &resolved, &name, &form, &e.to_string(), locale).await,
    };

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &request.actor,
        "issue.create",
        &format!("{name}#{}", issue.number),
        request.parent.map(|parent| format!("parent #{parent}")),
    )
    .await;

    if !form.another {
        return Ok(Redirect::to(&repo_link(&name, "issue", "").number(issue.number).to_string()).into_response());
    }
    let mut next = format!("/{}?view=new_issue", url_encode(&name));
    let kept = [
        ("kind", request.kind.clone()),
        ("parent", request.parent.map(|n| n.to_string())),
        ("milestone", request.milestone.map(|n| n.to_string())),
    ];
    for (key, value) in kept {
        if let Some(value) = value {
            next.push_str(&format!("&{key}={}", url_encode(&value)));
        }
    }
    Ok(flash::redirect(
        &headers,
        &next,
        true,
        &t::issue_created_notice(locale, issue.number),
    ))
}

async fn check_parent(
    ctx: &AppContext,
    me: &User,
    resolved: &ResolvedRepo,
    name: &str,
    parent: Option<u64>,
    locale: Locale,
) -> Result<(), AppError> {
    match parent {
        Some(parent) => require_manage_permission(ctx, me, resolved, name, parent, locale).await,
        None => Ok(()),
    }
}

/// The form again, holding what was sent, under the reason it was refused.
async fn refused_page(
    ctx: &AppContext,
    headers: &HeaderMap,
    resolved: &ResolvedRepo,
    name: &str,
    form: &NewIssueForm,
    reason: &str,
    locale: Locale,
) -> Result<Response, AppError> {
    let topnav = login::topnav(ctx, headers).await;
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let (milestones, unreadable_milestones) = open_milestones(ctx, resolved).await?;
    let page = NewIssuePage {
        repo_name: name,
        templates: &Default::default(),
        draft: form.draft(),
        config: &config,
        milestones: &milestones,
        unreadable_milestones,
        logged_in: true,
        error: Some(reason),
    };
    let body = render_new_issue_form(&page, headers, locale).into_string();
    Ok(Html(layout_for_viewer(ctx, headers, "new issue", "", &body, &topnav, locale).await).into_response())
}
