//! Who is told of what happens on an issue: written through a real
//! `gitquarry-tracker`, decided and kept by core, and read back from its inboxes.

use gitquarry_config::CONFIDENTIAL_READER_FLOOR;
use gitquarry_core::auth::access::get_user;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::domain::inbox::{self, MAX_COUNTED, MAX_NOTICES, Notice, Unread};
use gitquarry_core::domain::repo;
use gitquarry_core::migrations::raise_reader_floor;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{TrackerFixture, account, background_done, tracker_fixture};
use gitquarry_tracker::domain::issue::questions::{self, Actor, QuestionRef};
use gitquarry_tracker::domain::issue::{self, IssueChange, NewIssue, Requester, subscription};
use gitquarry_tracker::state::TrackerTarget;
use gitquarry_tracker::storage::issue_questions::Person;
use gitquarry_tracker::storage::issue_subscribers;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{
    MAX_NOTICE_RECIPIENTS, NoticeReason, NoticeRecipient, NoticesRequest, Subscription, Viewer,
};
use std::sync::atomic::Ordering;

struct World {
    f: TrackerFixture,
    /// Files the issues and holds no role.
    alice: User,
    /// Reporter.
    bob: User,
    /// Developer, who sees every confidential issue.
    dev: User,
    stranger: User,
}

/// On the public `team/proj`.
async fn world() -> World {
    let f = tracker_fixture(&[("README.md", "hi\n")]).await;
    raise_reader_floor(f.ctx.backend().as_ref(), &f.ctx.cipher, CONFIDENTIAL_READER_FLOOR)
        .await
        .unwrap();
    let alice = account(&f.ctx, "alice", None).await;
    let bob = account(&f.ctx, "bob", None).await;
    let dev = account(&f.ctx, "dev", None).await;
    let stranger = account(&f.ctx, "stranger", None).await;
    let w = World {
        f,
        alice,
        bob,
        dev,
        stranger,
    };
    w.grant("bob", Some(Permission::Reporter)).await;
    w.grant("dev", Some(Permission::Developer)).await;
    w
}

impl World {
    async fn grant(&self, name: &str, permission: Option<Permission>) {
        let set = repo::set_permission(&self.f.ctx, &self.f.repo.uid, name, permission, Locale::En).await;
        assert_eq!(set.unwrap(), Cas::Ok);
    }

    /// Filed by alice.
    async fn file(&self, body: &str, confidential: bool) -> u64 {
        let new = NewIssue {
            title: "Title",
            body,
            author: "alice",
            author_uid: Some(&self.alice.uid),
            confidential,
            ..NewIssue::default()
        };
        let viewer = Viewer::account(self.alice.uid.clone(), false);
        let filed = issue::create_issue(&self.f.tracker, &self.f.target, &viewer, new, Locale::En).await;
        background_done(&self.f.tracker).await;
        filed.unwrap().number
    }

    async fn comment(&self, number: u64, by: &User, body: &str) {
        let commenter = Requester {
            username: &by.username,
            uid: Some(&by.uid),
            is_moderator: false,
        };
        let sees = Viewer::account(by.uid.clone(), true);
        let (state, target) = (&self.f.tracker, &self.f.target);
        let added = issue::add_comment_as(state, target, &sees, number, commenter, body, Locale::En).await;
        added.unwrap();
        background_done(state).await;
    }

    /// By `by`, a developer if `is_moderator`; gives the question's id.
    async fn ask(&self, number: u64, (by, is_moderator): (&User, bool), to: &User) -> String {
        let sees = Viewer::account(by.uid.clone(), is_moderator);
        let (state, target) = (&self.f.tracker, &self.f.target);
        let (actor, said) = (actor(by, is_moderator), (to.username.as_str(), "Which one?"));
        let asked = questions::ask(state, target, &sees, number, &actor, said, Locale::En).await;
        background_done(state).await;
        asked.unwrap().key.id().to_string()
    }

    async fn answer(&self, issue: u64, id: &str, by: &User) {
        let sees = Viewer::account(by.uid.clone(), false);
        let (state, target) = (&self.f.tracker, &self.f.target);
        let at = QuestionRef { issue, id };
        let answered = questions::answer(state, target, &sees, at, &actor(by, false), "This", Locale::En).await;
        answered.unwrap();
        background_done(state).await;
    }

    async fn change(&self, number: u64, change: IssueChange<'_>) {
        let sees = Viewer::account(self.dev.uid.clone(), true);
        let (state, target) = (&self.f.tracker, &self.f.target);
        let changed = issue::change(state, target, &sees, number, "dev", change, Locale::En).await;
        assert_eq!(changed.unwrap(), Cas::Ok);
        background_done(state).await;
    }

    async fn publish(&self, number: u64) {
        let sees = Viewer::account(self.dev.uid.clone(), true);
        let seen = issue::get_versioned(&self.f.tracker, &self.f.target, &sees, number).await;
        let (_issue, version) = seen.unwrap().unwrap();
        let change = IssueChange::SetConfidential {
            confidential: false,
            confirmed: Some(&version),
        };
        self.change(number, change).await;
    }

    /// `of` with the grants it has now, as a session reads it on each request.
    async fn current(&self, of: &User) -> User {
        let (backend, cipher) = (self.f.ctx.backend(), &self.f.ctx.cipher);
        let (found, _etag) = get_user(backend.as_ref(), cipher, &of.username).await.unwrap();
        found.filter(|found| found.uid == of.uid).unwrap()
    }

    async fn notices(&self, of: &User) -> Vec<Notice> {
        let listed = inbox::list(&self.f.ctx, &self.current(of).await).await.unwrap();
        listed.into_iter().map(|readable| readable.notice).collect()
    }

    /// What `of` is told, after checking that the count says the same.
    async fn told(&self, of: &User) -> Vec<(u64, NoticeReason)> {
        let notices = self.notices(of).await;
        let unread = notices.iter().filter(|notice| !notice.read).count();
        assert_eq!(self.unread(of).await, counted(unread));
        notices.iter().map(|notice| (notice.number, notice.reason)).collect()
    }

    async fn unread(&self, of: &User) -> Unread {
        inbox::unread(&self.f.ctx, &self.current(of).await).await.unwrap()
    }

    /// As whoever sees every issue.
    async fn choose(&self, number: u64, by: &User, wanted: Subscription) {
        let person = Person {
            username: by.username.clone(),
            uid: by.uid.clone(),
        };
        let sees = Viewer::account(by.uid.clone(), true);
        let (state, target) = (&self.f.tracker, &self.f.target);
        subscription::set(state, target, &sees, number, (&person, wanted), false, Locale::En)
            .await
            .unwrap();
    }

    async fn subscribers(&self, number: u64) -> Vec<String> {
        let (backend, cipher) = (self.f.tracker.backend.as_ref(), &self.f.tracker.cipher);
        let found = issue_subscribers::get(backend, cipher, &self.f.repo.uid, number).await;
        let mut names: Vec<String> = found
            .unwrap()
            .accounts
            .into_iter()
            .map(|person| person.username)
            .collect();
        names.sort();
        names
    }

    fn request(&self, number: u64, recipients: Vec<NoticeRecipient>) -> NoticesRequest {
        NoticesRequest {
            repo_uid: self.f.repo.uid.clone(),
            number,
            confidential: false,
            readers: Vec::new(),
            actor: "dev".to_string(),
            recipients,
            muted: Vec::new(),
        }
    }

    async fn inbox_is_stored(&self, of: &Uid) -> bool {
        let key = format!(".conf/inbox/{of}.json");
        let (_body, etag) = self.f.ctx.backend().get_uncached(&key).await.unwrap();
        etag.is_some()
    }
}

fn actor(of: &User, is_moderator: bool) -> Actor {
    Actor {
        person: Person {
            username: of.username.clone(),
            uid: of.uid.clone(),
        },
        is_moderator,
    }
}

/// What is told of `unread` notices.
fn counted(unread: usize) -> Unread {
    Unread {
        count: unread.min(MAX_COUNTED),
        has_more: unread > MAX_COUNTED,
    }
}

fn recipient(username: &str, reason: NoticeReason) -> NoticeRecipient {
    NoticeRecipient {
        username: username.to_string(),
        uid: None,
        signed_at: None,
        reason,
    }
}

#[tokio::test]
async fn a_mention_an_assignment_and_a_comment_each_reach_whom_they_concern() {
    let w = world().await;
    let number = w.file("@bob and @alice, not @nobody", false).await;
    assert_eq!(w.told(&w.bob).await, [(number, NoticeReason::Mentioned)]);
    assert!(w.told(&w.alice).await.is_empty(), "told of what she wrote");
    assert!(w.told(&w.dev).await.is_empty());

    w.change(number, IssueChange::SetAssignees(&["bob".to_string()])).await;
    assert_eq!(w.told(&w.bob).await, [(number, NoticeReason::Assigned)]);

    w.comment(number, &w.dev, "done").await;
    assert_eq!(w.told(&w.alice).await, [(number, NoticeReason::Commented)]);
    assert_eq!(
        w.told(&w.bob).await,
        [(number, NoticeReason::Assigned)],
        "the strongest unread reason was lost"
    );

    // Having commented, dev follows it now.
    w.comment(number, &w.stranger, "me too").await;
    assert_eq!(w.told(&w.dev).await, [(number, NoticeReason::Commented)]);
    assert!(w.told(&w.stranger).await.is_empty());

    let first = inbox::list(&w.f.ctx, &w.bob).await.unwrap().remove(0);
    assert_eq!((first.repo_name.as_str(), first.title.as_str()), ("team/proj", "Title"));
}

#[tokio::test]
async fn a_confidential_issue_is_only_told_to_who_sees_it() {
    let w = world().await;
    let number = w.file("@bob @dev @stranger", true).await;
    assert_eq!(w.told(&w.dev).await, [(number, NoticeReason::Mentioned)]);
    w.comment(number, &w.dev, "@bob again").await;
    assert_eq!(w.told(&w.alice).await, [(number, NoticeReason::Commented)]);
    for outsider in [&w.bob, &w.stranger] {
        assert!(w.told(outsider).await.is_empty());
        assert!(!w.inbox_is_stored(&outsider.uid).await);
    }
    assert_eq!(w.subscribers(number).await, ["dev"]);

    // Being mentioned while it was confidential subscribed nobody to it.
    w.publish(number).await;
    w.comment(number, &w.dev, "public now").await;
    assert!(w.told(&w.bob).await.is_empty());
}

#[tokio::test]
async fn a_notice_and_its_count_go_with_the_access_and_come_back_with_it() {
    let w = world().await;
    let first = w.file("@bob", false).await;
    let second = w.file("@bob", false).await;
    let reason = NoticeReason::Mentioned;
    assert_eq!(w.told(&w.bob).await, [(second, reason), (first, reason)]);

    let mark = IssueChange::SetConfidential {
        confidential: true,
        confirmed: None,
    };
    w.change(first, mark).await;
    assert_eq!(w.told(&w.bob).await, [(second, reason)]);
    w.publish(first).await;
    assert_eq!(w.told(&w.bob).await, [(second, reason), (first, reason)]);

    repo::delete(&w.f.ctx, &w.f.repo, "team/proj").await.unwrap();
    assert!(w.told(&w.bob).await.is_empty());
}

#[tokio::test]
async fn a_private_repo_tells_only_who_can_read_it() {
    let w = world().await;
    let created = repo::create(&w.f.ctx, "team/secret", None, None, None, Visibility::Private).await;
    let uid = created.unwrap().unwrap().uid;
    let grant = async |permission| {
        let set = repo::set_permission(&w.f.ctx, &uid, "bob", permission, Locale::En).await;
        assert_eq!(set.unwrap(), Cas::Ok);
    };
    grant(Some(Permission::Reporter)).await;
    let target = TrackerTarget { uid: uid.clone() };
    issue::create(&w.f.tracker, &target, "Title", "@bob @stranger", "alice")
        .await
        .unwrap();
    background_done(&w.f.tracker).await;
    assert_eq!(w.told(&w.bob).await, [(1, NoticeReason::Mentioned)]);
    assert!(!w.inbox_is_stored(&w.stranger.uid).await);

    grant(None).await;
    assert!(w.told(&w.bob).await.is_empty());
    grant(Some(Permission::Reporter)).await;
    assert_eq!(w.told(&w.bob).await, [(1, NoticeReason::Mentioned)]);
}

/// The name is free once its account is deleted, and what it followed isn't the
/// next one's.
#[tokio::test]
async fn whoever_takes_a_name_gets_neither_its_inbox_nor_its_subscriptions() {
    let w = world().await;
    let number = w.file("@bob", false).await;
    w.comment(number, &w.bob, "here").await;
    assert_eq!(w.subscribers(number).await, ["bob"]);
    assert!(w.inbox_is_stored(&w.bob.uid).await);

    user::delete(&w.f.ctx, "bob").await.unwrap();
    assert!(!w.inbox_is_stored(&w.bob.uid).await);
    user::delete(&w.f.ctx, "alice").await.unwrap();
    let bob = account(&w.f.ctx, "bob", None).await;
    let alice = account(&w.f.ctx, "alice", None).await;
    w.comment(number, &w.dev, "anyone?").await;
    assert!(w.told(&bob).await.is_empty());
    assert!(w.told(&alice).await.is_empty());

    // A mention is of whoever has the name when it is written.
    w.comment(number, &w.dev, "@bob").await;
    assert_eq!(w.told(&bob).await, [(number, NoticeReason::Mentioned)]);
}

#[tokio::test]
async fn reading_a_notice_keeps_what_happened_since_unread() {
    let w = world().await;
    let number = w.file("@bob", false).await;
    let seen = w.notices(&w.bob).await;
    w.change(number, IssueChange::SetAssignees(&["bob".to_string()])).await;
    inbox::mark_read(&w.f.ctx, &w.bob, &seen).await.unwrap();
    assert_eq!(w.unread(&w.bob).await, counted(1));

    let seen = w.notices(&w.bob).await;
    inbox::mark_read(&w.f.ctx, &w.bob, &seen).await.unwrap();
    assert_eq!(w.unread(&w.bob).await, counted(0));
    assert_eq!(w.told(&w.bob).await, [(number, NoticeReason::Assigned)]);

    // What was read no longer says why it is unread again.
    w.comment(number, &w.dev, "news").await;
    assert_eq!(w.told(&w.bob).await, [(number, NoticeReason::Commented)]);
    assert_eq!(w.unread(&w.bob).await, counted(1));

    // Somebody with no inbox gets none for asking.
    inbox::mark_read(&w.f.ctx, &w.stranger, &seen).await.unwrap();
    assert!(!w.inbox_is_stored(&w.stranger.uid).await);
}

#[tokio::test]
async fn a_full_inbox_drops_what_was_read_first() {
    let w = world().await;
    let unread = w.file("@bob", false).await;
    let read = w.file("@bob", false).await;
    let seen: Vec<Notice> = w.notices(&w.bob).await;
    let seen: Vec<Notice> = seen.into_iter().filter(|notice| notice.number == read).collect();
    inbox::mark_read(&w.f.ctx, &w.bob, &seen).await.unwrap();

    let flood = async |range: std::ops::Range<u64>| {
        for number in range {
            let told = w.request(number, vec![recipient("bob", NoticeReason::Mentioned)]);
            assert_eq!(w.f.tracker.core.notify(&told).await.unwrap().len(), 1);
        }
    };
    let most = 1000 + MAX_NOTICES as u64;
    flood(1000..most - 1).await;
    let left: Vec<u64> = w.notices(&w.bob).await.iter().map(|notice| notice.number).collect();
    assert_eq!(left, [unread]);
    // Of 200 notices whose issues can't be read, the count gives up after 30.
    let calls = || w.f.tracker_calls.load(Ordering::SeqCst);
    let before = calls();
    assert_eq!(w.unread(&w.bob).await, counted(0));
    assert_eq!(calls() - before, 3);
    flood(most - 1..most).await;
    assert!(w.told(&w.bob).await.is_empty());
}

#[tokio::test]
async fn core_refuses_more_recipients_than_an_issue_can_have_and_a_request_that_hides_who_sees_it() {
    let w = world().await;
    let number = w.file("", false).await;
    let many = vec![recipient("bob", NoticeReason::Mentioned); MAX_NOTICE_RECIPIENTS + 1];
    w.f.tracker.core.notify(&w.request(number, many)).await.unwrap_err();
    assert!(w.told(&w.bob).await.is_empty());

    let whole = serde_json::to_value(w.request(number, Vec::new())).unwrap();
    for field in ["confidential", "readers"] {
        let mut request = whole.clone();
        request.as_object_mut().unwrap().remove(field);
        serde_json::from_value::<NoticesRequest>(request).unwrap_err();
    }
}

/// A name with what no key can hold, or the actor's own, is nobody and keeps
/// nobody else from being told.
#[tokio::test]
async fn a_name_no_account_can_have_is_passed_over() {
    let w = world().await;
    let number = w.file("", false).await;
    let names = ["", "..", "a/b", ".hidden", "dev", "bob"];
    let recipients = names.map(|name| recipient(name, NoticeReason::Mentioned)).to_vec();
    let notified = w.f.tracker.core.notify(&w.request(number, recipients)).await.unwrap();
    let notified: Vec<&str> = notified.iter().map(|account| account.username.as_str()).collect();
    assert_eq!(notified, ["bob"]);
}

/// A failed read must not pass for an empty inbox.
#[tokio::test]
async fn a_tracker_that_does_not_answer_is_an_error_and_not_an_empty_inbox() {
    let w = world().await;
    w.file("@bob", false).await;
    let mut link = w.f.ctx.tracker.clone().unwrap();
    link.base_url = "http://127.0.0.1:1".to_string();
    let cut = gitquarry_core::app::AppContext {
        backend: w.f.ctx.backend(),
        cipher: std::sync::Arc::clone(&w.f.ctx.cipher),
        tracker: Some(link),
        ..gitquarry_test_support::ctx(tempfile::tempdir().unwrap().path())
    };
    inbox::list(&cut, &w.bob).await.unwrap_err();
    inbox::unread(&cut, &w.bob).await.unwrap_err();
}

#[tokio::test]
async fn a_muted_issue_only_tells_of_a_mention_or_an_assignment() {
    let w = world().await;
    let number = w.file("", false).await;
    // The author, somebody who took part in it, and somebody who did nothing.
    w.comment(number, &w.bob, "me too").await;
    for who in [&w.alice, &w.bob, &w.stranger] {
        w.choose(number, who, Subscription::Muted).await;
    }
    let seen = w.notices(&w.alice).await;
    inbox::mark_read(&w.f.ctx, &w.alice, &seen).await.unwrap();
    // Taking part again undoes nothing that was chosen.
    w.comment(number, &w.bob, "still here").await;
    w.comment(number, &w.dev, "news").await;
    assert_eq!(w.unread(&w.alice).await, counted(0));
    assert!(w.told(&w.bob).await.is_empty());
    assert_eq!(w.subscribers(number).await, ["dev"]);

    w.comment(number, &w.dev, "@bob @stranger").await;
    let mentioned = [(number, NoticeReason::Mentioned)];
    assert_eq!(w.told(&w.bob).await, mentioned);
    assert_eq!(w.told(&w.stranger).await, mentioned);
    w.grant("alice", Some(Permission::Reporter)).await;
    w.change(number, IssueChange::SetAssignees(&["alice".to_string()]))
        .await;
    assert_eq!(w.told(&w.alice).await, [(number, NoticeReason::Assigned)]);

    w.choose(number, &w.alice, Subscription::Default).await;
    let seen = w.notices(&w.alice).await;
    inbox::mark_read(&w.f.ctx, &w.alice, &seen).await.unwrap();
    w.comment(number, &w.dev, "more").await;
    assert_eq!(w.told(&w.alice).await, [(number, NoticeReason::Commented)]);
}

#[tokio::test]
async fn a_subscription_tells_of_comments_and_gives_no_access() {
    let w = world().await;
    let number = w.file("", false).await;
    w.choose(number, &w.stranger, Subscription::Subscribed).await;
    w.comment(number, &w.dev, "one").await;
    assert_eq!(w.told(&w.stranger).await, [(number, NoticeReason::Commented)]);
    let seen = w.notices(&w.stranger).await;
    inbox::mark_read(&w.f.ctx, &w.stranger, &seen).await.unwrap();

    let mark = IssueChange::SetConfidential {
        confidential: true,
        confirmed: None,
    };
    w.change(number, mark).await;
    w.comment(number, &w.dev, "two").await;
    assert!(w.told(&w.stranger).await.is_empty());
    w.publish(number).await;
    let notice = w.notices(&w.stranger).await.remove(0);
    assert!(notice.read, "told of a comment from while it was hidden");

    w.choose(number, &w.stranger, Subscription::Default).await;
    w.comment(number, &w.dev, "three").await;
    assert_eq!(w.unread(&w.stranger).await, counted(0));
}

/// Every page of the web UI asks for the count.
#[tokio::test]
async fn the_count_stops_past_nine_and_asks_the_tracker_little() {
    let w = world().await;
    let calls = || w.f.tracker_calls.load(Ordering::SeqCst);
    let before = calls();
    assert_eq!(w.unread(&w.bob).await, counted(0));
    assert_eq!(calls(), before, "the tracker was asked about an empty inbox");

    for filed in 1..=12 {
        w.file("@bob", false).await;
        if [9, 10, 12].contains(&filed) {
            let before = calls();
            assert_eq!(w.unread(&w.bob).await, counted(filed), "{filed}");
            assert_eq!(calls() - before, 1, "{filed}");
        }
    }
    assert_eq!(w.notices(&w.bob).await.len(), 12);
}

#[tokio::test]
async fn a_question_and_its_answer_are_told_even_on_a_muted_issue() {
    let w = world().await;
    let number = w.file("", false).await;
    for who in [&w.alice, &w.bob] {
        w.choose(number, who, Subscription::Muted).await;
    }
    let id = w.ask(number, (&w.alice, false), &w.bob).await;
    let asked = [(number, NoticeReason::Asked)];
    assert_eq!(w.told(&w.bob).await, asked);
    assert!(w.told(&w.alice).await.is_empty());
    w.comment(number, &w.dev, "@bob").await;
    assert_eq!(w.told(&w.bob).await, asked, "a weaker reason hid the question");

    w.answer(number, &id, &w.bob).await;
    assert_eq!(w.told(&w.alice).await, [(number, NoticeReason::Answered)]);
    assert!(w.told(&w.stranger).await.is_empty());
}

#[tokio::test]
async fn a_question_and_its_answer_are_not_told_without_access_to_the_issue() {
    let w = world().await;
    let number = w.file("", false).await;
    w.ask(number, (&w.dev, true), &w.bob).await;
    let asked = [(number, NoticeReason::Asked)];
    assert_eq!(w.told(&w.bob).await, asked);
    let mark = IssueChange::SetConfidential {
        confidential: true,
        confirmed: None,
    };
    w.change(number, mark).await;
    assert!(w.told(&w.bob).await.is_empty());

    // Whoever asked may have lost the access by the time of the answer.
    let id = w.ask(number, (&w.dev, true), &w.alice).await;
    assert_eq!(w.told(&w.alice).await, asked);
    w.grant("dev", None).await;
    w.answer(number, &id, &w.alice).await;
    assert!(w.told(&w.dev).await.is_empty());
    assert!(!w.inbox_is_stored(&w.dev.uid).await);

    w.publish(number).await;
    assert_eq!(w.told(&w.bob).await, asked);
}

#[tokio::test]
async fn an_answer_is_not_told_to_whoever_took_the_name_of_who_asked() {
    let w = world().await;
    let number = w.file("", false).await;
    let id = w.ask(number, (&w.alice, false), &w.bob).await;
    user::delete(&w.f.ctx, "alice").await.unwrap();
    let alice = account(&w.f.ctx, "alice", None).await;
    w.answer(number, &id, &w.bob).await;
    assert!(w.told(&alice).await.is_empty());
    assert!(!w.inbox_is_stored(&alice.uid).await);
}
