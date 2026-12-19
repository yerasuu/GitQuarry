//! The progress bar, counts and dates line a milestone shows both in the
//! list and on its own page, so the two never drift apart.

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::milestones as t;
use gitquarry_wire::tracker::MilestoneSummaryDto;
use maud::{Markup, html};

/// Share of closed issues, rounded down so a bar never reads 100% while an
/// issue is still open; a milestone with no issues is 0%, not undefined.
pub(super) fn percent_complete(milestone: &MilestoneSummaryDto) -> u32 {
    let total = u64::from(milestone.open_issues) + u64::from(milestone.closed_issues);
    if total == 0 {
        return 0;
    }
    u32::try_from(u64::from(milestone.closed_issues) * 100 / total).unwrap_or(100)
}

/// `<progress>` is a native meter that assistive technology already
/// announces; the label spells the value out for the ones that only read
/// attributes. `max` is at least 1 because a zero maximum is invalid.
pub(super) fn render_progress(milestone: &MilestoneSummaryDto, locale: Locale) -> Markup {
    let percent = percent_complete(milestone);
    let total = milestone.open_issues + milestone.closed_issues;
    html! {
        div class="milestone-progress" {
            progress class="milestone-bar" value=(milestone.closed_issues) max=(total.max(1))
                aria-label=(t::progress_label(locale, percent)) { (percent) "%" }
            p class="muted" {
                span class="milestone-percent" { (t::percent_complete(locale, percent)) }
                " · " (t::progress_summary(locale, milestone.open_issues, milestone.closed_issues))
            }
        }
    }
}

/// Start and due dates, each only when set, with the overdue badge after the
/// due date.
pub(super) fn render_dates(milestone: &MilestoneSummaryDto, locale: Locale) -> Markup {
    html! {
        @if !milestone.start_date.is_empty() {
            p class="muted milestone-start" { (t::start_date_prefix(locale)) (milestone.start_date) }
        }
        @if !milestone.due_date.is_empty() {
            p class="muted milestone-due" {
                (t::due_date_prefix(locale)) (milestone.due_date)
                @if milestone.overdue {
                    " " strong class="overdue badge" { (t::overdue_badge(locale)) }
                }
            }
        }
    }
}
