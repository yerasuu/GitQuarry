//! Comments and history on one thread, with a comment box at its end.

use super::super::{timeline, when};
use super::questions::Questions;
use crate::webui::PreEscaped;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::repo::composer;
use crate::webui::{icons, repo_link};
use gitquarry_core::auth::entities::User;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueCommentDto, IssueEventDto, IssueSummary, QuestionStateDto};
use maud::{Html, html};

pub(super) struct Activity<'a> {
    pub issue: &'a IssueSummary,
    pub comments: &'a [IssueCommentDto],
    /// Each comment's body rendered, in the order of `comments`.
    pub comment_htmls: &'a [String],
    /// `None` when the history could not be loaded.
    pub events: Option<&'a [IssueEventDto]>,
    pub partial: bool,
    pub unreadable: usize,
    pub comments_only: bool,
    /// The closed ones are entries of the thread.
    pub questions: &'a Questions<'a>,
    pub viewer: Option<&'a User>,
    pub can_comment: bool,
    pub can_moderate_comments: bool,
    pub repo_name: &'a str,
    pub csrf_html: &'a str,
    pub locale: Locale,
}

impl Activity<'_> {
    pub(super) fn render(&self) -> Html {
        let locale = self.locale;
        let page = repo_link(self.repo_name, "issue", "")
            .number(self.issue.number)
            .to_string();
        let filter = |active: bool, href: String, label: String| {
            html! {
                a href=(href) class=[active.then_some("active")] aria-current=[active.then_some("true")] { (label) }
            }
        };
        let events = if self.comments_only {
            &[][..]
        } else {
            self.events.unwrap_or_default()
        };
        let closed = self
            .questions
            .questions
            .iter()
            .filter(|question| question.state != QuestionStateDto::Open);
        let entries = timeline::with_questions(timeline::merge(self.comments, events), closed);
        html! {
            section id="issue-activity" {
                div class="activity-head" {
                    h3 class="subhead" { (t::activity_heading(locale)) }
                    (filter(!self.comments_only, format!("{page}#issue-activity"), t::activity_all(locale)))
                    (filter(
                        self.comments_only,
                        format!("{page}&activity=comments#issue-activity"),
                        t::activity_comments(locale, self.comments.len()),
                    ))
                }
                (unreadable_notice(self.unreadable, t::unreadable_thread_warning, locale))
                @if self.comments.is_empty() && self.unreadable == 0 {
                    p class="muted" { (t::no_comments_hint(locale)) }
                }
                @if !self.comments_only {
                    @if self.events.is_none() {
                        p class="muted" id="issue-events-unavailable" { (t::events_unavailable_hint(locale)) }
                    }
                    @if self.partial {
                        p class="muted" id="issue-events-partial" { (t::events_partial_hint(locale)) }
                    }
                }
                @for entry in timeline::group(entries) {
                    @match entry {
                        timeline::Group::Events(run) => (timeline::render_events(&run, self.repo_name, locale)),
                        timeline::Group::Comment(i, comment) => (self.comment(i, comment)),
                        timeline::Group::Question(question) => (self.questions.closed(question)),
                    }
                }
                @if !self.can_comment {
                    p class="alert alert-warn" id="issue-locked-notice" { (t::locked_comment_notice(locale)) }
                } @else if self.viewer.is_some() {
                    form method="post" action="/_issues/comment" data-shortcut="comment" data-keep="comment-form" {
                        (PreEscaped(self.csrf_html))
                        input type="hidden" name="repo" value=(self.repo_name);
                        input type="hidden" name="number" value=(self.issue.number);
                        label class="sr-only" for="comment-body" { (t::comment_body_label(locale)) }
                        (composer::composer_textarea("comment-body", "body", self.repo_name, ""))
                        p { button type="submit" { (t::comment_button(locale)) } }
                    }
                }
            }
        }
    }

    fn comment(&self, i: usize, comment: &IssueCommentDto) -> Html {
        let locale = self.locale;
        let is_author = self
            .viewer
            .is_some_and(|viewer| comment.signature().is_of(&viewer.account()));
        html! {
            article class="comment" id=(format!("comment-{}", comment.id)) data-keep=(format!("comment-{}", comment.id)) {
                p class="comment-meta" { strong { (comment.author) } " " (when::time(&comment.created_at, locale)) }
                @if is_author && self.can_comment {
                    details class="comment-edit" {
                        summary class="comment-action" title=(t::edit_comment_button(locale)) {
                            (icons::pencil())
                            span class="sr-only" { (t::edit_comment_button(locale)) }
                        }
                        form method="post" action="/_issues/comment/edit" {
                            (PreEscaped(self.csrf_html))
                            input type="hidden" name="repo" value=(self.repo_name);
                            input type="hidden" name="number" value=(self.issue.number);
                            input type="hidden" name="comment_id" value=(comment.id);
                            @if let Some(version) = &comment.version {
                                input type="hidden" name="version" value=(version);
                            }
                            label class="sr-only" for=(format!("comment-edit-body-{}", comment.id)) { (t::comment_body_label(locale)) }
                            (composer::composer_textarea(&format!("comment-edit-body-{}", comment.id), "body", self.repo_name, &comment.body))
                            p { button type="submit" { (t::save_button(locale)) } }
                        }
                    }
                }
                @if is_author || self.can_moderate_comments {
                    form method="post" action="/_issues/comment/delete" class="comment-delete" data-confirm=(t::delete_comment_confirm(locale)) {
                        (PreEscaped(self.csrf_html))
                        input type="hidden" name="repo" value=(self.repo_name);
                        input type="hidden" name="number" value=(self.issue.number);
                        input type="hidden" name="comment_id" value=(comment.id);
                        button type="submit" class="secondary comment-action" title=(t::delete_comment_button(locale)) {
                            (icons::trash())
                            span class="sr-only" { (t::delete_comment_button(locale)) }
                        }
                    }
                }
                div class="comment-body" { div class="readme plain" { (PreEscaped(&self.comment_htmls[i])) } }
            }
        }
    }
}
