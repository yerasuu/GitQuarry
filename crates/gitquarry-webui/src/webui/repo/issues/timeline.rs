//! Comments and events of one issue on a single chronological thread.

use super::when;
use crate::webui::{repo_link, url_encode};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueCommentDto, IssueEventDto, IssueEventKindDto, QuestionDto};
use maud::{Html, html};

pub(super) enum Entry<'a> {
    Comment(usize, &'a IssueCommentDto),
    Event(&'a IssueEventDto),
    Question(&'a QuestionDto),
}

impl Entry<'_> {
    fn id(&self) -> &str {
        match self {
            Entry::Comment(_, comment) => &comment.id,
            Entry::Event(event) => &event.id,
            Entry::Question(question) => &question.id,
        }
    }
}

/// `entries` with each of `questions`, oldest first, where it was asked: their
/// ids come from the clock the comments' do.
pub(super) fn with_questions<'a>(
    entries: Vec<Entry<'a>>,
    questions: impl Iterator<Item = &'a QuestionDto>,
) -> Vec<Entry<'a>> {
    let mut questions = questions.peekable();
    let mut merged = Vec::with_capacity(entries.len());
    for entry in entries {
        while let Some(question) = questions.next_if(|question| question.id.as_str() < entry.id()) {
            merged.push(Entry::Question(question));
        }
        merged.push(entry);
    }
    merged.extend(questions.map(Entry::Question));
    merged
}

/// Both threads are sorted by their key, which is chronological and drawn
/// from the same clock format, so a plain merge keeps the order. On a tie
/// the comment goes first.
pub(super) fn merge<'a>(comments: &'a [IssueCommentDto], events: &'a [IssueEventDto]) -> Vec<Entry<'a>> {
    let mut entries = Vec::with_capacity(comments.len() + events.len());
    let mut comments = comments.iter().enumerate().peekable();
    let mut events = events.iter().peekable();
    loop {
        let take_comment = match (comments.peek(), events.peek()) {
            (Some((_, comment)), Some(event)) => comment.id <= event.id,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_comment {
            if let Some((i, comment)) = comments.next() {
                entries.push(Entry::Comment(i, comment));
            }
        } else if let Some(event) = events.next() {
            entries.push(Entry::Event(event));
        }
    }
    entries
}

fn issue_link(repo_name: &str, number: u64) -> Html {
    html! { a href=(repo_link(repo_name, "issue", "").number(number).to_string()) { "#" (number) } }
}

fn merge_request_link(repo_name: &str, number: u64) -> Html {
    html! { a href=(repo_link(repo_name, "merge", "").number(number).to_string()) { "!" (number) } }
}

fn optional_issue(repo_name: &str, number: Option<u64>, locale: Locale) -> Html {
    match number {
        Some(number) => issue_link(repo_name, number),
        None => html! { (t::event_none_value(locale)) },
    }
}

fn change(from: Html, to: Html) -> Html {
    html! { (from) " → " (to) }
}

fn optional_text(value: Option<&str>, locale: Locale) -> Html {
    match value {
        Some(value) => html! { code { (value) } },
        None => html! { (t::event_none_value(locale)) },
    }
}

fn optional_minutes(value: Option<u32>, locale: Locale) -> Html {
    match value {
        Some(minutes) => html! { (t::duration(u64::from(minutes))) },
        None => html! { (t::event_none_value(locale)) },
    }
}

fn describe(kind: &IssueEventKindDto, repo_name: &str, locale: Locale) -> Html {
    use IssueEventKindDto as K;
    html! {
        @match kind {
            K::Renamed { from, to } => {
                (t::event_renamed(locale)) " " (change(html! { code { (from) } }, html! { code { (to) } }))
            }
            K::Labeled { label } => { (t::event_labeled(locale)) " " code { (label) } }
            K::Unlabeled { label } => { (t::event_unlabeled(locale)) " " code { (label) } }
            K::Assigned { user } => { (t::event_assigned(locale)) " " (user_link(user)) }
            K::Unassigned { user } => { (t::event_unassigned(locale)) " " (user_link(user)) }
            K::MilestoneChanged { from, to } => {
                (t::event_milestone_changed(locale)) " "
                (change(
                    html! { @if let Some(n) = from { "#" (n) } @else { (t::event_none_value(locale)) } },
                    html! { @if let Some(n) = to { "#" (n) } @else { (t::event_none_value(locale)) } },
                ))
            }
            K::PriorityChanged { from, to } => {
                (t::event_priority_changed(locale)) " "
                (change(optional_text(from.as_deref(), locale), optional_text(to.as_deref(), locale)))
            }
            K::KindChanged { from, to } => {
                (t::event_kind_changed(locale)) " "
                (change(optional_text(from.as_deref(), locale), optional_text(to.as_deref(), locale)))
            }
            K::EstimateChanged { from, to } => {
                (t::event_estimate_changed(locale)) " "
                (change(
                    html! { @if let Some(n) = from { (n) } @else { (t::event_none_value(locale)) } },
                    html! { @if let Some(n) = to { (n) } @else { (t::event_none_value(locale)) } },
                ))
            }
            K::TimeEstimateChanged { from, to } => {
                (t::event_time_estimate_changed(locale)) " "
                (change(optional_minutes(*from, locale), optional_minutes(*to, locale)))
            }
            K::Closed { state } => { (t::event_closed(locale)) " " code { (state) } }
            K::ClosedByMergeRequest { number } => {
                (t::event_closed_by_merge_request(locale)) " " (merge_request_link(repo_name, *number))
            }
            K::ReferencedByMergeRequest { number } => {
                (t::event_referenced_by_merge_request(locale)) " " (merge_request_link(repo_name, *number))
            }
            K::Reopened { state } => { (t::event_reopened(locale)) " " code { (state) } }
            K::StateChanged { from, to } => {
                (t::event_state_changed(locale)) " " (change(html! { code { (from) } }, html! { code { (to) } }))
            }
            K::ParentChanged { from, to } => {
                (t::event_parent_changed(locale)) " "
                (change(optional_issue(repo_name, *from, locale), optional_issue(repo_name, *to, locale)))
            }
            K::BlocksAdded { issue } => { (t::event_blocks_added(locale)) " " (issue_link(repo_name, *issue)) }
            K::BlocksRemoved { issue } => { (t::event_blocks_removed(locale)) " " (issue_link(repo_name, *issue)) }
            K::BlockedByAdded { issue } => { (t::event_blocked_by_added(locale)) " " (issue_link(repo_name, *issue)) }
            K::BlockedByRemoved { issue } => {
                (t::event_blocked_by_removed(locale)) " " (issue_link(repo_name, *issue))
            }
            K::RelatedAdded { issue } => { (t::event_related_added(locale)) " " (issue_link(repo_name, *issue)) }
            K::RelatedRemoved { issue } => { (t::event_related_removed(locale)) " " (issue_link(repo_name, *issue)) }
            K::MergeRequestLinked { number, closes } => {
                (t::event_merge_request_linked(locale)) " " (merge_request_link(repo_name, *number))
                @if *closes { " " (t::event_merge_request_linked_closing(locale)) }
            }
            K::MergeRequestUnlinked { number } => {
                (t::event_merge_request_unlinked(locale)) " " (merge_request_link(repo_name, *number))
            }
            K::Locked => { (t::event_locked(locale)) }
            K::Unlocked => { (t::event_unlocked(locale)) }
            K::Pinned => { (t::event_pinned(locale)) }
            K::Unpinned => { (t::event_unpinned(locale)) }
            K::MadeConfidential => { (t::event_made_confidential(locale)) }
            K::MadePublic => { (t::event_made_public(locale)) }
            K::Unknown => { (t::event_changed(locale)) }
        }
    }
}

fn user_link(user: &str) -> Html {
    html! { a href=(format!("/_profile/{}", url_encode(user))) { (user) } }
}

/// A comment, or the events that came one after another between two.
pub(super) enum Group<'a> {
    Comment(usize, &'a IssueCommentDto),
    Events(Vec<&'a IssueEventDto>),
    Question(&'a QuestionDto),
}

pub(super) fn group<'a>(entries: Vec<Entry<'a>>) -> Vec<Group<'a>> {
    let mut groups = Vec::with_capacity(entries.len());
    for entry in entries {
        match (entry, groups.last_mut()) {
            (Entry::Event(event), Some(Group::Events(run))) => run.push(event),
            (Entry::Event(event), _) => groups.push(Group::Events(vec![event])),
            (Entry::Comment(i, comment), _) => groups.push(Group::Comment(i, comment)),
            (Entry::Question(question), _) => groups.push(Group::Question(question)),
        }
    }
    groups
}

/// The longest run of events shown unfolded.
const UNFOLDED_RUN: usize = 3;

/// One line each; a longer run folds under a count, naming who made it when
/// it was one person.
pub(super) fn render_events(run: &[&IssueEventDto], repo_name: &str, locale: Locale) -> Html {
    let lines = html! { @for event in run { (render_event(event, repo_name, locale)) } };
    let Some(last) = run.last().filter(|_| run.len() > UNFOLDED_RUN) else {
        return lines;
    };
    let actor = last
        .actor
        .as_deref()
        .filter(|actor| run.iter().all(|event| event.actor.as_deref() == Some(*actor)));
    html! {
        details class="event-run" {
            summary {
                @match actor {
                    Some(actor) => (t::events_run_by(locale, actor, run.len())),
                    None => (t::events_run(locale, run.len())),
                }
                " · " (when::time(&last.created_at, locale))
            }
            (lines)
        }
    }
}

fn render_event(event: &IssueEventDto, repo_name: &str, locale: Locale) -> Html {
    html! {
        div class="issue-event" id=(format!("issue-event-{}", event.id)) {
            p class="muted" {
                @match &event.actor {
                    Some(actor) => strong { (user_link(actor)) },
                    None => strong { (t::event_unknown_actor(locale)) },
                }
                " " (describe(&event.kind, repo_name, locale)) " · " (when::time(&event.created_at, locale))
            }
        }
    }
}
