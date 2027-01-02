//! Tells core whom a write on an issue concerns, and subscribes whoever joins it.
//!
//! All of it happens after the write and apart from its answer: how long it takes
//! depends on who has an account and may read the issue, which whoever mentions
//! them must not learn. For the same reason nothing of it is ever answered, only
//! logged, and a failure loses the notice and never the write.

use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_questions::Person;
use crate::storage::issue_subscribers::{self, Subscribers};
use crate::storage::issues::{self, IssueMeta};
use anyhow::Result;
use gitquarry_wire::mentions::mentioned_users;
use gitquarry_wire::tracker::{NoticeReason, NoticeRecipient, NoticesRequest};
use gitquarry_wire::{Uid, without_contents};
use std::collections::BTreeSet;

/// What a write has that somebody may want to know of.
#[derive(Debug, Default)]
pub(super) struct News {
    /// The assignees it added.
    assigned: Vec<String>,
    /// The names it mentions and the text it replaces didn't.
    mentioned: BTreeSet<String>,
    /// Whether it is for everybody who follows the issue, whoever did it being
    /// one of them from then on.
    comment: bool,
    /// Whoever was just asked something, or whose question was just answered.
    question: Option<(Person, NoticeReason)>,
}

impl News {
    /// Of `after` over `before`, the default for an issue just filed.
    pub(super) fn of_issue(before: &IssueMeta, after: &IssueMeta) -> Self {
        News {
            assigned: after
                .assignees
                .iter()
                .filter(|name| !before.assignees.contains(name))
                .cloned()
                .collect(),
            ..Self::of_comment_edit(&before.body, &after.body)
        }
    }

    pub(super) fn of_comment(body: &str) -> Self {
        News {
            comment: true,
            ..Self::of_comment_edit("", body)
        }
    }

    pub(super) fn of_comment_edit(before: &str, after: &str) -> Self {
        let mut mentioned = mentioned_users(after);
        if !mentioned.is_empty() {
            let old = mentioned_users(before);
            mentioned.retain(|name| !old.contains(name));
        }
        News {
            mentioned,
            ..News::default()
        }
    }

    /// Of a question put or passed on to `to`.
    pub(super) fn of_question(to: &Person) -> Self {
        News {
            question: Some((to.clone(), NoticeReason::Asked)),
            ..News::default()
        }
    }

    /// Of the answer to a question of `asked_by`.
    pub(super) fn of_answer(asked_by: &Person) -> Self {
        News {
            question: Some((asked_by.clone(), NoticeReason::Answered)),
            ..News::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.assigned.is_empty() && self.mentioned.is_empty() && !self.comment && self.question.is_none()
    }
}

/// Starts telling of `news` on issue `number`, once the write that made it is
/// stored. `actor` is who did it, with their uid if it is known. A drain waits for
/// what was started.
pub(super) fn announce(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    (actor, actor_uid): (&str, Option<&Uid>),
    news: News,
) {
    if news.is_empty() {
        return;
    }
    let (owned, target) = (state.clone(), target.clone());
    let actor = Person {
        username: actor.to_string(),
        uid: actor_uid.cloned().unwrap_or_default(),
    };
    state.background.spawn(async move {
        if let Err(e) = tell(&owned, &target, number, actor, news).await {
            tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number,
                error = %without_contents(&e), "couldn't tell people of what happened on an issue");
        }
    });
}

async fn tell(state: &TrackerState, target: &TrackerTarget, number: u64, mut actor: Person, news: News) -> Result<()> {
    let (backend, cipher, uid) = (state.backend.as_ref(), &state.cipher, &target.uid);
    // As it is now: it may have been marked as confidential since the write.
    let (Some(issue), _etag) = issues::get_issue_unfiltered(backend, cipher, uid, number).await? else {
        return Ok(());
    };
    let followers = if news.comment {
        issue_subscribers::get(backend, cipher, uid, number).await?
    } else {
        Subscribers::default()
    };
    let recipients = recipients(&issue, &news, followers.accounts);
    let notified = if recipients.iter().all(|recipient| recipient.username == actor.username) {
        Vec::new()
    } else {
        let request = NoticesRequest {
            repo_uid: uid.clone(),
            number,
            confidential: issue.confidential,
            readers: issue.readers.clone(),
            actor: actor.username.clone(),
            recipients,
            muted: followers.muted,
        };
        state.core.notify(&request).await?
    };
    // Only who core says may read the issue: mentioning somebody gives them nothing.
    let mut joining: Vec<Person> = notified
        .into_iter()
        .filter(|account| news.mentioned.contains(&account.username))
        .map(|account| Person {
            username: account.username,
            uid: account.uid,
        })
        .collect();
    if news.comment {
        if actor.uid.is_empty()
            && let Some(account) = state.core.account(&actor.username).await?
        {
            actor.uid = account.uid;
        }
        joining.push(actor);
    }
    issue_subscribers::add(backend, cipher, uid, number, &joining).await
}

/// Everybody `news` is for, whoever made it included and whether or not they may
/// read the issue, somebody it concerns twice twice.
fn recipients(issue: &IssueMeta, news: &News, subscribers: Vec<Person>) -> Vec<NoticeRecipient> {
    let assigned = news
        .assigned
        .iter()
        // Without a uid there was no such account when they were assigned.
        .filter_map(|name| Some((name, issue.assignee_uids.get(name)?)))
        .map(|(name, uid)| NoticeRecipient {
            username: name.clone(),
            uid: Some(uid.clone()),
            signed_at: None,
            reason: NoticeReason::Assigned,
        });
    let mentioned = news.mentioned.iter().map(|name| NoticeRecipient {
        username: name.clone(),
        uid: None,
        signed_at: None,
        reason: NoticeReason::Mentioned,
    });
    let question = news.question.iter().map(|(person, reason)| NoticeRecipient {
        username: person.username.clone(),
        uid: Some(person.uid.clone()),
        signed_at: None,
        reason: *reason,
    });
    let mut recipients: Vec<NoticeRecipient> = assigned.chain(mentioned).chain(question).collect();
    if news.comment {
        recipients.extend(issue.participants().map(|signature| NoticeRecipient {
            username: signature.username.to_string(),
            uid: signature.uid.cloned(),
            signed_at: Some(signature.at.to_string()),
            reason: NoticeReason::Commented,
        }));
        recipients.extend(subscribers.into_iter().map(|person| NoticeRecipient {
            username: person.username,
            uid: Some(person.uid),
            signed_at: None,
            reason: NoticeReason::Commented,
        }));
    }
    recipients
}
