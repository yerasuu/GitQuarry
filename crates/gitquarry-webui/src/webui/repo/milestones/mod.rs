//! The `milestones` view: a repo's open/closed milestones, plus an inline
//! create form — no separate `new_milestone` page the way issues/pulls
//! have one, since a milestone is just a title/description/due-date, not
//! enough fields to earn its own page. The `/_milestones*` mutation
//! handlers this view's forms POST to live in [`handlers`], same
//! top-level-route shape every other repo mutation set uses.

use crate::auth::web::login;
use crate::webui::PreEscaped;
use crate::webui::markdown::ThreadMarkdown;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::{AppError, csrf_field, repo_link, tracker_client};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::milestones as t;
use gitquarry_wire::tracker::{MilestoneStatus, MilestoneSummaryDto, Viewer};
use maud::{Html, html};

mod detail;
mod handlers;
mod progress;

pub use detail::render_milestone_detail;
use progress::{render_dates, render_progress};

fn tracker_unavailable(locale: Locale) -> AppError {
    AppError::service_unavailable(anyhow::anyhow!(
        "{}",
        gitquarry_i18n::shared::tracker::tracker_not_configured(locale)
    ))
}

/// `true` if the current session may create/close/reopen milestones:
/// `Developer`+ on the repo, no author exemption — a milestone isn't
/// "owned" by whoever created it, it's repo management like a label, same
/// bar `pulls::handlers::require_developer_permission` gates merging with.
async fn can_manage(ctx: &AppContext, headers: &HeaderMap, repo_name: &str) -> Result<bool, AppError> {
    let Some(user) = login::current_user(ctx, headers).await else {
        return Ok(false);
    };
    let perm = gitquarry_core::auth::access::effective_permission_for_user(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &user,
        repo_name,
    )
    .await?;
    Ok(perm >= Some(Permission::Developer))
}

fn render_milestone_row(
    milestone: &MilestoneSummaryDto,
    description_html: &str,
    can_manage: bool,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    html! {
        div class="commit-meta" {
            p {
                strong {
                    a href=(repo_link(repo_name, "milestone", "").number(milestone.number).to_string()) {
                        "#" (milestone.number) " " (milestone.title)
                    }
                }
            }
            (render_progress(milestone, locale))
            (render_dates(milestone, locale))
            @if !milestone.description.is_empty() {
                div class="readme" { (PreEscaped(description_html)) }
            }
            @if can_manage {
                @match milestone.status {
                    MilestoneStatus::Open => {
                        form method="post" action="/_milestones/close" class="inline-form" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="number" value=(milestone.number);
                            button type="submit" { (t::close_button(locale)) }
                        }
                    }
                    MilestoneStatus::Closed => {
                        form method="post" action="/_milestones/reopen" class="inline-form" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="number" value=(milestone.number);
                            button type="submit" { (t::reopen_button(locale)) }
                        }
                    }
                }
                details {
                    summary { (t::edit_button(locale)) }
                    form method="post" action="/_milestones/edit" {
                        (PreEscaped(csrf_html))
                        input type="hidden" name="repo" value=(repo_name);
                        input type="hidden" name="number" value=(milestone.number);
                        @if let Some(version) = &milestone.version {
                            input type="hidden" name="version" value=(version);
                        }
                        div class="field" {
                            label for=(format!("milestone-{}-title", milestone.number)) { (t::title_label(locale)) }
                            input id=(format!("milestone-{}-title", milestone.number)) name="title" size="40" value=(milestone.title);
                        }
                        div class="field" {
                            label for=(format!("milestone-{}-description", milestone.number)) { (t::description_label(locale)) }
                            textarea id=(format!("milestone-{}-description", milestone.number)) name="description" rows="4" cols="60" { "\n" (milestone.description) }
                        }
                        div class="field" {
                            label for=(format!("milestone-{}-due-date", milestone.number)) { (t::due_date_label(locale)) }
                            input id=(format!("milestone-{}-due-date", milestone.number)) name="due_date" size="20" value=(milestone.due_date);
                        }
                        div class="field" {
                            label for=(format!("milestone-{}-start-date", milestone.number)) { (t::start_date_label(locale)) }
                            input id=(format!("milestone-{}-start-date", milestone.number)) name="start_date" size="20" value=(milestone.start_date);
                        }
                        p { button type="submit" { (t::save_button(locale)) } }
                    }
                }
            }
        }
    }
}

/// A milestone's description as HTML, with the same `#123`/`!123` mention
/// resolution and untrusted-markdown stripping an issue body gets.
async fn render_description(
    ctx: &AppContext,
    target: &ResolvedRepo,
    viewer: &Viewer,
    repo_name: &str,
    description: &str,
) -> String {
    let mentions = super::components::resolve_number_mentions(ctx, target, viewer, repo_name, &[description]).await;
    crate::webui::markdown::render_with_mentions(description, &mentions)
}

/// A compact checkbox-per-milestone strip, separate from
/// [`render_milestone_row`]'s own per-row close/reopen/edit forms below it
/// (siblings, not nested — a `<form>` can't contain another `<form>`, so
/// this can't just add checkboxes inside the existing per-row markup) — the
/// only way to offer "close/reopen several at once" without touching the
/// already-working single-item flow each card still has on its own.
fn render_bulk_milestones_form(
    open: &[MilestoneSummaryDto],
    closed: &[MilestoneSummaryDto],
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    html! {
        details {
            summary { (t::bulk_select_heading(locale)) }
            form method="post" action="/_milestones/bulk" {
                (PreEscaped(csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                @for milestone in open.iter().chain(closed.iter()) {
                    label class="field" {
                        input type="checkbox" name="numbers" value=(milestone.number);
                        " #" (milestone.number) " " (milestone.title)
                    }
                }
                p {
                    select name="action" aria-label=(t::bulk_action_label(locale)) {
                        option value="close" { (t::bulk_close_option(locale)) }
                        option value="reopen" { (t::bulk_reopen_option(locale)) }
                    }
                    button type="submit" { (t::bulk_apply_button(locale)) }
                }
            }
        }
    }
}

pub async fn render_milestones_list(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer(ctx, headers, target).await?;
    let listed = tracker_client::list_milestones_reconciled(tracker, &target.uid, &viewer).await?;
    let (milestones, unreadable) = (listed.items, listed.unreadable);
    let descriptions: Vec<&str> = milestones.iter().map(|m| m.description.as_str()).collect();
    let mentions = super::components::resolve_number_mentions(ctx, target, &viewer, repo_name, &descriptions).await;
    let (open, closed): (Vec<_>, Vec<_>) = milestones.into_iter().partition(|m| m.status == MilestoneStatus::Open);
    // In page order, so that the open ones are the last to lose their format.
    let mut markdown = ThreadMarkdown::new(&mentions);
    let mut render = |m: &MilestoneSummaryDto| markdown.render(&m.description);
    let open_html: Vec<String> = open.iter().map(&mut render).collect();
    let closed_html: Vec<String> = closed.iter().map(&mut render).collect();
    let archived = target.remote.get_repo_config().await?.0.archived;
    let can_manage = !archived && can_manage(ctx, headers, repo_name).await?;
    let csrf_html = csrf_field(headers);

    Ok(html! {
        h2 class="tracker-title" { (t::milestones_heading(locale)) }
        (unreadable_notice(unreadable, t::unreadable_milestones_warning, locale))
        @if can_manage && open.len() + closed.len() > 1 {
            (render_bulk_milestones_form(&open, &closed, repo_name, &csrf_html, locale))
        }
        h3 class="subhead" { (t::open_milestones_heading(locale)) }
        @if open.is_empty() {
            p class="muted" { (t::no_open_milestones_hint(locale)) }
        }
        @for (milestone, description) in open.iter().zip(&open_html) {
            (render_milestone_row(milestone, description, can_manage, repo_name, &csrf_html, locale))
        }
        h3 class="subhead" { (t::closed_milestones_heading(locale)) }
        @if closed.is_empty() {
            p class="muted" { (t::no_closed_milestones_hint(locale)) }
        }
        @for (milestone, description) in closed.iter().zip(&closed_html) {
            (render_milestone_row(milestone, description, can_manage, repo_name, &csrf_html, locale))
        }
        @if can_manage {
            h3 class="subhead" { (t::new_milestone_heading(locale)) }
            form method="post" action="/_milestones" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                div class="field" {
                    label for="milestone-new-title" { (t::title_label(locale)) }
                    input id="milestone-new-title" name="title" size="40";
                }
                div class="field" {
                    label for="milestone-new-description" { (t::description_label(locale)) }
                    textarea id="milestone-new-description" name="description" rows="4" cols="60" {}
                }
                div class="field" {
                    label for="milestone-new-due-date" { (t::due_date_label(locale)) }
                    input id="milestone-new-due-date" name="due_date" size="20";
                }
                div class="field" {
                    label for="milestone-new-start-date" { (t::start_date_label(locale)) }
                    input id="milestone-new-start-date" name="start_date" size="20";
                }
                p { button type="submit" { (t::create_milestone_button(locale)) } }
            }
        }
    }
    .into_string())
}

/// A `<select>` of the milestones it is given plus a "none" option — used
/// by the edit forms of an issue and of a merge request, which pass the open
/// ones and the current one: a closed milestone isn't offered, but leaving out
/// the one already held would clear it on save. With `unreadable` milestones missing from the
/// listing, a `selected` one that isn't in it stays as an option by number:
/// otherwise saving the form would clear it.
///
/// `id` is for a caller with its own `<label for>`; without one the select
/// names itself, since an `aria-label` would override that label.
pub fn render_milestone_select(
    id: Option<&str>,
    milestones: &[MilestoneSummaryDto],
    unreadable: usize,
    selected: Option<u64>,
    locale: Locale,
) -> Html {
    let unlisted = selected.filter(|number| unreadable > 0 && !milestones.iter().any(|m| m.number == *number));
    html! {
        select id=[id] name="milestone" aria-label=[id.is_none().then(|| t::milestone_select_label(locale))] {
            option value="" selected[selected.is_none()] { (t::no_milestone_option(locale)) }
            @for milestone in milestones {
                option value=(milestone.number) selected[selected == Some(milestone.number)] {
                    "#" (milestone.number) " " (milestone.title)
                }
            }
            @if let Some(number) = unlisted {
                option value=(number) selected { "#" (number) }
            }
        }
    }
}

/// How a page names milestone `number`: by its number alone when it may be
/// one of the `unreadable` ones, `None` when it isn't on the repo.
pub(super) fn milestone_name(milestones: &[MilestoneSummaryDto], unreadable: usize, number: u64) -> Option<String> {
    match milestones.iter().find(|m| m.number == number) {
        Some(m) => Some(format!("#{} {}", m.number, m.title)),
        None => (unreadable > 0).then(|| format!("#{number}")),
    }
}

pub(crate) use handlers::{
    handler_bulk_post, handler_close_post, handler_create_post, handler_edit_post, handler_reopen_post,
};
