//! The questions on the issue page: the open ones in their own block above the
//! thread, with the forms to act on them, and the closed ones as entries of it.
//! Their texts are stored as typed and are no markdown, so they are only ever
//! escaped.

use super::super::when;
use crate::webui::PreEscaped;
use crate::webui::flash::kept;
use crate::webui::repo::components::unreadable_notice;
use gitquarry_core::auth::entities::User;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::questions as t;
use gitquarry_wire::tracker::{MAX_QUESTION_BYTES, QuestionDto, QuestionPersonDto, QuestionStateDto};
use maud::{Html, html};

pub(super) struct Questions<'a> {
    /// Every question of the issue, oldest first.
    pub questions: &'a [QuestionDto],
    pub unreadable: usize,
    /// `None` also on an archived repo, which takes no write.
    pub writer: Option<&'a User>,
    pub is_moderator: bool,
    pub locked: bool,
    /// Whether [`Self::writer`] files questions here: a moderator, or whoever
    /// opened the issue or is assigned to it.
    pub takes_part: bool,
    pub number: u64,
    pub repo_name: &'a str,
    pub csrf_html: &'a str,
    pub locale: Locale,
}

impl Questions<'_> {
    /// Whether the writer is the account `person` names, by uid alone: a name
    /// passes to whoever takes it after its account is deleted.
    fn writer_is(&self, person: &QuestionPersonDto) -> bool {
        self.writer
            .is_some_and(|user| !user.uid.is_empty() && user.uid == person.uid)
    }

    /// A locked issue takes what is said from moderators alone.
    fn may_speak(&self) -> bool {
        !self.locked || self.is_moderator
    }

    pub(super) fn render(&self) -> Html {
        let locale = self.locale;
        let open: Vec<&QuestionDto> = self
            .questions
            .iter()
            .filter(|question| question.state == QuestionStateDto::Open)
            .collect();
        let can_ask = self.writer.is_some() && self.takes_part && self.may_speak();
        html! {
            @if !open.is_empty() || self.unreadable > 0 || can_ask {
                section id="issue-questions" {
                    @if !open.is_empty() || self.unreadable > 0 {
                        h3 class="subhead" { (t::heading(locale)) }
                    }
                    (unreadable_notice(self.unreadable, t::unreadable_warning, locale))
                    @for question in open {
                        (self.open(question))
                    }
                    @if can_ask {
                        (self.ask_form())
                    }
                }
            }
        }
    }

    fn meta(&self, question: &QuestionDto) -> Html {
        html! {
            p class="comment-meta" {
                strong { (question.asked_by.username) } " " (t::asked(self.locale)) " "
                strong { (question.to.username) } " " (when::time(&question.created_at, self.locale))
                @if question.recipient_has_access == Some(false) {
                    " " span class="badge warn" title=(t::no_access_hint(self.locale)) { (t::no_access_badge(self.locale)) }
                }
            }
        }
    }

    /// A question that is answered or withdrawn, as the thread shows it.
    pub(super) fn closed(&self, question: &QuestionDto) -> Html {
        let locale = self.locale;
        html! {
            article class="comment question" id=(format!("question-{}", question.id)) {
                (self.meta(question))
                div class="comment-body" {
                    p class="question-text" { (question.body) }
                    @match &question.state {
                        QuestionStateDto::Answered { body, at } => {
                            p class="muted" {
                                strong { (question.to.username) } " " (t::answered(locale)) " " (when::time(at, locale))
                            }
                            p class="question-text" { (body) }
                        }
                        QuestionStateDto::Withdrawn { by, at } => {
                            p class="muted" {
                                strong { (by.username) } " " (t::withdrew(locale)) " " (when::time(at, locale))
                            }
                        }
                        QuestionStateDto::Open | QuestionStateDto::Unknown => {}
                    }
                }
            }
        }
    }

    fn open(&self, question: &QuestionDto) -> Html {
        let locale = self.locale;
        let id = &question.id;
        let can_answer = self.writer_is(&question.to) && self.may_speak();
        let can_withdraw = self.writer.is_some() && (self.is_moderator || self.writer_is(&question.asked_by));
        let can_reassign = self.writer.is_some() && self.is_moderator;
        let typed = kept(&format!("answer_{id}"));
        let passing_to = kept(&format!("reassign_{id}"));
        html! {
            article class="comment question" id=(format!("question-{id}")) {
                (self.meta(question))
                div class="comment-body" {
                    p class="question-text" { (question.body) }
                    @if can_answer {
                        form method="post" action="/_issues/questions/answer" data-keep=(format!("question-answer-{id}")) {
                            (self.fields(id))
                            label for=(format!("answer-{id}")) { (t::answer_label(locale)) }
                            textarea id=(format!("answer-{id}")) name="body" rows="3" maxlength=(MAX_QUESTION_BYTES) required {
                                (typed.unwrap_or_default())
                            }
                            p { button type="submit" { (t::answer_button(locale)) } }
                        }
                    }
                    @if can_reassign {
                        details class="question-reassign" open[passing_to.is_some()] {
                            summary { (t::reassign_summary(locale)) }
                            form method="post" action="/_issues/questions/reassign" class="subtask-form" {
                                (self.fields(id))
                                label for=(format!("reassign-{id}")) { (t::recipient_label(locale)) }
                                input type="text" id=(format!("reassign-{id}")) name="to" value=[passing_to] required;
                                button type="submit" class="secondary" { (t::reassign_button(locale)) }
                            }
                        }
                    }
                    @if can_withdraw {
                        form method="post" action="/_issues/questions/withdraw" data-confirm=(t::withdraw_confirm(locale)) {
                            (self.fields(id))
                            p { button type="submit" class="secondary" { (t::withdraw_button(locale)) } }
                        }
                    }
                }
            }
        }
    }

    fn fields(&self, id: &str) -> Html {
        html! {
            (PreEscaped(self.csrf_html))
            input type="hidden" name="repo" value=(self.repo_name);
            input type="hidden" name="number" value=(self.number);
            input type="hidden" name="question_id" value=(id);
        }
    }

    fn ask_form(&self) -> Html {
        let locale = self.locale;
        let (to, body) = (kept("question_to"), kept("question_body"));
        html! {
            details class="question-ask" open[to.is_some()] data-keep="question-ask" {
                summary { (t::ask_summary(locale)) }
                form method="post" action="/_issues/questions/ask" {
                    (PreEscaped(self.csrf_html))
                    input type="hidden" name="repo" value=(self.repo_name);
                    input type="hidden" name="number" value=(self.number);
                    label for="question-to" { (t::recipient_label(locale)) }
                    input type="text" id="question-to" name="to" value=[to] required;
                    label for="question-body" { (t::question_label(locale)) }
                    textarea id="question-body" name="body" rows="3" maxlength=(MAX_QUESTION_BYTES) required {
                        (body.unwrap_or_default())
                    }
                    p { button type="submit" { (t::ask_button(locale)) } }
                }
            }
        }
    }
}
