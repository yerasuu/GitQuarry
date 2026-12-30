//! The new-issue page: the same two columns as the issue page, with every
//! field an issue can be filed with. A GET page, so it is linkable and works
//! without JavaScript.

use super::fields::{FieldChoices, IssueField};
use super::shortcuts;
use super::templates::NewIssueTemplates;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::repo::composer;
use crate::webui::repo::milestones::render_milestone_select;
use crate::webui::{AppError, PreEscaped, csrf_field, icons, tracker_client, url_encode};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{MilestoneStatus, MilestoneSummaryDto};
use maud::{Html, html};

/// What the form shows filled in.
#[derive(Default, Clone, Copy)]
pub struct NewIssueDraft<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub priority: Option<&'a str>,
    pub kind: Option<&'a str>,
    /// As typed, comma-separated.
    pub assignees: &'a str,
    pub assign_me: bool,
    pub labels: &'a [String],
    pub milestone: Option<u64>,
    pub estimate: &'a str,
    /// The parent's number as typed.
    pub parent: &'a str,
}

/// Everything [`render_new_issue_form`] draws from.
pub struct NewIssuePage<'a> {
    pub repo_name: &'a str,
    /// `ISSUE_TEMPLATE.md` of the default branch and the
    /// `.gitquarry/ISSUE_TEMPLATE/*.md` choices with the one picked: either
    /// pre-fills the body (the picked one also the title), editable like
    /// anything else typed and never enforced.
    pub templates: &'a NewIssueTemplates<'a>,
    pub draft: NewIssueDraft<'a>,
    pub config: &'a RepoConfig,
    /// The open ones.
    pub milestones: &'a [MilestoneSummaryDto],
    pub unreadable_milestones: usize,
    pub logged_in: bool,
    /// Why the last submit was refused.
    pub error: Option<&'a str>,
}

/// The repo's open milestones and how many couldn't be read; none where the
/// tracker isn't configured.
pub async fn open_milestones(
    ctx: &AppContext,
    target: &ResolvedRepo,
) -> Result<(Vec<MilestoneSummaryDto>, usize), AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Ok((Vec::new(), 0));
    };
    let mut listed = tracker_client::list_milestones(tracker, &target.uid).await?;
    listed.items.retain(|m| m.status == MilestoneStatus::Open);
    Ok((listed.items, listed.unreadable))
}

/// The kind a form opened to file under an issue of kind `parent` starts on:
/// the highest level below the parent's.
pub(in crate::webui::repo) fn default_kind_under(config: &RepoConfig, parent: Option<&str>) -> Option<String> {
    FieldChoices::new(config).default_under(parent).map(str::to_string)
}

pub fn render_new_issue_form(page: &NewIssuePage<'_>, headers: &HeaderMap, locale: Locale) -> Html {
    let NewIssuePage {
        repo_name,
        templates,
        draft,
        config,
        ..
    } = *page;
    let choices = FieldChoices::new(config);
    let prefill = templates
        .selected
        .map(|t| t.body.as_str())
        .or(templates.legacy)
        .unwrap_or("");
    let title = match (
        draft.title.is_empty(),
        templates.selected.and_then(|t| t.title.as_deref()),
    ) {
        (true, Some(prefix)) => prefix,
        _ => draft.title,
    };
    let repo = url_encode(repo_name);
    // Picking a template must not lose where the form was opened from.
    let mut carried = String::new();
    if let Some(kind) = draft.kind {
        carried.push_str(&format!("&kind={}", url_encode(kind)));
    }
    if !draft.parent.is_empty() {
        carried.push_str(&format!("&parent={}", url_encode(draft.parent)));
    }
    if let Some(milestone) = draft.milestone {
        carried.push_str(&format!("&milestone={milestone}"));
    }
    html! {
        form method="post" action="/_issues" class="issue-layout issue-new" {
            (PreEscaped(csrf_field(headers)))
            input type="hidden" name="repo" value=(repo_name);
            header class="issue-head" {
                h2 class="tracker-title" { (t::new_issue_heading(locale)) }
                @if !templates.list.is_empty() {
                    p id="issue-template-select" {
                        (t::issue_template_label(locale))
                        @for template in templates.list {
                            " "
                            a id=(format!("issue-template-{}", template.id))
                                class=(if templates.selected.is_some_and(|s| s.id == template.id) { "btn active" } else { "btn" })
                                href=(format!("/{repo}?view=new_issue&template={}{carried}", url_encode(&template.id)))
                                title=[template.about.as_deref()] { (template.name) }
                        }
                    }
                }
                @if let Some(msg) = page.error {
                    p class="alert alert-err" role="alert" { (msg) }
                }
            }
            div class="issue-main" {
                div class="field" {
                    label for="issue-title" { (t::title_label(locale)) }
                    input id="issue-title" name="title" class="issue-title-input" value=(title);
                }
                div class="field" {
                    label for="issue-body" { (t::body_label(locale)) }
                    (composer::composer_textarea("issue-body", "body", repo_name, if draft.body.is_empty() { prefill } else { draft.body }))
                }
            }
            // Ahead of the side column in the page, and the first one is what
            // Enter and Ctrl+Enter press.
            p class="issue-new-buttons" {
                button type="submit" { (icons::check()) " " (t::create_issue_button(locale)) }
                " " button type="submit" class="secondary" name="another" value="1" { (icons::plus()) " " (t::create_another_button(locale)) }
                " " a class="btn secondary" href=(format!("/{repo}?view=issues")) { (icons::cross()) " " (t::cancel_link(locale)) }
            }
            (render_fields(page, &choices, locale))
        }
        (shortcuts::help_panel(repo_name, shortcuts::Shortcuts { new: true, submit: true, ..Default::default() }, locale))
        (composer::composer_script(locale))
    }
}

fn render_fields(page: &NewIssuePage<'_>, choices: &FieldChoices<'_>, locale: Locale) -> Html {
    let draft = page.draft;
    let labels = &page.config.labels;
    html! {
        aside class="issue-sidebar" aria-label=(t::sidebar_label(locale)) {
            (choices.select(IssueField::Kind, "issue", draft.kind, locale))
            (choices.select(IssueField::Priority, "issue", draft.priority, locale))
            div class="field" {
                label for="issue-assignees" { (t::assignees_label(locale)) }
                input type="text" id="issue-assignees" name="assignees" value=(draft.assignees) placeholder=(t::assignees_placeholder(locale))
                    data-suggest-users="/_users/suggest" data-suggest-list="" data-repo=(page.repo_name);
                @if page.logged_in {
                    label class="issue-check" {
                        input type="checkbox" name="assign_me" value="1" checked[draft.assign_me];
                        " " (t::assign_me_label(locale))
                    }
                }
            }
            @if !labels.is_empty() {
                fieldset class="field" {
                    legend { (t::labels_label(locale)) }
                    ul class="picker-list" {
                        @for label in labels {
                            li {
                                label class="issue-check" {
                                    input type="checkbox" name="label" value=(label.name) checked[draft.labels.contains(&label.name)];
                                    " " span class="label-swatch" data-label-swatch=(label.color) {} " " (label.name)
                                }
                            }
                        }
                    }
                }
            }
            div class="field" {
                label for="issue-milestone" { (t::milestone_label(locale)) }
                (render_milestone_select(Some("issue-milestone"), page.milestones, page.unreadable_milestones, draft.milestone, locale))
                (unreadable_notice(
                    page.unreadable_milestones,
                    gitquarry_i18n::web::repo::milestones::unreadable_milestones_warning,
                    locale,
                ))
            }
            div class="field" {
                label for="issue-estimate" { (t::estimate_label(locale)) }
                input type="number" id="issue-estimate" name="estimate" min="0" max="1000" value=(draft.estimate) placeholder=(t::estimate_placeholder(locale));
            }
            div class="field" {
                label for="issue-parent" { (t::parent_label(locale)) }
                input type="text" id="issue-parent" name="parent" value=(draft.parent) placeholder=(t::relation_issue_placeholder(locale))
                    data-suggest-issues="/_issues/suggest" data-repo=(page.repo_name);
            }
        }
    }
}
