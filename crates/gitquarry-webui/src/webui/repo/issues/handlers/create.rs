//! `POST /_issues`: files an issue with everything the new-issue form holds,
//! in one write.

use super::relations::parse_issue_number;
use super::{require_manage_permission, resolve_target, tracker_unavailable};
use crate::auth::web::login;
use crate::validate;
use crate::webui::repo::board::{place_card, require_column};
use crate::webui::repo::issues::{NewIssueDraft, NewIssuePage, open_milestones, render_new_issue_form};
use crate::webui::{
    AppError, State_, effective_locale, flash, layout_for_viewer, repo_link, require_csrf, require_login,
    tracker_client, url_encode,
};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Json, Redirect, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::User;
use gitquarry_core::validate::normalize_newlines;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{CardRefDto, CreateIssueRequest, IssueSummary};
use gitquarry_wire::without_contents;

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
    confidential: bool,
    /// As [`NewIssueDraft::confidential_parent`].
    confidential_parent: Option<u64>,
    /// "Create and add another" was the button pressed.
    another: bool,
    /// The board column to file into, and its name when the form was opened.
    column: String,
    column_name: String,
    /// Sent by `task-dialog.js`, which takes the outcome as JSON.
    dialog: bool,
    /// "Open full editor": show the new-issue page holding this, file nothing.
    editor: bool,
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
                "confidential" => form.confidential = true,
                "confidential_parent" => form.confidential_parent = value.parse().ok(),
                "another" => form.another = true,
                "column" => form.column = value,
                "column_name" => form.column_name = value,
                "dialog" => form.dialog = true,
                "editor" => form.editor = true,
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
            column: self
                .column_index()
                .ok()
                .flatten()
                .map(|index| (index, self.column_name.as_str())),
            confidential: self.confidential,
            confidential_parent: self.confidential_parent,
        }
    }

    fn column_index(&self) -> Result<Option<usize>, AppError> {
        Some(self.column.as_str())
            .filter(|raw| !raw.is_empty())
            .map(|raw| {
                raw.parse()
                    .map_err(|_| AppError::bad_request(anyhow::anyhow!("invalid column {raw:?}")))
            })
            .transpose()
    }

    /// The request the form asks for, checked for shape only; the repo's own
    /// vocabularies are tracker's to refuse.
    fn request(&self, me: &User, locale: Locale) -> Result<CreateIssueRequest, AppError> {
        let bad = AppError::bad_request;
        let filled = |raw: &str| Some(raw.trim().to_string()).filter(|v| !v.is_empty());
        let mut assignees: Vec<String> = self.assignees.split(',').filter_map(filled).collect();
        for name in &assignees {
            gitquarry_core::auth::access::validate_username(name).map_err(bad)?;
        }
        if self.assign_me && !assignees.contains(&me.username) {
            assignees.push(me.username.clone());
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
            actor: me.username.clone(),
            actor_uid: Some(me.uid.clone()),
            priority: super::super::fields::submitted(&self.priority).map(str::to_string),
            kind: super::super::fields::submitted(&self.kind).map(str::to_string),
            parent,
            labels: self.labels.clone(),
            assignees,
            milestone,
            estimate,
            confidential: self.confidential,
        })
    }
}

/// Anyone who can see the repo may file an issue and, as its author, set any
/// of its fields; filing it under a parent also needs the right to edit that
/// one, as the subtask forms do, and filing it into a board column the right to
/// edit the board.
pub(crate) async fn handler_create_post(
    State(ctx): State_,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let mut form = NewIssueForm::parse(&body);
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
    let sender = Sender {
        ctx: &ctx,
        headers: &headers,
        resolved: &resolved,
        me: &me,
        name: &name,
        locale,
    };

    let column = match form.column_index() {
        Ok(Some(index)) => require_column(&ctx, &resolved, &name, &me, index, Some(&form.column_name), locale)
            .await
            .map(|column| Some((index, column))),
        other => other.map(|_| None),
    };
    if form.editor {
        // A column that can no longer be filed into is dropped with its reason,
        // so that the text still reaches the editor.
        return match column {
            Ok(_) => sender.form_page(form.draft(), None).await,
            Err(e) if e.is_bad_request() || e.is_not_found() => {
                let draft = NewIssueDraft {
                    column: None,
                    ..form.draft()
                };
                sender.form_page(draft, Some(&e.cause().to_string())).await
            }
            Err(e) => Err(e),
        };
    }

    let checked = match column.and_then(|column| Ok((column, form.request(&me, locale)?))) {
        Ok((column, request)) => check_parent(&ctx, &me, &resolved, &name, request.parent, locale)
            .await
            .map(|parent| (column, request, parent)),
        Err(e) => Err(e),
    };
    let (column, request, parent) = match checked {
        Ok(checked) => checked,
        // What was typed stays on screen; a refusal to touch the parent or the
        // board doesn't.
        Err(e) if e.is_bad_request() || e.is_not_found() => {
            return sender.refused(&form, &e.cause().to_string()).await;
        }
        Err(e) => return Err(e),
    };
    // A parent typed by hand, or marked since the form was opened: nobody has
    // been told yet that this one would show what is filed under a hidden one.
    if let Some(parent) = parent.filter(|parent| parent.confidential)
        && !form.confidential
        && form.confidential_parent != Some(parent.number)
    {
        form.confidential = true;
        form.confidential_parent = Some(parent.number);
        let notice = t::confidential_parent_notice(locale, parent.number);
        return sender.refused(&form, &notice).await;
    }
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let send = || tracker_client::create_issue(tracker, &resolved.uid, &viewer, &request);
    let issue = match tracker_client::admitting_confidential(&ctx, send).await {
        Ok(issue) => issue,
        Err(e) if !e.is::<tracker_client::TrackerRefusal>() => return Err(AppError::from(e)),
        Err(e) => {
            // Only what tracker wrote for the reader, in the page as in the dialog.
            let refusal = tracker_client::app_error(e);
            if form.dialog {
                return Err(refusal);
            }
            return sender.refused(&form, &refusal.client_reason(locale)).await;
        }
    };

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &request.actor,
        "issue.create",
        &format!("{name}#{}", issue.number),
        created_detail(&request),
    )
    .await;

    // The task exists from here on: a card that can't be placed is reported
    // beside the success, never as a failure that invites filing it again.
    let mut warning = None;
    if let Some((index, column_name)) = &column {
        let card = CardRefDto::Issue(issue.number);
        if let Err(e) = place_card(&ctx, &resolved, &name, &me, *index, card, locale).await {
            tracing::warn!(
                target: "gitquarry_webui::repo::issues",
                repo = %resolved.uid,
                issue = issue.number,
                error = %without_contents(e.cause()),
                "a new task couldn't be placed on the board"
            );
            let reason = e.client_reason(locale);
            warning = Some(t::task_not_placed(locale, issue.number, column_name, &reason));
        }
    }
    let notice = t::issue_created_notice(locale, issue.number);

    if form.dialog {
        return Ok(Json(serde_json::json!({ "message": notice, "warning": warning })).into_response());
    }
    let next = if form.another {
        let mut next = format!("/{}?view=new_issue", url_encode(&name));
        let kept = [
            ("kind", request.kind.clone()),
            ("parent", request.parent.map(|n| n.to_string())),
            ("milestone", request.milestone.map(|n| n.to_string())),
            ("confidential", request.confidential.then(|| "1".to_string())),
            ("column", column.as_ref().map(|(index, _)| index.to_string())),
        ];
        for (key, value) in kept {
            if let Some(value) = value {
                next.push_str(&format!("&{key}={}", url_encode(&value)));
            }
        }
        next
    } else if column.is_some() {
        repo_link(&name, "board", "").to_string()
    } else {
        return Ok(Redirect::to(&repo_link(&name, "issue", "").number(issue.number).to_string()).into_response());
    };
    Ok(match warning {
        Some(warning) => flash::redirect(&headers, &next, false, &warning),
        None => flash::redirect(&headers, &next, true, &notice),
    })
}

/// What the audit entry of an issue filed with `request` records besides its
/// number.
pub(super) fn created_detail(request: &CreateIssueRequest) -> Option<String> {
    let parent = request.parent.map(|parent| format!("parent #{parent}"));
    match (parent, request.confidential) {
        (parent, false) => parent,
        (None, true) => Some("confidential".to_string()),
        (Some(parent), true) => Some(format!("{parent}, confidential")),
    }
}

/// The parent, once `me` is known to be allowed to file under it.
async fn check_parent(
    ctx: &AppContext,
    me: &User,
    resolved: &ResolvedRepo,
    name: &str,
    parent: Option<u64>,
    locale: Locale,
) -> Result<Option<IssueSummary>, AppError> {
    match parent {
        Some(parent) => require_manage_permission(ctx, me, resolved, name, parent, locale)
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// Who sent the form, and about which repo: what answering with a page takes.
struct Sender<'a> {
    ctx: &'a AppContext,
    headers: &'a HeaderMap,
    resolved: &'a ResolvedRepo,
    me: &'a User,
    name: &'a str,
    locale: Locale,
}

impl Sender<'_> {
    /// The reason the form was refused: as an error for the dialog, which still
    /// holds what was typed, and otherwise above the form filled in again.
    async fn refused(&self, form: &NewIssueForm, reason: &str) -> Result<Response, AppError> {
        if form.dialog {
            return Err(AppError::bad_request(anyhow::anyhow!("{reason}")));
        }
        self.form_page(form.draft(), Some(reason)).await
    }

    /// The new-issue page holding `draft`, under `error` if there is one.
    async fn form_page(&self, draft: NewIssueDraft<'_>, error: Option<&str>) -> Result<Response, AppError> {
        let Sender {
            ctx,
            headers,
            resolved,
            me,
            name,
            locale,
        } = *self;
        let topnav = login::topnav(ctx, headers).await;
        let (config, _etag) = resolved.remote.get_repo_config().await?;
        let (milestones, unreadable_milestones) =
            open_milestones(ctx, resolved, &tracker_client::viewer_for(ctx, me, resolved).await?).await?;
        let page = NewIssuePage {
            repo_name: name,
            templates: &Default::default(),
            draft,
            config: &config,
            milestones: &milestones,
            unreadable_milestones,
            logged_in: true,
            error,
        };
        let body = render_new_issue_form(&page, headers, locale).into_string();
        Ok(Html(layout_for_viewer(ctx, headers, "new issue", "", &body, &topnav, locale).await).into_response())
    }
}
