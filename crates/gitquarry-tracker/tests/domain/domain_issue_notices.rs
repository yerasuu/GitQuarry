//! What tracker asks core to tell people of, and who follows an issue from then
//! on. Who may be told is core's to decide and is tested there.

use crate::common;
use common::{FakeCore, test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_test_support::background_done;
use gitquarry_tracker::domain::issue::{
    self, CommentEdit, CommentRef, IssueChange, IssueEdit, Requester, add_comment, create, edit_comment,
};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_questions::Person;
use gitquarry_tracker::storage::issue_subscribers;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{MAX_ISSUE_SUBSCRIBERS, NamedAccount, NoticeReason, Viewer};
use std::sync::Arc;
use std::sync::atomic::Ordering;

struct World {
    _dir: tempfile::TempDir,
    state: Arc<TrackerState>,
    fake: FakeCore,
    target: TrackerTarget,
}

/// Issue 1, filed by alice with `body`; she, bob and carol have accounts.
async fn world(body: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    for name in ["alice", "bob", "carol"] {
        let account = NamedAccount {
            uid: Uid::new(),
            created_at: Some("2026-01-01T00:00:00Z".to_string()),
            vouched_since: None,
        };
        fake.accounts.lock().unwrap().insert(name.to_string(), account);
        fake.users.lock().unwrap().insert(name.to_string());
    }
    let target = test_target();
    create(&state, &target, "Title", body, "alice").await.unwrap();
    let w = World {
        _dir: dir,
        state,
        fake,
        target,
    };
    background_done(&w.state).await;
    w
}

impl World {
    /// Whom core was asked to tell since the last call, one request after another.
    async fn asked(&self) -> Vec<(String, NoticeReason)> {
        background_done(&self.state).await;
        let requests = std::mem::take(&mut *self.fake.notices.lock().unwrap());
        requests
            .into_iter()
            .flat_map(|request| request.recipients)
            .map(|recipient| (recipient.username, recipient.reason))
            .collect()
    }

    async fn comment(&self, by: &str, body: &str) -> String {
        let public = Viewer::public();
        let added = add_comment(&self.state, &self.target, &public, 1, by, body, Locale::En).await;
        added.unwrap().0
    }

    async fn subscribers(&self) -> Vec<String> {
        background_done(&self.state).await;
        let (backend, cipher) = (self.state.backend.as_ref(), &self.state.cipher);
        let found = issue_subscribers::get(backend, cipher, &self.target.uid, 1).await;
        found
            .unwrap()
            .accounts
            .into_iter()
            .map(|person| person.username)
            .collect()
    }
}

fn told(name: &str, reason: NoticeReason) -> (String, NoticeReason) {
    (name.to_string(), reason)
}

#[tokio::test]
async fn an_issue_that_concerns_nobody_else_asks_core_for_nothing() {
    for body in ["", "just text", "@alice herself"] {
        let w = world(body).await;
        assert!(w.asked().await.is_empty(), "{body}");
        assert!(w.subscribers().await.is_empty(), "{body}");
    }
}

#[tokio::test]
async fn an_edit_tells_only_who_it_adds() {
    let w = world("@bob").await;
    assert_eq!(w.asked().await, [told("bob", NoticeReason::Mentioned)]);
    let edit = async |body: &str, assignees: &str| {
        let edit = IssueEdit {
            actor: "alice",
            title: "Title",
            body,
            labels_csv: "",
            assignees_csv: assignees,
            milestone: None,
            fields: Default::default(),
            expected_version: None,
        };
        let edited = issue::edit(&w.state, &w.target, &Viewer::public(), 1, edit, Locale::En).await;
        assert_eq!(edited.unwrap(), s3db::Cas::Ok);
    };
    edit("@bob @carol", "bob").await;
    assert_eq!(
        w.asked().await,
        [
            told("bob", NoticeReason::Assigned),
            told("carol", NoticeReason::Mentioned)
        ]
    );
    edit("@bob and @carol", "bob").await;
    assert!(w.asked().await.is_empty());
    let change = IssueChange::SetEstimate(Some(3));
    let changed = issue::change(&w.state, &w.target, &Viewer::public(), 1, "alice", change, Locale::En).await;
    assert_eq!(changed.unwrap(), s3db::Cas::Ok);
    assert!(w.asked().await.is_empty());
}

#[tokio::test]
async fn a_comment_is_for_who_follows_the_issue_and_its_edit_for_who_it_adds() {
    let w = world("").await;
    let id = w.comment("bob", "@carol").await;
    let commented = NoticeReason::Commented;
    assert_eq!(
        w.asked().await,
        [told("carol", NoticeReason::Mentioned), told("alice", commented)]
    );
    assert_eq!(w.subscribers().await, ["carol", "bob"]);

    w.comment("alice", "thanks").await;
    assert_eq!(
        w.asked().await,
        [
            told("alice", commented),
            told("carol", commented),
            told("bob", commented)
        ]
    );

    let bob = w.fake.accounts.lock().unwrap()["bob"].uid.clone();
    let actor = Requester {
        username: "bob",
        uid: Some(&bob),
        is_moderator: false,
    };
    let edit = CommentEdit {
        body: "@carol @alice",
        expected_version: None,
    };
    let at = CommentRef { issue: 1, id: &id };
    // Its comment carries no uid, and the account is older than it.
    let edited = edit_comment(&w.state, &w.target, &Viewer::public(), at, actor, edit, Locale::En).await;
    assert_eq!(edited.unwrap(), s3db::Cas::Ok);
    assert_eq!(w.asked().await, [told("alice", NoticeReason::Mentioned)]);
}

/// Core is who knows that a mentioned name is an account which reads the issue.
#[tokio::test]
async fn who_core_does_not_tell_is_not_subscribed() {
    let w = world("").await;
    w.comment("bob", "@nobody").await;
    assert_eq!(w.subscribers().await, ["bob"]);
}

#[tokio::test]
async fn a_core_that_refuses_the_notice_does_not_fail_the_write() {
    let w = world("").await;
    w.fake.refuses_notices.store(true, Ordering::SeqCst);
    w.comment("bob", "@carol").await;
    assert!(w.asked().await.is_empty());
    let thread = issue::list_comments_unfiltered(&w.state, &w.target, 1).await.unwrap();
    assert_eq!(thread.len(), 1);
}

#[tokio::test]
async fn subscribers_are_kept_once_and_up_to_a_limit() {
    let w = world("").await;
    let (backend, cipher) = (w.state.backend.as_ref(), &w.state.cipher);
    let person = |uid: Uid, username: &str| Person {
        username: username.to_string(),
        uid,
    };
    let same = person(Uid::new(), "same");
    let nobody = person(Uid::default(), "nobody");
    let some = [same.clone(), same.clone(), nobody];
    let uid = &w.target.uid;
    issue_subscribers::add(backend, cipher, uid, 1, &some).await.unwrap();
    assert_eq!(w.subscribers().await, ["same"]);
    let many: Vec<Person> = (0..=MAX_ISSUE_SUBSCRIBERS)
        .map(|_| person(Uid::new(), "more"))
        .collect();
    issue_subscribers::add(backend, cipher, uid, 1, &many).await.unwrap();
    assert_eq!(w.subscribers().await.len(), MAX_ISSUE_SUBSCRIBERS);
}
