//! The progress bar, counts and dates line a milestone shows both in the
//! list and on its own page, so the two never drift apart, and the time that
//! only its own page adds up.

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues::duration;
use gitquarry_i18n::web::repo::milestones as t;
use gitquarry_i18n::web::repo::time as time_t;
use gitquarry_wire::tracker::{MilestoneSummaryDto, MilestoneTimeDto};
use maud::{Html, html};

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
pub(super) fn render_progress(milestone: &MilestoneSummaryDto, locale: Locale) -> Html {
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
pub(super) fn render_dates(milestone: &MilestoneSummaryDto, locale: Locale) -> Html {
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

/// What was spent on the issues of a milestone against what was estimated for
/// them; nothing for one with neither.
pub(super) fn render_time(time: MilestoneTimeDto, locale: Locale) -> Html {
    html! {
        @if time.spent > 0 || time.estimated > 0 || time.partial {
            p class="muted" id="milestone-time" {
                (time_t::spent(locale, &duration(time.spent)))
                " · " (time_t::milestone_estimated(locale, &duration(time.estimated)))
                @if time.without_estimate > 0 {
                    " · " (time_t::milestone_without_estimate(locale, time.without_estimate))
                }
                @if time.partial {
                    " · " (time_t::milestone_partial(locale))
                }
            }
        }
    }
}
