//! Workflow — the states a repo's issues move through.

use super::{FlashOutcome, RepoConfForm};
use crate::webui::{AppError, repo_link, settings_section};
use gitquarry_core::domain::workflow;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::RepoConfig;
use maud::{Markup, PreEscaped, html};
use std::collections::BTreeSet;

/// Which of the repo's states some issue is in. Without a tracker to ask,
/// every current state counts as used: issues written while one was
/// configured are still in the bucket, so adding, renaming and reordering
/// stay possible but nothing that could strand one is.
async fn state_ids_in_use(
    ctx: &gitquarry_core::app::AppContext,
    resolved: &gitquarry_core::app::ResolvedRepo,
    config: &RepoConfig,
) -> Result<BTreeSet<String>, AppError> {
    #[cfg(feature = "tracker")]
    if let Some(tracker) = &ctx.tracker {
        return Ok(crate::webui::tracker_client::issue_state_ids(tracker, &resolved.uid)
            .await
            .map_err(crate::webui::tracker_client::app_error)?
            .into_iter()
            .collect());
    }
    #[cfg(not(feature = "tracker"))]
    let _ = (ctx, resolved);
    Ok(config
        .effective_workflow_states()
        .iter()
        .map(|s| s.id.clone())
        .collect())
}

pub(super) async fn save_workflow(
    ctx: &gitquarry_core::app::AppContext,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<FlashOutcome, AppError> {
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let in_use = state_ids_in_use(ctx, resolved, &config).await?;
    let (cas, states) = match workflow::set_states(ctx, resolved, &form.workflow_states, &in_use, locale).await {
        Ok(v) => v,
        Err(e) => return Ok(FlashOutcome::Invalid(e.to_string())),
    };
    Ok(match cas {
        Cas::Ok => {
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                "repo.set_workflow_states",
                name,
                Some(states.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", ")),
            )
            .await;
            FlashOutcome::Ok(gitquarry_i18n::web::repo_settings::workflow_saved(locale))
        }
        Cas::Conflict => FlashOutcome::Conflict,
    })
}

pub(super) fn render_workflow_form(
    repo_name: &str,
    config: &RepoConfig,
    csrf: &str,
    retry: Option<&RepoConfForm>,
    locale: gitquarry_i18n::Locale,
) -> Markup {
    use gitquarry_i18n::web::repo_settings as t;
    let stored = workflow::format_states(&config.effective_workflow_states());
    let current = retry.map_or(stored.as_str(), |f| f.workflow_states.as_str());
    html! {
        (settings_section(&t::workflow_heading(locale), Some(&t::workflow_prose(locale)), html! {
            form method="post" action=(repo_link(repo_name, "settings", "").to_string()) data-async data-async-target="#repo-settings-body" data-confirm=(t::save_workflow_confirm(locale)) {
                (PreEscaped(csrf))
                input type="hidden" name="conf_action" value="set_workflow_states";
                textarea name="workflow_states" rows=(config.effective_workflow_states().len() + 2) cols="60" { (current) }
                button type="submit" { (t::save_button(locale)) }
            }
        }))
    }
}
