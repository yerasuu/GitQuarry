//! The bulk form's controls: one action per submit, and the value fields, of
//! which only the chosen action's is read. All are shown without JavaScript;
//! `style/issue-list.css` hides the bar until a row is ticked and the fields
//! the action doesn't use.

use crate::webui::repo::issues::fields::{FieldChoices, IssueField};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{MilestoneStatus, MilestoneSummaryDto};
use maud::{Html, html};

pub(super) fn bulk_bar(
    choices: &FieldChoices<'_>,
    config: &RepoConfig,
    milestones: &[MilestoneSummaryDto],
    repo_name: &str,
    locale: Locale,
) -> Html {
    html! {
        p id="issue-bulk-actions" class="issue-bulk" {
            strong data-bulk-count=(t::bulk_selected_template(locale)) aria-live="polite" hidden {}
            select name="action" aria-label=(t::bulk_action_label(locale)) {
                option value="close" { (t::bulk_close_option(locale)) }
                option value="reopen" { (t::bulk_reopen_option(locale)) }
                option value="add_label" { (t::bulk_add_label_option(locale)) }
                option value="remove_label" { (t::bulk_remove_label_option(locale)) }
                option value="set_assignee" { (t::bulk_set_assignee_option(locale)) }
                option value="set_milestone" { (t::bulk_set_milestone_option(locale)) }
                option value="set_priority" { (t::bulk_set_priority_option(locale)) }
                option value="set_kind" { (t::bulk_set_kind_option(locale)) }
            }
            span class="bulk-value bulk-value-label" {
                select name="label" aria-label=(t::label_filter_label(locale)) {
                    option value="" { "-" }
                    @for label in &config.labels {
                        option value=(label.name) { (label.name) }
                    }
                }
            }
            span class="bulk-value bulk-value-assignee" {
                input name="assignee" size="12" placeholder=(t::bulk_assignee_placeholder(locale)) aria-label=(t::bulk_assignee_placeholder(locale))
                    data-suggest-users="/_users/suggest" data-repo=(repo_name);
            }
            span class="bulk-value bulk-value-milestone" {
                select name="milestone" aria-label=(t::milestone_filter_label(locale)) {
                    option value="" { (t::no_choice_option(locale)) }
                    @for milestone in milestones.iter().filter(|m| m.status == MilestoneStatus::Open) {
                        option value=(milestone.number) { (milestone.title) }
                    }
                }
            }
            span class="bulk-value bulk-value-priority" { (choices.bulk_select(IssueField::Priority, locale)) }
            span class="bulk-value bulk-value-kind" { (choices.bulk_select(IssueField::Kind, locale)) }
            button type="submit" { (t::bulk_apply_button(locale)) }
        }
    }
}
