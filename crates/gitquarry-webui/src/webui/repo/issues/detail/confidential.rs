//! The page that asks before an issue is made confidential or public. A page
//! and not a prompt, so that the warning is there without JavaScript too.

use crate::webui::{PreEscaped, repo_link};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::IssueSummary;
use maud::{Html, html};

/// Where to ask for issue `number` to be made `confidential`, or public.
pub(in crate::webui::repo::issues) fn link(repo_name: &str, number: u64, confidential: bool) -> String {
    let issue = repo_link(repo_name, "issue", "").number(number);
    format!("{issue}&confidential={}", u8::from(confidential))
}

/// Only for whoever sees every confidential issue of the repo, who alone may
/// change it.
pub(super) fn render(
    issue: &IssueSummary,
    confidential: bool,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    let back = repo_link(repo_name, "issue", "").number(issue.number).to_string();
    let (heading, warning, notes, button) = if confidential {
        (
            t::make_confidential_heading(locale, issue.number),
            t::make_confidential_warning(locale),
            [t::confidential_hint(locale), t::make_confidential_late_account(locale)],
            t::make_confidential_button(locale),
        )
    } else {
        (
            t::make_public_heading(locale, issue.number),
            t::make_public_warning(locale),
            [t::visibility_public_hint(locale), t::make_public_is_final(locale)],
            t::make_public_button(locale),
        )
    };
    html! {
        section id="issue-confidential-confirm" {
            h2 class="tracker-title" { (heading) }
            p { span class="muted" { "#" (issue.number) } " " (issue.title) }
            div class="alert alert-warn" { span class="alert-body" { (warning) } }
            @for note in notes { p { (note) } }
            form method="post" action="/_issues/confidential" {
                (PreEscaped(csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                input type="hidden" name="number" value=(issue.number);
                input type="hidden" name="enabled" value=(u8::from(confidential));
                @if let Some(version) = &issue.version {
                    input type="hidden" name="version" value=(version);
                }
                p {
                    button type="submit" class=[(!confidential).then_some("danger")] { (button) }
                    " " a class="btn secondary" href=(back) { (t::cancel_link(locale)) }
                }
            }
        }
    }
}
