//! Priorities and kinds — the two lists an issue's own fields pick from.

use super::{FlashOutcome, RepoConfForm};
use crate::webui::{AppError, repo_link, settings_section};
use gitquarry_core::domain::issue_fields::{self, IssueField};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::RepoConfig;
use maud::{Markup, PreEscaped, html};
use std::collections::BTreeSet;

/// Which of the repo's current entries some issue holds. Without a tracker
/// to ask, every current entry counts as used, for the same reason as
/// `workflow::state_ids_in_use`.
async fn ids_in_use(
    ctx: &gitquarry_core::app::AppContext,
    resolved: &gitquarry_core::app::ResolvedRepo,
    config: &RepoConfig,
    field: IssueField,
) -> Result<BTreeSet<String>, AppError> {
    #[cfg(feature = "tracker")]
    if let Some(tracker) = &ctx.tracker {
        let in_use = crate::webui::tracker_client::issue_field_ids(tracker, &resolved.uid)
            .await
            .map_err(crate::webui::tracker_client::app_error)?;
        return Ok(match field {
            IssueField::Priority => in_use.priorities,
            IssueField::Kind => in_use.kinds,
        });
    }
    #[cfg(not(feature = "tracker"))]
    let _ = (ctx, resolved);
    let current = match field {
        IssueField::Priority => config.effective_issue_priorities(),
        IssueField::Kind => config.effective_issue_kinds(),
    };
    Ok(current.iter().map(|c| c.id.clone()).collect())
}

pub(super) async fn save_issue_field(
    ctx: &gitquarry_core::app::AppContext,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    field: IssueField,
    locale: gitquarry_i18n::Locale,
) -> Result<FlashOutcome, AppError> {
    use gitquarry_i18n::web::repo_settings as t;
    let (raw, audit_action, saved) = match field {
        IssueField::Priority => (
            &form.issue_priorities,
            "repo.set_issue_priorities",
            t::issue_priorities_saved(locale),
        ),
        IssueField::Kind => (&form.issue_kinds, "repo.set_issue_kinds", t::issue_kinds_saved(locale)),
    };
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let in_use = ids_in_use(ctx, resolved, &config, field).await?;
    let (cas, choices) = match issue_fields::set_choices(ctx, resolved, field, raw, &in_use, locale).await {
        Ok(v) => v,
        Err(e) => return Ok(FlashOutcome::Invalid(e.to_string())),
    };
    Ok(match cas {
        Cas::Ok => {
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                audit_action,
                name,
                Some(choices.iter().map(|c| c.id.as_str()).collect::<Vec<_>>().join(", ")),
            )
            .await;
            FlashOutcome::Ok(saved)
        }
        Cas::Conflict => FlashOutcome::Conflict,
    })
}

pub(super) fn render_issue_fields_form(
    repo_name: &str,
    config: &RepoConfig,
    csrf: &str,
    retry: Option<&RepoConfForm>,
    locale: gitquarry_i18n::Locale,
) -> Markup {
    use gitquarry_i18n::web::repo_settings as t;
    let priorities = config.effective_issue_priorities();
    let kinds = config.effective_issue_kinds();
    let stored_priorities = issue_fields::format_choices(&priorities);
    let stored_kinds = issue_fields::format_choices(&kinds);
    let retry_priorities = retry.filter(|f| f.action == "set_issue_priorities");
    let retry_kinds = retry.filter(|f| f.action == "set_issue_kinds");
    let action = repo_link(repo_name, "settings", "").to_string();
    html! {
        (settings_section(&t::issue_fields_heading(locale), Some(&t::issue_fields_prose(locale)), html! {
            form method="post" action=(action) data-async data-async-target="#repo-settings-body" data-confirm=(t::save_issue_priorities_confirm(locale)) {
                (PreEscaped(csrf))
                input type="hidden" name="conf_action" value="set_issue_priorities";
                label for="issue-priorities" { (t::issue_priorities_label(locale)) }
                textarea id="issue-priorities" name="issue_priorities" rows=(priorities.len() + 2) cols="40" {
                    (retry_priorities.map_or(stored_priorities.as_str(), |f| f.issue_priorities.as_str()))
                }
                button type="submit" { (t::save_button(locale)) }
            }
            form method="post" action=(action) data-async data-async-target="#repo-settings-body" data-confirm=(t::save_issue_kinds_confirm(locale)) {
                (PreEscaped(csrf))
                input type="hidden" name="conf_action" value="set_issue_kinds";
                label for="issue-kinds" { (t::issue_kinds_label(locale)) }
                textarea id="issue-kinds" name="issue_kinds" rows=(kinds.len() + 2) cols="40" {
                    (retry_kinds.map_or(stored_kinds.as_str(), |f| f.issue_kinds.as_str()))
                }
                button type="submit" { (t::save_button(locale)) }
            }
        }))
    }
}
