//! Questions on issues: who asks, answers, withdraws and reassigns, the limits,
//! and what happens when the people or the issue change.

use crate::common;

use common::{FakeCore, test_state, test_target};
use gitquarry_config::{DATA_VERSION, QUESTION_READER_FLOOR};
use gitquarry_i18n::Locale;
use gitquarry_test_support::background_done;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::questions::{
    Actor, Change, Question, QuestionRef, answer, ask, list, list_in_repo, preview, preview_ask, reassign, withdraw,
};
use gitquarry_tracker::domain::issue::{self, FlagChange, IssueFlag};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_questions::{self, Person, QuestionState};
use gitquarry_tracker::storage::issue_subscribers;
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, put_issue};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{
    MAX_ISSUE_QUESTIONS, MAX_OPEN_QUESTIONS, MAX_QUESTION_BYTES, MAX_QUESTIONS_PAGE, NoticeReason, QuestionStateFilter,
    QuestionsQuery, RepoReader, Viewer,
};
use s3db::{Backend, Cas, Collection};
use std::sync::Arc;
use std::sync::atomic::Ordering;

const EN: Locale = Locale::En;

/// A public issue 1 by `author`, assigned to `assignee`, in a repo where they
/// and `dev`, `bob` and `carol` can be asked.
struct Lab {
    _dir: tempfile::TempDir,
    state: Arc<TrackerState>,
    fake: FakeCore,
    target: TrackerTarget,
}

/// An account of the same name in every test, with a uid of its own.
fn uid_of(name: &str) -> Uid {
    let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
    Uid::from(format!("{hex:0<32}"))
}

fn actor(name: &str) -> Actor {
    Actor {
        person: Person {
            username: name.to_string(),
            uid: uid_of(name),
        },
        is_moderator: name == "dev",
    }
}

fn viewer(name: &str) -> Viewer {
    Viewer::account(uid_of(name), name == "dev")
}

fn moderating() -> QuestionsQuery {
    QuestionsQuery {
        is_moderator: true,
        ..QuestionsQuery::default()
    }
}

fn refusal(e: &anyhow::Error) -> &DomainError {
    e.downcast_ref::<DomainError>()
        .unwrap_or_else(|| panic!("not a refusal: {e:#}"))
}

macro_rules! assert_refused {
    ($result:expr, $kind:ident, $($context:tt)+) => {{
        let error = $result.expect_err(&format!($($context)+));
        assert!(matches!(refusal(&error), DomainError::$kind(_)), "{}: {error:#}", format!($($context)+));
        error.to_string()
    }};
}

impl Lab {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (state, fake) = test_state(dir.path()).await;
        let floor = serde_json::json!({ "version": QUESTION_READER_FLOOR, "min_reader": QUESTION_READER_FLOOR });
        let recorded = DATA_VERSION
            .put(state.backend.as_ref(), &state.cipher, &floor, None)
            .await;
        assert_eq!(recorded.unwrap(), Cas::Ok);
        let lab = Lab {
            _dir: dir,
            state,
            fake,
            target: test_target(),
        };
        for name in ["dev", "assignee", "bob", "carol"] {
            lab.can_read(name, true);
        }
        lab.can_read("author", false);
        lab.file(1, false).await;
        lab
    }

    fn can_read(&self, name: &str, holds_role: bool) {
        let reader = RepoReader {
            viewer: viewer(name),
            holds_role,
        };
        self.fake.readers.lock().unwrap().insert(name.to_string(), reader);
    }

    fn loses_access(&self, name: &str) {
        self.fake.readers.lock().unwrap().remove(name);
    }

    async fn file(&self, number: u64, confidential: bool) {
        let issue = IssueMeta {
            number,
            title: "Title".to_string(),
            author: "author".to_string(),
            author_uid: Some(uid_of("author")),
            assignees: vec!["assignee".to_string()],
            assignee_uids: [("assignee".to_string(), uid_of("assignee"))].into(),
            confidential,
            readers: vec![uid_of("author"), uid_of("assignee")],
            ..IssueMeta::default()
        };
        self.store(&issue, None).await;
    }

    async fn store(&self, issue: &IssueMeta, etag: Option<&str>) {
        let put = put_issue(
            self.state.backend.as_ref(),
            &self.state.cipher,
            &self.target.uid,
            issue,
            etag,
        )
        .await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }

    async fn mark_confidential(&self, number: u64) {
        let (backend, uid) = (self.state.backend.as_ref(), &self.target.uid);
        let (issue, etag) = get_issue_unfiltered(backend, &self.state.cipher, uid, number)
            .await
            .unwrap();
        let marked = IssueMeta {
            confidential: true,
            ..issue.unwrap()
        };
        self.store(&marked, etag.as_deref()).await;
    }

    async fn lock(&self, number: u64) {
        let change = FlagChange {
            actor: "dev",
            is_moderator: true,
            flag: IssueFlag::Locked,
            enabled: true,
            expected_version: None,
        };
        let set = issue::set_flag(&self.state, &self.target, &viewer("dev"), number, change, EN).await;
        assert_eq!(set.unwrap(), Cas::Ok);
    }

    async fn ask(&self, by: &str, number: u64, to: &str) -> anyhow::Result<Question> {
        let said = (to, "Which one?");
        ask(&self.state, &self.target, &viewer(by), number, &actor(by), said, EN).await
    }

    /// One on issue 1, by `dev`.
    async fn asked(&self, to: &str) -> String {
        self.ask("dev", 1, to).await.unwrap().key.id().to_string()
    }

    async fn answer(&self, by: &str, id: &str) -> anyhow::Result<Question> {
        let at = QuestionRef { issue: 1, id };
        answer(&self.state, &self.target, &viewer(by), at, &actor(by), "This one", EN).await
    }

    async fn withdraw(&self, by: &str, id: &str) -> anyhow::Result<Question> {
        let at = QuestionRef { issue: 1, id };
        withdraw(&self.state, &self.target, &viewer(by), at, &actor(by), EN).await
    }

    async fn reassign(&self, by: &str, id: &str, to: &str) -> anyhow::Result<Question> {
        let at = QuestionRef { issue: 1, id };
        reassign(&self.state, &self.target, &viewer(by), at, &actor(by), to, EN).await
    }

    /// Whom core was asked to tell since the last call, and why.
    async fn notices(&self) -> Vec<(Person, NoticeReason)> {
        background_done(&self.state).await;
        let requests = std::mem::take(&mut *self.fake.notices.lock().unwrap());
        requests
            .into_iter()
            .flat_map(|request| request.recipients)
            .map(|to| {
                let person = Person {
                    username: to.username,
                    uid: to.uid.expect("a name alone may be somebody else's"),
                };
                (person, to.reason)
            })
            .collect()
    }

    async fn listed(&self, number: u64) -> Vec<Question> {
        let listed = list(&self.state, &self.target, &viewer("dev"), number, &moderating()).await;
        listed.unwrap().unwrap().items
    }

    /// Question `id` of issue 1 as stored.
    async fn state_of(&self, id: &str) -> QuestionState {
        let found = self.listed(1).await.into_iter().find(|item| item.key.id() == id);
        found.unwrap().question.state
    }

    /// The same bucket, where `rival` lands right before a write under `prefix`.
    fn raced(&self, prefix: &str, rival: impl Future<Output = ()> + Send + 'static) -> (Lab2, Arc<Interrupted>) {
        let key = format!("repos/{}/issue-questions/{prefix}", self.target.uid);
        let bucket = Arc::new(Interrupted::new(
            Arc::clone(&self.state.backend),
            Before::PutUnder,
            key,
            rival,
        ));
        let state = TrackerState {
            backend: Arc::clone(&bucket) as Arc<dyn Backend>,
            ..TrackerState::clone(&self.state)
        };
        (Lab2(state, self.target.clone()), bucket)
    }
}

/// What the loser of a race sees.
struct Lab2(TrackerState, TrackerTarget);

#[tokio::test]
async fn a_developer_the_author_and_an_assignee_ask_and_nobody_else() {
    let lab = Lab::new().await;
    for by in ["dev", "author", "assignee"] {
        let asked = lab.ask(by, 1, "bob").await.unwrap();
        assert_eq!(asked.question.asked_by, actor(by).person);
        assert_eq!(asked.question.to, actor("bob").person);
        assert_eq!(asked.question.state, QuestionState::Open);
    }
    // One with a role on the repo, but below `Developer`.
    assert_refused!(lab.ask("bob", 1, "carol").await, Forbidden, "bob");
    assert_eq!(lab.listed(1).await.len(), 3);
}

#[tokio::test]
async fn whoever_holds_a_role_or_filed_the_issue_can_be_asked() {
    let lab = Lab::new().await;
    lab.can_read("passer-by", false);
    for to in ["bob", "author", "dev"] {
        lab.ask("dev", 1, to).await.unwrap();
    }
    let unknown = assert_refused!(lab.ask("dev", 1, "nobody").await, Invalid, "nobody");
    let without_role = assert_refused!(lab.ask("dev", 1, "passer-by").await, Invalid, "passer-by");
    assert_eq!(unknown.replace("nobody", "X"), without_role.replace("passer-by", "X"));
    assert_eq!(lab.listed(1).await.len(), 3);
}

/// Being asked gives no access, so only those who have it can be.
#[tokio::test]
async fn on_a_confidential_issue_only_who_sees_it_can_be_asked() {
    let lab = Lab::new().await;
    lab.file(2, true).await;
    for to in ["author", "assignee", "dev"] {
        lab.ask("dev", 2, to).await.unwrap();
    }
    let hidden = assert_refused!(lab.ask("author", 2, "bob").await, Invalid, "bob");
    let unknown = assert_refused!(lab.ask("author", 2, "nobody").await, Invalid, "nobody");
    assert_eq!(hidden.replace("bob", "X"), unknown.replace("nobody", "X"));
}

#[tokio::test]
async fn only_the_person_asked_answers_and_only_once() {
    let lab = Lab::new().await;
    let id = lab.asked("bob").await;
    for by in ["dev", "author", "assignee", "carol"] {
        assert_refused!(lab.answer(by, &id).await, Forbidden, "{by}");
    }
    assert_eq!(lab.state_of(&id).await, QuestionState::Open);

    let answered = lab.answer("bob", &id).await.unwrap().question;
    let QuestionState::Answered { body, at } = &answered.state else {
        panic!("{answered:?}");
    };
    assert_eq!(body, "This one");
    assert!(!at.is_empty());
    assert_eq!(answered.body, "Which one?");

    assert_refused!(lab.answer("bob", &id).await, Conflict, "again");
    assert_refused!(lab.withdraw("dev", &id).await, Conflict, "withdrawing");
    assert_refused!(lab.reassign("dev", &id, "carol").await, Conflict, "reassigning");
    assert_eq!(lab.state_of(&id).await, answered.state);
}

/// A token without the permission for confidential issues has a viewer that
/// names nobody, and its owner still answers on a public issue.
#[tokio::test]
async fn answering_goes_by_the_actor_and_not_by_the_viewer() {
    let lab = Lab::new().await;
    let id = lab.asked("bob").await;
    let at = QuestionRef { issue: 1, id: &id };
    let (state, target) = (&lab.state, &lab.target);
    let public = Viewer::public();
    let nobody = Actor {
        person: Person::default(),
        is_moderator: true,
    };
    let as_nobody = answer(state, target, &viewer("bob"), at, &nobody, "Me", EN).await;
    assert_refused!(as_nobody, Forbidden, "an actor without a uid");
    answer(state, target, &public, at, &actor("bob"), "Me", EN)
        .await
        .unwrap();
}

#[tokio::test]
async fn whoever_asked_or_a_developer_withdraws() {
    let lab = Lab::new().await;
    let id = lab.ask("author", 1, "bob").await.unwrap().key.id().to_string();
    for by in ["bob", "assignee", "carol"] {
        assert_refused!(lab.withdraw(by, &id).await, Forbidden, "{by}");
    }
    let withdrawn = lab.withdraw("author", &id).await.unwrap().question.state;
    assert!(matches!(&withdrawn, QuestionState::Withdrawn { by, .. } if *by == actor("author").person));
    assert_refused!(lab.answer("bob", &id).await, Conflict, "answering it");

    let id = lab.ask("author", 1, "bob").await.unwrap().key.id().to_string();
    let withdrawn = lab.withdraw("dev", &id).await.unwrap().question.state;
    assert!(matches!(&withdrawn, QuestionState::Withdrawn { by, .. } if *by == actor("dev").person));
}

#[tokio::test]
async fn a_developer_passes_a_question_to_somebody_who_can_be_asked() {
    let lab = Lab::new().await;
    let id = lab.ask("author", 1, "bob").await.unwrap().key.id().to_string();
    for by in ["author", "bob", "carol"] {
        assert_refused!(lab.reassign(by, &id, "carol").await, Forbidden, "{by}");
    }
    assert_refused!(lab.reassign("dev", &id, "nobody").await, Invalid, "to nobody");

    let passed = lab.reassign("dev", &id, "carol").await.unwrap().question;
    assert_eq!(passed.to, actor("carol").person);
    assert_eq!(passed.asked_by, actor("author").person);
    assert_refused!(lab.answer("bob", &id).await, Forbidden, "bob, no longer asked");
    lab.answer("carol", &id).await.unwrap();
}

/// As with comments, a lock leaves the writing to developers.
#[tokio::test]
async fn on_a_locked_issue_only_a_developer_asks_and_answers() {
    let lab = Lab::new().await;
    let to_bob = lab.ask("author", 1, "bob").await.unwrap().key.id().to_string();
    let to_dev = lab.ask("author", 1, "dev").await.unwrap().key.id().to_string();
    lab.lock(1).await;
    assert_refused!(lab.ask("author", 1, "bob").await, Forbidden, "the author");
    assert_refused!(lab.answer("bob", &to_bob).await, Forbidden, "bob");
    lab.ask("dev", 1, "dev").await.unwrap();
    lab.answer("dev", &to_dev).await.unwrap();
    lab.withdraw("author", &to_bob).await.unwrap();
}

#[tokio::test]
async fn texts_are_held_to_their_limits() {
    let lab = Lab::new().await;
    let id = lab.asked("bob").await;
    let at = QuestionRef { issue: 1, id: &id };
    let (state, target) = (&lab.state, &lab.target);
    let too_long = "x".repeat(MAX_QUESTION_BYTES + 1);
    for body in ["", " \n\t", "a\u{1b}[31mb", "a\0b", &too_long] {
        let said = ("bob", body);
        let asked = ask(state, target, &viewer("dev"), 1, &actor("dev"), said, EN).await;
        assert_refused!(asked, Invalid, "asking {:.10?}", body);
        let answered = answer(state, target, &viewer("bob"), at, &actor("bob"), body, EN).await;
        assert_refused!(answered, Invalid, "answering {:.10?}", body);
    }
    let longest = "x".repeat(MAX_QUESTION_BYTES);
    let said = ("bob", longest.as_str());
    ask(state, target, &viewer("dev"), 1, &actor("dev"), said, EN)
        .await
        .unwrap();
    // Markup is kept as written: escaping it is up to whoever shows it.
    let markup = "<script>alert(1)</script>\r\n\t[x](javascript:1)";
    let answered = answer(state, target, &viewer("bob"), at, &actor("bob"), markup, EN).await;
    assert!(matches!(answered.unwrap().question.state, QuestionState::Answered { body, .. } if body == markup));
}

#[tokio::test]
async fn an_issue_has_a_limit_of_open_questions_and_closing_one_makes_room() {
    let lab = Lab::new().await;
    lab.file(2, false).await;
    let mut ids = Vec::new();
    for _ in 0..MAX_OPEN_QUESTIONS {
        ids.push(lab.asked("bob").await);
    }
    assert_refused!(lab.ask("dev", 1, "bob").await, LimitReached, "one too many");
    lab.ask("dev", 2, "bob").await.unwrap();

    lab.answer("bob", &ids[0]).await.unwrap();
    lab.ask("dev", 1, "bob").await.unwrap();
    assert_refused!(lab.ask("dev", 1, "bob").await, LimitReached, "after an answer");
    lab.withdraw("dev", &ids[1]).await.unwrap();
    lab.ask("dev", 1, "bob").await.unwrap();
    assert_eq!(lab.listed(1).await.len(), MAX_OPEN_QUESTIONS + 2);
}

/// Otherwise asking and withdrawing for ever would make each view dearer.
#[tokio::test]
async fn closed_questions_have_a_limit_too() {
    let lab = Lab::new().await;
    let (backend, cipher, uid) = (lab.state.backend.as_ref(), &lab.state.cipher, &lab.target.uid);
    let closed = issue_questions::IssueQuestion {
        state: QuestionState::Withdrawn {
            by: Person::default(),
            at: String::new(),
        },
        ..Default::default()
    };
    for _ in 0..MAX_ISSUE_QUESTIONS - 1 {
        issue_questions::add(backend, cipher, uid, 1, &closed).await.unwrap();
    }
    lab.ask("dev", 1, "bob").await.unwrap();
    assert_refused!(lab.ask("dev", 1, "bob").await, LimitReached, "one too many");
}

#[tokio::test]
async fn whoever_loses_the_race_for_the_last_place_takes_their_question_back() {
    let lab = Lab::new().await;
    for _ in 0..MAX_OPEN_QUESTIONS - 1 {
        lab.asked("bob").await;
    }
    let (state, target) = (Arc::clone(&lab.state), lab.target.clone());
    let rival = async move {
        let said = ("bob", "The rival's");
        ask(&state, &target, &viewer("author"), 1, &actor("author"), said, EN)
            .await
            .unwrap();
    };
    let (Lab2(state, target), raced) = lab.raced("1-", rival);
    let asked = ask(&state, &target, &viewer("dev"), 1, &actor("dev"), ("bob", "Late"), EN).await;
    assert_refused!(asked, LimitReached, "the last place was taken");
    assert!(raced.happened().await);
    let bodies: Vec<String> = lab.listed(1).await.into_iter().map(|q| q.question.body).collect();
    assert_eq!(bodies.len(), MAX_OPEN_QUESTIONS);
    assert!(bodies.contains(&"The rival's".to_string()) && !bodies.contains(&"Late".to_string()));
}

/// The person asked answers twice, a developer withdraws or passes it on right
/// before the write: what landed first stays.
#[tokio::test]
async fn an_answer_never_writes_over_what_landed_meanwhile() {
    for rival in ["answer", "withdraw", "reassign"] {
        let lab = Lab::new().await;
        let id = lab.asked("bob").await;
        let (state, target, at) = (Arc::clone(&lab.state), lab.target.clone(), id.clone());
        let first = async move {
            let at = QuestionRef { issue: 1, id: &at };
            let (dev, sees) = (actor("dev"), viewer("dev"));
            match rival {
                "answer" => answer(&state, &target, &viewer("bob"), at, &actor("bob"), "First", EN).await,
                "withdraw" => withdraw(&state, &target, &sees, at, &dev, EN).await,
                _ => reassign(&state, &target, &sees, at, &dev, "carol", EN).await,
            }
            .unwrap();
        };
        let (Lab2(state, target), raced) = lab.raced(&format!("1-{id}"), first);
        let late = QuestionRef { issue: 1, id: &id };
        let answered = answer(&state, &target, &viewer("bob"), late, &actor("bob"), "Second", EN).await;
        assert_refused!(answered, Conflict, "{rival}");
        assert!(raced.happened().await, "{rival}");
        let stored = lab.listed(1).await.remove(0).question;
        match rival {
            "answer" => assert!(matches!(&stored.state, QuestionState::Answered { body, .. } if body == "First")),
            "withdraw" => assert!(matches!(&stored.state, QuestionState::Withdrawn { .. })),
            _ => assert_eq!((stored.to, stored.state), (actor("carol").person, QuestionState::Open)),
        }
    }
}

/// The question stays open for a developer to pass on.
#[tokio::test]
async fn when_the_issue_turns_confidential_whoever_cannot_see_it_is_out() {
    let lab = Lab::new().await;
    let id = lab.asked("bob").await;
    let to_author = lab.asked("author").await;
    lab.mark_confidential(1).await;

    let missing = answer(
        &lab.state,
        &lab.target,
        &viewer("bob"),
        QuestionRef { issue: 9, id: &id },
        &actor("bob"),
        "This one",
        EN,
    )
    .await;
    let missing = assert_refused!(missing, NotFound, "an issue never filed");
    let hidden = assert_refused!(lab.answer("bob", &id).await, NotFound, "bob");
    assert_eq!(hidden, missing.replace("#9", "#1"));
    // It was put to them, and they may not know of it any more.
    let query = QuestionsQuery {
        to: Some(uid_of("bob")),
        ..QuestionsQuery::default()
    };
    let (state, target) = (&lab.state, &lab.target);
    assert!(list(state, target, &viewer("bob"), 1, &query).await.unwrap().is_none());
    let in_repo = list_in_repo(state, target, &viewer("bob"), &query).await.unwrap();
    assert!(in_repo.items.is_empty());

    let access: Vec<_> = lab
        .listed(1)
        .await
        .into_iter()
        .map(|item| (item.key.id().to_string(), item.recipient_has_access))
        .collect();
    assert_eq!(access, [(id.clone(), Some(false)), (to_author.clone(), Some(true))]);
    lab.answer("author", &to_author).await.unwrap();
    lab.reassign("dev", &id, "assignee").await.unwrap();
    lab.answer("assignee", &id).await.unwrap();
}

#[tokio::test]
async fn a_developer_is_told_who_lost_access_and_nobody_else_is() {
    let lab = Lab::new().await;
    let lost = lab.asked("bob").await;
    let closed = lab.asked("bob").await;
    lab.answer("bob", &closed).await.unwrap();
    lab.asked("carol").await;
    lab.loses_access("bob");

    let access: Vec<_> = lab.listed(1).await.iter().map(|q| q.recipient_has_access).collect();
    assert_eq!(access, [Some(false), None, Some(true)]);
    assert_eq!(lab.state_of(&lost).await, QuestionState::Open);
    let (state, target) = (&lab.state, &lab.target);
    let told = list(state, target, &viewer("carol"), 1, &QuestionsQuery::default()).await;
    assert!(
        told.unwrap()
            .unwrap()
            .items
            .iter()
            .all(|q| q.recipient_has_access.is_none())
    );
}

/// Somebody else signs up as `bob` once that account is gone.
#[tokio::test]
async fn whoever_takes_the_name_of_the_person_asked_cannot_answer() {
    let lab = Lab::new().await;
    let id = lab.asked("bob").await;
    let second = Uid::new();
    let reader = RepoReader {
        viewer: Viewer::account(second.clone(), false),
        holds_role: true,
    };
    lab.fake.readers.lock().unwrap().insert("bob".to_string(), reader);
    let impostor = Actor {
        person: Person {
            username: "bob".to_string(),
            uid: second.clone(),
        },
        is_moderator: false,
    };
    let at = QuestionRef { issue: 1, id: &id };
    let (state, target) = (&lab.state, &lab.target);
    let sees = Viewer::account(second.clone(), false);
    let answered = answer(state, target, &sees, at, &impostor, "Me", EN).await;
    assert_refused!(answered, Forbidden, "the second bob");
    assert_eq!(lab.listed(1).await[0].recipient_has_access, Some(false));
    let mine = QuestionsQuery {
        to: Some(second.clone()),
        ..QuestionsQuery::default()
    };
    assert!(
        list_in_repo(state, target, &sees, &mine)
            .await
            .unwrap()
            .items
            .is_empty()
    );

    // Named again, the question is for the account that has the name now.
    lab.reassign("dev", &id, "bob").await.unwrap();
    answer(state, target, &sees, at, &impostor, "Me", EN).await.unwrap();
}

#[tokio::test]
async fn a_repo_listing_is_narrowed_and_leaves_out_what_the_viewer_may_not_see() {
    let lab = Lab::new().await;
    lab.file(2, true).await;
    let first = lab.asked("bob").await;
    lab.answer("bob", &first).await.unwrap();
    let second = lab.asked("bob").await;
    let secret = lab.ask("dev", 2, "author").await.unwrap().key.id().to_string();
    let last = lab.asked("author").await;

    let (state, target) = (&lab.state, &lab.target);
    let ids = async |who: Viewer, to: Option<&str>, filter: Option<QuestionStateFilter>| {
        let query = QuestionsQuery {
            to: to.map(uid_of),
            state: filter,
            ..QuestionsQuery::default()
        };
        let listed = list_in_repo(state, target, &who, &query).await.unwrap();
        listed
            .items
            .iter()
            .map(|item| item.key.id().to_string())
            .collect::<Vec<_>>()
    };
    let open = Some(QuestionStateFilter::Open);
    assert_eq!(
        ids(viewer("dev"), None, None).await,
        [&last, &secret, &second, &first].map(String::clone)
    );
    assert_eq!(
        ids(viewer("author"), Some("author"), open).await,
        [&last, &secret].map(String::clone)
    );
    assert_eq!(
        ids(viewer("bob"), Some("bob"), open).await,
        std::slice::from_ref(&second)
    );
    assert_eq!(
        ids(Viewer::public(), None, None).await,
        [&last, &second, &first].map(String::clone)
    );
    // Asking for another person's says no more than the issue does.
    assert_eq!(
        ids(viewer("bob"), Some("author"), None).await,
        std::slice::from_ref(&last)
    );
}

/// Every page of `who`'s, as ids, and how many pages they came in.
async fn pages(lab: &Lab, who: &Viewer, query: &QuestionsQuery) -> (Vec<String>, usize) {
    let (mut query, mut ids, mut pages) = (query.clone(), Vec::new(), 0);
    loop {
        let page = list_in_repo(&lab.state, &lab.target, who, &query).await.unwrap();
        pages += 1;
        assert!(page.items.len() <= query.limit.unwrap_or(MAX_QUESTIONS_PAGE));
        ids.extend(page.items.iter().map(|item| item.key.id().to_string()));
        query.after = page.next;
        if query.after.is_none() {
            return (ids, pages);
        }
    }
}

#[tokio::test]
async fn a_repo_listing_comes_in_pages_that_say_nothing_of_hidden_questions() {
    let lab = Lab::new().await;
    lab.file(2, true).await;
    let mut shown = Vec::new();
    for turn in 0..5 {
        lab.ask("dev", 2, "author").await.unwrap();
        shown.insert(0, lab.asked(if turn % 2 == 0 { "bob" } else { "carol" }).await);
    }
    // The oldest and the newest of all are hidden.
    lab.ask("dev", 2, "author").await.unwrap();
    let by = |limit: usize| QuestionsQuery {
        limit: Some(limit),
        ..QuestionsQuery::default()
    };
    let public = Viewer::public();
    assert_eq!(pages(&lab, &public, &by(2)).await, (shown.clone(), 3));
    assert_eq!(pages(&lab, &public, &by(5)).await, (shown.clone(), 1));
    assert_eq!(pages(&lab, &viewer("dev"), &by(4)).await.0.len(), 11);
    let bobs = QuestionsQuery {
        to: Some(uid_of("bob")),
        ..by(3)
    };
    let expected = [&shown[0], &shown[2], &shown[4]].map(String::clone).to_vec();
    assert_eq!(pages(&lab, &public, &bobs).await, (expected, 1));
    assert_eq!(pages(&lab, &public, &by(1)).await, (shown, 5));

    for after in ["", "x", "1-2", "../1"] {
        let query = QuestionsQuery {
            after: Some(after.to_string()),
            ..QuestionsQuery::default()
        };
        let listed = list_in_repo(&lab.state, &lab.target, &public, &query).await;
        assert_refused!(listed, Invalid, "{after:?}");
    }
}

/// A narrow query reads only so many before it gives what it has, and a viewer who
/// may not see the rest isn't told that there is any.
#[tokio::test]
async fn a_page_stops_looking_after_so_many_questions() {
    let lab = Lab::new().await;
    let (backend, cipher, uid) = (lab.state.backend.as_ref(), &lab.state.cipher, &lab.target.uid);
    lab.file(4, true).await;
    lab.ask("dev", 4, "author").await.unwrap();
    let wanted = lab.asked("bob").await;
    let closed = issue_questions::IssueQuestion {
        state: QuestionState::Withdrawn {
            by: Person::default(),
            at: String::new(),
        },
        ..Default::default()
    };
    for issue in [2, 3] {
        lab.file(issue, false).await;
        for _ in 0..MAX_ISSUE_QUESTIONS {
            issue_questions::add(backend, cipher, uid, issue, &closed)
                .await
                .unwrap();
        }
    }
    let open = QuestionsQuery {
        state: Some(QuestionStateFilter::Open),
        ..QuestionsQuery::default()
    };
    let public = Viewer::public();
    let first = list_in_repo(&lab.state, &lab.target, &public, &open).await.unwrap();
    assert!(first.items.is_empty() && first.next.is_some());
    assert_eq!(pages(&lab, &public, &open).await, (vec![wanted], 2));

    lab.mark_confidential(1).await;
    assert_eq!(pages(&lab, &public, &open).await, (Vec::new(), 1));
}

/// Core raises the floor for good when told that nothing else is in the way.
#[tokio::test]
async fn the_reader_floor_is_named_only_when_nothing_else_is_wrong() {
    let lab = Lab::new().await;
    let (backend, cipher) = (lab.state.backend.as_ref(), &lab.state.cipher);
    let (_, etag) = DATA_VERSION.get::<serde_json::Value>(backend, cipher).await.unwrap();
    let low = serde_json::json!({ "version": QUESTION_READER_FLOOR, "min_reader": QUESTION_READER_FLOOR - 1 });
    let put = DATA_VERSION.put(backend, cipher, &low, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);

    assert_refused!(lab.ask("dev", 1, "stranger").await, Invalid, "nobody to ask");
    assert_refused!(lab.ask("bob", 1, "carol").await, Forbidden, "no part in the issue");
    assert_refused!(lab.ask("dev", 9, "bob").await, NotFound, "no issue");
    assert_refused!(lab.ask("dev", 1, "bob").await, ReaderFloor, "a good one");
    assert!(lab.listed(1).await.is_empty());
}

#[tokio::test]
async fn a_preview_checks_all_that_the_write_does_and_stores_nothing() {
    let lab = Lab::new().await;
    let (state, target) = (&lab.state, &lab.target);
    let asking = async |by: &str, to: &str| {
        let said = (to, "Which one?");
        preview_ask(state, target, &viewer(by), 1, &actor(by), said, EN).await
    };
    assert_eq!(asking("dev", "bob").await.unwrap().to.uid, uid_of("bob"));
    assert_refused!(asking("dev", "stranger").await, Invalid, "nobody to ask");
    assert_refused!(asking("bob", "carol").await, Forbidden, "no part in the issue");
    assert!(lab.listed(1).await.is_empty());

    let id = lab.asked("bob").await;
    let at = QuestionRef { issue: 1, id: &id };
    let changing =
        async |by: &str, change: Change<'_>| preview(state, target, &viewer(by), at, &actor(by), change, EN).await;
    let answered = changing("bob", Change::Answer("This one")).await.unwrap();
    assert!(matches!(answered.question.state, QuestionState::Answered { .. }));
    let passed = changing("dev", Change::Reassign("carol")).await.unwrap();
    assert_eq!(passed.reassigned_from.unwrap().uid, uid_of("bob"));
    assert!(
        changing("dev", Change::Reassign("bob"))
            .await
            .unwrap()
            .reassigned_from
            .is_none()
    );
    changing("dev", Change::Withdraw).await.unwrap();
    assert_refused!(changing("dev", Change::Answer("Me")).await, Forbidden, "not asked");
    assert_refused!(changing("bob", Change::Answer(" ")).await, Invalid, "empty");
    assert_refused!(changing("bob", Change::Withdraw).await, Forbidden, "didn't ask");
    assert_refused!(
        changing("bob", Change::Reassign("carol")).await,
        Forbidden,
        "a reporter"
    );
    assert_eq!(lab.state_of(&id).await, QuestionState::Open);
    assert_eq!(lab.listed(1).await[0].question.to.uid, uid_of("bob"));
    assert_eq!(lab.listed(1).await.len(), 1);

    lab.withdraw("dev", &id).await.unwrap();
    assert_refused!(changing("bob", Change::Answer("Late")).await, Conflict, "it is closed");
}

/// One that can't be parsed is counted, and only where its issue shows.
#[tokio::test]
async fn a_damaged_question_is_counted_and_takes_an_open_place() {
    let lab = Lab::new().await;
    lab.file(2, true).await;
    let damaged = Collection::new_owned(format!("repos/{}/issue-questions", lab.target.uid)).without_history();
    for issue in [1, 2] {
        let name = format!("{issue}-{:032}-0123abcd", 5);
        let put = damaged
            .put(
                lab.state.backend.as_ref(),
                &lab.state.cipher,
                &name,
                &"not a question",
                None,
            )
            .await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }
    let (state, target) = (&lab.state, &lab.target);
    let query = QuestionsQuery::default();
    for (who, unreadable) in [(viewer("dev"), 2), (viewer("bob"), 1)] {
        let listed = list_in_repo(state, target, &who, &query).await.unwrap();
        assert_eq!((listed.items.len(), listed.unreadable), (0, unreadable), "{who:?}");
    }
    for _ in 0..MAX_OPEN_QUESTIONS - 1 {
        lab.asked("bob").await;
    }
    assert_refused!(lab.ask("dev", 1, "bob").await, LimitReached, "the damaged one counts");
}

#[tokio::test]
async fn an_open_question_does_not_keep_the_issue_from_being_closed() {
    let lab = Lab::new().await;
    let id = lab.asked("bob").await;
    let closed = issue::close(&lab.state, &lab.target, &viewer("dev"), 1, "dev", EN).await;
    assert_eq!(closed.unwrap(), Cas::Ok);
    assert_eq!(lab.state_of(&id).await, QuestionState::Open);
    lab.answer("bob", &id).await.unwrap();
}

#[tokio::test]
async fn a_question_of_another_issue_or_with_a_made_up_id_is_not_found() {
    let lab = Lab::new().await;
    lab.file(2, false).await;
    let of_other = lab.ask("dev", 2, "bob").await.unwrap().key.id().to_string();
    for id in [of_other.as_str(), "", "..", "1-2", "../issues/1"] {
        assert_refused!(lab.answer("bob", id).await, NotFound, "{id:?}");
        assert_refused!(lab.withdraw("dev", id).await, NotFound, "{id:?}");
        assert_refused!(lab.reassign("dev", id, "carol").await, NotFound, "{id:?}");
    }
}

#[tokio::test]
async fn a_question_is_told_to_who_has_to_answer_it_and_its_answer_to_who_asked() {
    let lab = Lab::new().await;
    let told = |name: &str, reason| [(actor(name).person, reason)];
    let id = lab.asked("bob").await;
    assert_eq!(lab.notices().await, told("bob", NoticeReason::Asked));
    lab.reassign("dev", &id, "bob").await.unwrap();
    assert!(lab.notices().await.is_empty(), "told again of the same question");
    lab.reassign("dev", &id, "carol").await.unwrap();
    assert_eq!(lab.notices().await, told("carol", NoticeReason::Asked));
    lab.answer("carol", &id).await.unwrap();
    assert_eq!(lab.notices().await, told("dev", NoticeReason::Answered));

    let withdrawn = lab.asked("bob").await;
    lab.notices().await;
    lab.withdraw("dev", &withdrawn).await.unwrap();
    assert!(lab.notices().await.is_empty());

    let subscribers = issue_subscribers::get(lab.state.backend.as_ref(), &lab.state.cipher, &lab.target.uid, 1).await;
    assert!(subscribers.unwrap().accounts.is_empty());
}

#[tokio::test]
async fn what_is_refused_or_only_tried_is_told_to_nobody() {
    let lab = Lab::new().await;
    let id = lab.asked("bob").await;
    lab.notices().await;
    lab.ask("dev", 1, "nobody").await.unwrap_err();
    lab.ask("carol", 1, "bob").await.unwrap_err();
    lab.answer("carol", &id).await.unwrap_err();
    lab.reassign("dev", &id, "nobody").await.unwrap_err();
    let (state, target, dev) = (&lab.state, &lab.target, viewer("dev"));
    preview_ask(state, target, &dev, 1, &actor("dev"), ("bob", "Which?"), EN)
        .await
        .unwrap();
    let at = QuestionRef { issue: 1, id: &id };
    for (by, change) in [("dev", Change::Reassign("carol")), ("bob", Change::Answer("This"))] {
        let tried = preview(state, target, &viewer(by), at, &actor(by), change, EN).await;
        tried.unwrap();
    }
    assert!(lab.notices().await.is_empty());

    lab.ask("dev", 1, "dev").await.unwrap();
    assert!(lab.notices().await.is_empty(), "told of their own question");
}

#[tokio::test]
async fn a_notice_that_fails_does_not_fail_the_question() {
    let lab = Lab::new().await;
    lab.fake.refuses_notices.store(true, Ordering::SeqCst);
    let id = lab.asked("bob").await;
    lab.answer("bob", &id).await.unwrap();
    assert!(lab.notices().await.is_empty());
    assert!(matches!(lab.state_of(&id).await, QuestionState::Answered { .. }));
}
