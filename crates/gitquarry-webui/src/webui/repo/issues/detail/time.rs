//! The time block of the issue page's side column: what was spent against what
//! was estimated, and under a `<details>` the entries the reader may read, with
//! the forms to log, edit and delete them. The tracker leaves out the entries of
//! others for whoever only reads totals, so nothing here has to.

use crate::webui::flash::kept;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::{PreEscaped, icons};
use gitquarry_core::auth::entities::User;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues::duration;
use gitquarry_i18n::web::repo::time as t;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{IssueTimeDto, MAX_TIME_NOTE_BYTES, TimeEntryDto};
use maud::{Html, html};

pub(super) struct Time<'a> {
    /// `None` when it couldn't be read.
    pub time: Option<&'a IssueTimeDto>,
    /// `None` also on an archived repo, which takes no write.
    pub writer: Option<&'a User>,
    pub is_moderator: bool,
    /// Whether [`Self::writer`] is offered to log: a moderator or an assignee.
    pub can_log: bool,
    pub number: u64,
    pub repo_name: &'a str,
    pub csrf_html: &'a str,
    pub locale: Locale,
}

impl Time<'_> {
    pub(super) fn render(&self) -> Html {
        let locale = self.locale;
        html! {
            section class="sidebar-field" id="sidebar-time" {
                h3 class="sidebar-field-title" { (t::heading(locale)) }
                @match self.time {
                    Some(time) => {
                        (self.totals(time))
                        (unreadable_notice(time.unreadable, t::unreadable_entries, locale))
                        (self.damaged(&time.unreadable_ids))
                        (self.entries(&time.entries))
                    }
                    None => p class="muted" { (t::unavailable(locale)) }
                }
                @if self.time.is_some() && self.can_log {
                    (self.log_form())
                }
            }
        }
    }

    fn totals(&self, time: &IssueTimeDto) -> Html {
        let locale = self.locale;
        let spent = duration(time.spent);
        let Some(estimate) = time.estimate.map(u64::from) else {
            return html! { div class="sidebar-field-value" { (t::spent(locale, &spent)) } };
        };
        let text = t::spent_of(locale, &spent, &duration(estimate));
        html! {
            div class="sidebar-field-value" { (text) }
            progress class="time-bar" value=(time.spent.min(estimate)) max=(estimate.max(1)) aria-label=(text) {}
            @if time.spent > estimate {
                p class="time-over" { (t::over(locale, &duration(time.spent - estimate))) }
            } @else {
                p class="muted" { (t::remaining(locale, &duration(estimate - time.spent))) }
            }
        }
    }

    /// By uid alone: a name passes on once its account is deleted.
    fn writer_logged(&self, entry: &TimeEntryDto) -> bool {
        self.writer
            .is_some_and(|user| !user.uid.is_empty() && user.uid == entry.person.uid)
    }

    fn entries(&self, entries: &[TimeEntryDto]) -> Html {
        html! {
            @if !entries.is_empty() {
                details class="time-list" open[entries.iter().any(|e| kept(&format!("time_{}", e.id)).is_some())] {
                    summary { (t::entries_summary(self.locale)) " (" (entries.len()) ")" }
                    ul class="time-entries" {
                        @for entry in entries {
                            (self.entry(entry))
                        }
                    }
                }
            }
        }
    }

    /// Nobody can tell whose these are, so a moderator clears them away.
    fn damaged(&self, ids: &[String]) -> Html {
        html! {
            @if !ids.is_empty() && self.writer.is_some() && self.is_moderator {
                ul class="time-entries" {
                    @for id in ids {
                        li class="time-entry" id=(format!("time-{id}")) {
                            div class="time-entry-text" { (t::damaged_entry(self.locale)) }
                            (self.delete_form(id))
                        }
                    }
                }
            }
        }
    }

    fn delete_form(&self, id: &str) -> Html {
        let locale = self.locale;
        html! {
            form method="post" action="/_issues/time/delete" data-confirm=(t::delete_confirm(locale)) {
                (self.fields())
                input type="hidden" name="time_id" value=(id);
                button type="submit" class="secondary comment-action" title=(t::delete_entry(locale)) {
                    (icons::trash())
                    span class="sr-only" { (t::delete_entry(locale)) }
                }
            }
        }
    }

    fn entry(&self, entry: &TimeEntryDto) -> Html {
        let locale = self.locale;
        let id = &entry.id;
        let own = self.writer_logged(entry);
        let can_delete = own || (self.writer.is_some() && self.is_moderator);
        html! {
            li class="time-entry" id=(format!("time-{id}")) {
                div class="time-entry-text" {
                    strong { (duration(u64::from(entry.minutes))) } " · " (entry.person.username) " · " (entry.day)
                    @if entry.edited_at.is_some() {
                        " " span class="muted" { (t::edited(locale)) }
                    }
                    @if !entry.note.is_empty() {
                        p { (entry.note) }
                    }
                }
                @if own {
                    (self.edit_form(entry))
                }
                @if can_delete {
                    (self.delete_form(id))
                }
            }
        }
    }

    fn edit_form(&self, entry: &TimeEntryDto) -> Html {
        let locale = self.locale;
        let id = &entry.id;
        let typed = kept(&format!("time_{id}"));
        let open = typed.is_some();
        let minutes = typed.unwrap_or_else(|| duration(u64::from(entry.minutes)));
        let day = kept(&format!("day_{id}")).unwrap_or_else(|| entry.day.clone());
        let note = kept(&format!("note_{id}")).unwrap_or_else(|| entry.note.clone());
        html! {
            details class="comment-edit" open[open] {
                summary class="comment-action" title=(t::edit_entry(locale)) {
                    (icons::pencil())
                    span class="sr-only" { (t::edit_entry(locale)) }
                }
                form method="post" action="/_issues/time/edit" {
                    (self.fields())
                    input type="hidden" name="time_id" value=(id);
                    (self.inputs(&format!("time-{id}"), &minutes, &day, &note))
                    p { button type="submit" { (t::save_button(locale)) } }
                }
            }
        }
    }

    fn log_form(&self) -> Html {
        let locale = self.locale;
        let typed = kept("time_duration");
        let open = typed.is_some();
        let mut today = now_stamp();
        today.truncate("YYYY-MM-DD".len());
        let day = kept("time_day").unwrap_or(today);
        let note = kept("time_note").unwrap_or_default();
        html! {
            details class="time-log" open[open] data-keep="time-log" {
                summary { (t::log_summary(locale)) }
                form method="post" action="/_issues/time/log" {
                    (self.fields())
                    (self.inputs("time-new", &typed.unwrap_or_default(), &day, &note))
                    p { button type="submit" { (t::log_button(locale)) } }
                }
            }
        }
    }

    fn inputs(&self, prefix: &str, minutes: &str, day: &str, note: &str) -> Html {
        let locale = self.locale;
        html! {
            label for=(format!("{prefix}-duration")) { (t::duration_label(locale)) }
            input type="text" id=(format!("{prefix}-duration")) name="duration" value=(minutes) placeholder=(t::duration_placeholder(locale)) required;
            label for=(format!("{prefix}-day")) { (t::day_label(locale)) }
            input type="date" id=(format!("{prefix}-day")) name="day" value=(day) required;
            label for=(format!("{prefix}-note")) { (t::note_label(locale)) }
            textarea id=(format!("{prefix}-note")) name="note" rows="2" maxlength=(MAX_TIME_NOTE_BYTES) { "\n" (note) }
        }
    }

    fn fields(&self) -> Html {
        html! {
            (PreEscaped(self.csrf_html))
            input type="hidden" name="repo" value=(self.repo_name);
            input type="hidden" name="number" value=(self.number);
        }
    }
}
