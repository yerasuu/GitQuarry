//! Which merges close the issues an MR names (kb #168) — the rule itself is
//! applied by `domain::merge_request::merge`, this only edits it.

use super::{FlashOutcome, RepoConfForm};
use crate::webui::PreEscaped;
use crate::webui::{AppError, repo_link, settings_section};
use gitquarry_core::domain;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{CloseIssuesOn, RepoConfig};
use maud::{Html, html};

const DEFAULT_BRANCH: &str = "default_branch";
const ANY_BRANCH: &str = "any_branch";

pub(super) async fn save_close_issues_on(
    ctx: &gitquarry_core::app::AppContext,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<FlashOutcome, AppError> {
    use gitquarry_i18n::web::repo_settings as t;
    let raw = form.close_issues_on.as_str();
    let value = match raw {
        DEFAULT_BRANCH => CloseIssuesOn::DefaultBranch,
        ANY_BRANCH => CloseIssuesOn::AnyBranch,
        _ => return Ok(FlashOutcome::Invalid(t::close_issues_unknown(locale, raw))),
    };
    Ok(match domain::repo::set_close_issues_on(ctx, resolved, value).await? {
        Cas::Ok => {
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                "repo.set_close_issues_on",
                name,
                Some(raw.to_string()),
            )
            .await;
            FlashOutcome::Ok(t::close_issues_saved(locale))
        }
        Cas::Conflict => FlashOutcome::Conflict,
    })
}

pub fn render_close_issues_form(
    repo_name: &str,
    config: &RepoConfig,
    csrf: &str,
    retry: Option<&RepoConfForm>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let stored = match config.close_issues_on {
        CloseIssuesOn::DefaultBranch => DEFAULT_BRANCH,
        CloseIssuesOn::AnyBranch => ANY_BRANCH,
    };
    let current = retry.map_or(stored, |f| f.close_issues_on.as_str());
    html! {
        (settings_section(&t::close_issues_heading(locale), Some(&t::close_issues_prose(locale)), html! {
            form method="post" action=(repo_link(repo_name, "settings", "").to_string()) data-async data-async-target="#repo-settings-body" {
                (PreEscaped(csrf))
                input type="hidden" name="conf_action" value="set_close_issues_on";
                select name="close_issues_on" {
                    option value=(DEFAULT_BRANCH) selected[current == DEFAULT_BRANCH] { (t::close_issues_default_branch(locale)) }
                    option value=(ANY_BRANCH) selected[current == ANY_BRANCH] { (t::close_issues_any_branch(locale)) }
                }
                button type="submit" { (t::save_button(locale)) }
            }
        }))
    }
}
