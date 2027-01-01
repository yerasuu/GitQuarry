//! Which issues of a repo have questions waiting, for the marks in the list and
//! the board and for the list's "with questions for me" filter.

use crate::webui::{AppError, tracker_client};
use gitquarry_core::app::TrackerLink;
use gitquarry_core::auth::entities::User;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::questions as t;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{QuestionStateFilter, QuestionsQuery, Viewer};
use maud::{Html, html};
use std::collections::HashMap;

/// Pages of the repo's questions read for one view by somebody signed in.
/// Tracker reads up to about a thousand questions for each, and anybody can ask
/// for a view of a public repo, so somebody who isn't gets a single one.
const MAX_PAGES: usize = 10;

#[derive(Default)]
struct Waiting {
    open: usize,
    /// One of them is put to the reader.
    for_reader: bool,
}

/// The open questions of a repo, by issue.
#[derive(Default)]
pub(in crate::webui::repo) struct PendingQuestions {
    by_issue: HashMap<u64, Waiting>,
    /// There were more pages than were read.
    pub partial: bool,
}

impl PendingQuestions {
    /// Those on the issues `viewer` sees, marking the ones put to `reader`.
    pub(in crate::webui::repo) async fn read(
        tracker: &TrackerLink,
        uid: &Uid,
        viewer: &Viewer,
        reader: Option<&User>,
    ) -> Result<Self, AppError> {
        Self::walk(tracker, uid, viewer, reader, None).await
    }

    /// Only those put to `reader`.
    pub(super) async fn put_to(
        tracker: &TrackerLink,
        uid: &Uid,
        viewer: &Viewer,
        reader: &User,
    ) -> Result<Self, AppError> {
        Self::walk(tracker, uid, viewer, Some(reader), Some(reader.uid.clone())).await
    }

    async fn walk(
        tracker: &TrackerLink,
        uid: &Uid,
        viewer: &Viewer,
        reader: Option<&User>,
        to: Option<Uid>,
    ) -> Result<Self, AppError> {
        let reader = reader.map(|user| &user.uid).filter(|uid| !uid.is_empty());
        let mut query = QuestionsQuery {
            to,
            state: Some(QuestionStateFilter::Open),
            ..QuestionsQuery::default()
        };
        let mut pending = Self::default();
        for _ in 0..reader.map_or(1, |_| MAX_PAGES) {
            let page = tracker_client::repo_questions(tracker, uid, viewer, &query)
                .await
                .map_err(tracker_client::app_error)?;
            for question in page.items {
                let waiting = pending.by_issue.entry(question.issue).or_default();
                waiting.open += 1;
                waiting.for_reader |= reader == Some(&question.to.uid);
            }
            query.after = page.next;
            if query.after.is_none() {
                return Ok(pending);
            }
        }
        pending.partial = true;
        Ok(pending)
    }

    pub(super) fn issues(&self) -> Vec<u64> {
        self.by_issue.keys().copied().collect()
    }

    /// Nothing for an issue with no question waiting.
    pub(in crate::webui::repo) fn badge(&self, number: u64, locale: Locale) -> Html {
        html! {
            @if let Some(waiting) = self.by_issue.get(&number) {
                @if waiting.for_reader {
                    " " span class="badge accent question-badge" { (t::for_you_badge(locale)) }
                } @else {
                    " " span class="badge question-badge" { (t::pending_badge(locale, waiting.open)) }
                }
            }
        }
    }

    pub(in crate::webui::repo) fn notice(&self, locale: Locale) -> Html {
        html! {
            @if self.partial {
                p class="muted" id="questions-partial" { (t::partial_notice(locale)) }
            }
        }
    }
}
