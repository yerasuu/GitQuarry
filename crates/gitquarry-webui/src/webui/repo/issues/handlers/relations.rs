//! `/_issues/relations/{add,remove}`: one link of an issue at a time.
//!
//! The tracker only replaces the parent and both dependency lists as a whole,
//! without a version, so the change is applied to what is read here; a save
//! landing between the two is overwritten.

use super::{is_developer, refused, require_manage_permission, resolve_target, tracker_unavailable};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::AppContext;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{
    EditIssueRelationsRequest, EditRelatedIssuesRequest, IssueRefDto, IssueRelationsDto, IssueSummary,
};

/// What the other issue of a link is to the one whose page shows it.
#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::webui::repo::issues) enum LinkKind {
    BlockedBy,
    Blocks,
    Related,
    Parent,
}

impl LinkKind {
    /// The order the add form offers them in.
    pub(in crate::webui::repo::issues) const ALL: [Self; 4] =
        [Self::BlockedBy, Self::Blocks, Self::Related, Self::Parent];

    /// What the forms submit it as.
    pub(in crate::webui::repo::issues) fn value(self) -> &'static str {
        match self {
            Self::BlockedBy => "blocked_by",
            Self::Blocks => "blocks",
            Self::Related => "related",
            Self::Parent => "parent",
        }
    }

    pub(in crate::webui::repo::issues) fn label(self, locale: Locale) -> String {
        match self {
            Self::BlockedBy => t::blocked_by_label(locale),
            Self::Blocks => t::blocks_label(locale),
            Self::Related => t::related_label(locale),
            Self::Parent => t::parent_label(locale),
        }
    }

    /// The issues `issue` is linked to this way, each with its details when
    /// the tracker could read it. A dependency the issue itself stores is
    /// kept while some issues are unreadable: leaving it out of a save would
    /// unlink it.
    pub(in crate::webui::repo::issues) fn linked<'a>(
        self,
        issue: &IssueSummary,
        relations: &'a IssueRelationsDto,
    ) -> Vec<(u64, Option<&'a IssueRefDto>)> {
        let (refs, stored): (&[IssueRefDto], &[u64]) = match self {
            Self::BlockedBy => (&relations.blocked_by, &issue.blocked_by),
            Self::Blocks => (&relations.blocks, &issue.blocks),
            Self::Related => (&relations.related, &[]),
            Self::Parent => {
                let known = |number| relations.ancestors.last().filter(|parent| parent.number == number);
                return issue.parent.map(|number| (number, known(number))).into_iter().collect();
            }
        };
        let stored = match self {
            Self::Related => &relations.related_unreadable,
            _ => stored,
        };
        let unlisted = stored
            .iter()
            .filter(|number| relations.unreadable > 0 && !refs.iter().any(|other| other.number == **number));
        refs.iter()
            .map(|other| (other.number, Some(other)))
            .chain(unlisted.map(|number| (*number, None)))
            .collect()
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct LinkForm {
    repo: String,
    number: u64,
    kind: LinkKind,
    /// An issue number, with or without `#`.
    #[serde(default)]
    other: String,
    #[serde(default)]
    csrf: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Add,
    Remove,
}

pub(super) fn parse_issue_number(raw: &str, locale: Locale) -> Result<u64, AppError> {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('#')
        .unwrap_or(trimmed)
        .parse()
        .map_err(|_| AppError::bad_request(anyhow::anyhow!("{}", t::not_an_issue_number(locale, trimmed))))
}

pub(in crate::webui::repo) fn parse_issue_numbers(csv: &str, locale: Locale) -> Result<Vec<u64>, AppError> {
    csv.split(',')
        .filter(|part| !part.trim().is_empty())
        .map(|part| parse_issue_number(part, locale))
        .collect()
}

pub(crate) async fn handler_link_add_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<LinkForm>,
) -> Result<Response, AppError> {
    change_link(&ctx, &headers, form, Action::Add).await
}

pub(crate) async fn handler_link_remove_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<LinkForm>,
) -> Result<Response, AppError> {
    change_link(&ctx, &headers, form, Action::Remove).await
}

/// Same author-or-`Developer` bar as editing the issue itself. The other
/// issue of the link is tracker's to check, against `is_moderator`: only it
/// knows which other issues the mirror writes will actually touch.
async fn change_link(
    ctx: &AppContext,
    headers: &HeaderMap,
    form: LinkForm,
    action: Action,
) -> Result<Response, AppError> {
    let me = match require_login(ctx, headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(headers, &form.csrf)?;
    let locale = effective_locale(ctx, headers).await;
    let (resolved, name) = resolve_target(ctx, headers, &form.repo, locale).await?;
    require_manage_permission(ctx, &me, &resolved, &name, form.number, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(ctx, &me, &resolved).await?;
    let page = repo_link(&name, "issue", "").number(form.number).to_string();
    let done = Redirect::to(&format!("{page}#issue-relations")).into_response();
    let typed: &[(&str, &str)] = match action {
        Action::Add => &[("kind", form.kind.value()), ("other", &form.other)],
        Action::Remove => &[],
    };
    let other =
        parse_issue_number(&form.other, locale).map_err(|e| e.sent_back(headers, &page).keeping(headers, typed))?;
    let is_moderator = is_developer(ctx, &me, &name).await?;
    let refusal = |e| refused(headers, &page, e).keeping(headers, typed);

    let event = if form.kind == LinkKind::Related {
        let (add, remove) = match action {
            Action::Add => (vec![other], Vec::new()),
            Action::Remove => (Vec::new(), vec![other]),
        };
        let request = EditRelatedIssuesRequest {
            is_moderator,
            actor: me.username.clone(),
            add,
            remove,
            dry_run: false,
        };
        tracker_client::edit_related_issues(tracker, &resolved.uid, &viewer, form.number, &request)
            .await
            .map_err(refusal)?;
        "issue.related"
    } else {
        let not_found = || {
            AppError::not_found(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::tracker::issue_not_found(locale, form.number)
            ))
        };
        let Some(issue) = tracker_client::get_issue(tracker, &resolved.uid, &viewer, form.number).await? else {
            return Err(not_found());
        };
        let Some(relations) = tracker_client::issue_relations(tracker, &resolved.uid, &viewer, form.number).await?
        else {
            return Err(not_found());
        };
        let numbers =
            |kind: LinkKind| -> Vec<u64> { kind.linked(&issue, &relations).into_iter().map(|(n, _)| n).collect() };
        let mut request = EditIssueRelationsRequest {
            actor: me.username.clone(),
            parent: issue.parent,
            blocks: numbers(LinkKind::Blocks),
            blocked_by: numbers(LinkKind::BlockedBy),
            // A missing one reads as "clear it".
            estimate: issue.estimate,
            is_moderator,
        };
        let list = match form.kind {
            LinkKind::Blocks => Some(&mut request.blocks),
            LinkKind::BlockedBy => Some(&mut request.blocked_by),
            LinkKind::Parent | LinkKind::Related => None,
        };
        let changed = match (list, action) {
            (Some(list), Action::Add) => {
                let new = !list.contains(&other);
                if new {
                    list.push(other);
                }
                new
            }
            (Some(list), Action::Remove) => {
                let before = list.len();
                list.retain(|n| *n != other);
                list.len() != before
            }
            (None, Action::Add) => request.parent.replace(other) != Some(other),
            // A page rendered before the parent changed must not clear the new one.
            (None, Action::Remove) => request.parent.take_if(|parent| *parent == other).is_some(),
        };
        if !changed {
            return Ok(done);
        }
        let ok = tracker_client::edit_issue_relations(tracker, &resolved.uid, &viewer, form.number, &request)
            .await
            .map_err(refusal)?;
        if !ok {
            return Err(AppError::bad_request(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::cas_conflict(locale)
            )));
        }
        "issue.relations"
    };

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        event,
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(done)
}
