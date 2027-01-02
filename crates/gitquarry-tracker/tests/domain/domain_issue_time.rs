//! Time logged on issues: who logs, reads, edits and deletes it, the limits, and
//! what happens when the people or the issue change.

use crate::common;

use common::{FakeCore, test_state, test_target};
use gitquarry_config::{DATA_VERSION, TIME_READER_FLOOR};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::questions::Actor;
use gitquarry_tracker::domain::issue::time::{
    IssueTime, LoggedTime, NewTime, TimeEdit, TimeRef, delete, edit, entries_of, list, log,
};
use gitquarry_tracker::domain::issue::{self, FlagChange, IssueChange, IssueFlag};
use gitquarry_tracker::domain::milestone::{today, tomorrow};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::{IssueEvent, IssueEventKind, MAX_EVENTS_READ, add_issue_event};
use gitquarry_tracker::storage::issue_questions::Person;
use gitquarry_tracker::storage::issue_time::{self, TimeEntry};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, put_issue};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{
    MAX_ISSUE_TIME_ENTRIES, MAX_ISSUE_TIME_ESTIMATE, MAX_TIME_ENTRY_MINUTES, MAX_TIME_NOTE_BYTES, NamedAccount,
    TimeQuery, Viewer,
};
use s3db::{Backend, Cas, Collection};
use std::sync::Arc;

const EN: Locale = Locale::En;
const DAY: &str = "2026-12-30";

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

fn reader(name: &str) -> TimeQuery {
    TimeQuery {
        uid: Some(uid_of(name)),
        is_moderator: name == "dev",
    }
}

fn minutes(minutes: u32) -> NewTime<'static> {
    NewTime {
        minutes,
        day: DAY,
        note: "",
        dry_run: false,
    }
}

macro_rules! assert_refused {
    ($result:expr, $kind:ident, $($context:tt)+) => {{
        let error = $result.expect_err(&format!($($context)+));
        let refusal = error.downcast_ref::<DomainError>();
        assert!(matches!(refusal, Some(DomainError::$kind(_))), "{}: {error:#}", format!($($context)+));
        error.to_string()
    }};
}

/// A public issue 1 by `author`, assigned to `assignee`, in a repo where `dev` is a
/// developer.
struct Lab {
    _dir: tempfile::TempDir,
    state: Arc<TrackerState>,
    fake: FakeCore,
    target: TrackerTarget,
}

impl Lab {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (state, fake) = test_state(dir.path()).await;
        let lab = Lab {
            _dir: dir,
            state,
            fake,
            target: test_target(),
        };
        lab.set_floor(TIME_READER_FLOOR).await;
        lab.file(1, false).await;
        lab
    }

    async fn set_floor(&self, floor: u32) {
        let (backend, cipher) = (self.state.backend.as_ref(), &self.state.cipher);
        let (_, etag) = DATA_VERSION.get::<serde_json::Value>(backend, cipher).await.unwrap();
        let state = serde_json::json!({ "version": TIME_READER_FLOOR, "min_reader": floor });
        let put = DATA_VERSION.put(backend, cipher, &state, etag.as_deref()).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }

    async fn store(&self, issue: &IssueMeta, etag: Option<&str>) {
        let (backend, cipher) = (self.state.backend.as_ref(), &self.state.cipher);
        let put = put_issue(backend, cipher, &self.target.uid, issue, etag).await;
        assert_eq!(put.unwrap(), Cas::Ok);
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

    async fn rewrite(&self, number: u64, change: impl FnOnce(&mut IssueMeta)) {
        let (issue, etag) = self.stored(number).await;
        let mut issue = issue.unwrap();
        change(&mut issue);
        self.store(&issue, etag.as_deref()).await;
    }

    async fn stored(&self, number: u64) -> (Option<IssueMeta>, Option<String>) {
        let (backend, cipher) = (self.state.backend.as_ref(), &self.state.cipher);
        get_issue_unfiltered(backend, cipher, &self.target.uid, number)
            .await
            .unwrap()
    }

    async fn log(&self, by: &str, number: u64, new: NewTime<'_>) -> anyhow::Result<LoggedTime> {
        log(&self.state, &self.target, &viewer(by), number, &actor(by), new, EN).await
    }

    /// An entry on issue 1.
    async fn logged(&self, by: &str, spent: u32) -> String {
        self.log(by, 1, minutes(spent)).await.unwrap().id
    }

    async fn edit(&self, by: &str, id: &str, change: TimeEdit<'_>) -> anyhow::Result<LoggedTime> {
        let at = TimeRef { issue: 1, id };
        edit(&self.state, &self.target, &viewer(by), at, &actor(by), change, EN).await
    }

    async fn delete(&self, by: &str, id: &str) -> anyhow::Result<LoggedTime> {
        let at = TimeRef { issue: 1, id };
        delete(&self.state, &self.target, &viewer(by), at, &actor(by), false, EN).await
    }

    async fn read(&self, by: &str, number: u64) -> Option<IssueTime> {
        let entries = entries_of(&self.state, &self.target, number);
        list(&self.state, &self.target, &viewer(by), number, &reader(by), entries)
            .await
            .unwrap()
    }

    /// What `dev` reads of issue 1.
    async fn time(&self) -> (u64, Vec<TimeEntry>) {
        let time = self.read("dev", 1).await.unwrap();
        (
            time.spent,
            time.entries.into_iter().map(|logged| logged.entry).collect(),
        )
    }

    /// The same bucket, where `rival` lands right before a write of an entry whose
    /// name starts with `prefix`.
    fn raced(
        &self,
        prefix: &str,
        rival: impl Future<Output = ()> + Send + 'static,
    ) -> (TrackerState, Arc<Interrupted>) {
        let key = format!("repos/{}/issue-time/{prefix}", self.target.uid);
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
        (state, bucket)
    }
}

#[tokio::test]
async fn a_developer_and_an_assignee_log_their_time_and_nobody_else_does() {
    let lab = Lab::new().await;
    for by in ["dev", "assignee"] {
        let logged = lab.log(by, 1, minutes(30)).await.unwrap().entry;
        assert_eq!(logged.person, actor(by).person);
        assert_eq!((logged.minutes, logged.day.as_str(), logged.edited_at), (30, DAY, None));
    }
    // Having filed it gives no part in the work.
    for by in ["author", "stranger"] {
        assert_refused!(lab.log(by, 1, minutes(30)).await, Forbidden, "{by}");
    }
    assert_eq!(lab.time().await.0, 60);
}

#[tokio::test]
async fn everybody_is_told_the_total_and_only_developers_who_logged_what() {
    let lab = Lab::new().await;
    lab.logged("dev", 30).await;
    lab.logged("assignee", 12).await;
    for (by, people) in [
        ("dev", vec!["dev", "assignee"]),
        ("assignee", vec!["assignee"]),
        ("author", vec![]),
        ("stranger", vec![]),
    ] {
        let time = lab.read(by, 1).await.unwrap();
        assert_eq!((time.spent, time.unreadable), (42, 0), "{by}");
        let named: Vec<String> = time.entries.into_iter().map(|e| e.entry.person.username).collect();
        assert_eq!(named, people, "{by}");
    }
    // A record that lacks its uid belongs to nobody, a reader without one included.
    let nobody = TimeEntry {
        minutes: 1,
        ..TimeEntry::default()
    };
    let (backend, cipher) = (lab.state.backend.as_ref(), &lab.state.cipher);
    issue_time::add(backend, cipher, &lab.target.uid, 1, &nobody)
        .await
        .unwrap();
    for uid in [None, Some(Uid::default())] {
        let query = TimeQuery {
            uid,
            is_moderator: false,
        };
        let entries = entries_of(&lab.state, &lab.target, 1);
        let time = list(&lab.state, &lab.target, &Viewer::public(), 1, &query, entries).await;
        let time = time.unwrap().unwrap();
        assert_eq!((time.spent, time.entries.len()), (43, 0));
    }
}

#[tokio::test]
async fn an_entry_is_edited_by_whoever_logged_it_alone() {
    let lab = Lab::new().await;
    let id = lab.logged("assignee", 30).await;
    let more = TimeEdit {
        minutes: Some(45),
        ..TimeEdit::default()
    };
    assert_refused!(lab.edit("dev", &id, more).await, Forbidden, "a developer");
    // Who may not read it isn't told that it is there.
    let unread = assert_refused!(lab.edit("author", &id, more).await, NotFound, "the author");
    let missing = assert_refused!(lab.edit("author", "made-up", more).await, NotFound, "none");
    assert_eq!(unread, missing);

    let edited = lab.edit("assignee", &id, more).await.unwrap().entry;
    assert_eq!((edited.minutes, edited.day.as_str()), (45, DAY));
    assert!(edited.edited_at.is_some());
    let rest = TimeEdit {
        day: Some("2026-12-29"),
        note: Some("review"),
        ..TimeEdit::default()
    };
    let edited = lab.edit("assignee", &id, rest).await.unwrap().entry;
    assert_eq!(
        (edited.minutes, edited.day.as_str(), edited.note.as_str()),
        (45, "2026-12-29", "review")
    );
    assert_eq!(lab.time().await, (45, vec![edited]));
}

#[tokio::test]
async fn an_entry_is_deleted_by_whoever_logged_it_or_a_developer() {
    let lab = Lab::new().await;
    let (own, other, devs) = (
        lab.logged("assignee", 1).await,
        lab.logged("assignee", 2).await,
        lab.logged("dev", 4).await,
    );
    for by in ["author", "stranger"] {
        assert_refused!(lab.delete(by, &own).await, NotFound, "{by}");
    }
    assert_refused!(lab.delete("assignee", &devs).await, NotFound, "a developer's");
    assert_eq!(lab.delete("assignee", &own).await.unwrap().entry.minutes, 1);
    let gone = lab.delete("dev", &other).await.unwrap().entry;
    assert_eq!(gone.person, actor("assignee").person);
    assert_eq!(lab.time().await.0, 4);
    assert_refused!(lab.delete("dev", &own).await, NotFound, "again");
}

/// Somebody else signs up under the name once that account is gone.
#[tokio::test]
async fn whoever_takes_the_name_of_an_assignee_has_no_part_in_their_time() {
    let lab = Lab::new().await;
    let id = lab.logged("assignee", 30).await;
    let second = Actor {
        person: Person {
            username: "assignee".to_string(),
            uid: Uid::new(),
        },
        is_moderator: false,
    };
    let sees = Viewer::account(second.person.uid.clone(), false);
    let (state, target, at) = (&lab.state, &lab.target, TimeRef { issue: 1, id: &id });
    let logging = log(state, target, &sees, 1, &second, minutes(5), EN).await;
    assert_refused!(logging, Forbidden, "logging");
    let editing = edit(state, target, &sees, at, &second, TimeEdit::default(), EN).await;
    assert_refused!(editing, NotFound, "editing");
    let deleting = delete(state, target, &sees, at, &second, false, EN).await;
    assert_refused!(deleting, NotFound, "deleting");
    let theirs = TimeQuery {
        uid: Some(second.person.uid.clone()),
        is_moderator: false,
    };
    let entries = entries_of(state, target, 1);
    let time = list(state, target, &sees, 1, &theirs, entries).await.unwrap().unwrap();
    assert_eq!((time.spent, time.entries.len()), (30, 0));
}

#[tokio::test]
async fn whoever_is_no_longer_assigned_still_corrects_what_they_logged() {
    let lab = Lab::new().await;
    let id = lab.logged("assignee", 30).await;
    lab.rewrite(1, |issue| issue.assignees.clear()).await;
    assert_refused!(lab.log("assignee", 1, minutes(5)).await, Forbidden, "logging more");
    let less = TimeEdit {
        minutes: Some(3),
        ..TimeEdit::default()
    };
    lab.edit("assignee", &id, less).await.unwrap();
    assert_eq!(lab.time().await.0, 3);
    lab.delete("assignee", &id).await.unwrap();
    assert_eq!(lab.time().await.0, 0);
}

#[tokio::test]
async fn minutes_days_and_notes_are_held_to_their_limits() {
    let lab = Lab::new().await;
    let id = lab.logged("dev", 30).await;
    let long = "x".repeat(MAX_TIME_NOTE_BYTES + 1);
    let accents = "á".repeat(MAX_TIME_NOTE_BYTES / 2 + 1);
    let good = minutes(1);
    let wrong = [0, MAX_TIME_ENTRY_MINUTES + 1, u32::MAX]
        .map(|minutes| NewTime { minutes, ..good })
        .into_iter()
        .chain(
            [
                "",
                "today",
                "2026-02-30",
                "2026-1-1",
                " 2026-12-30",
                "9999-12-31",
                "２026-12",
            ]
            .map(|day| NewTime { day, ..good }),
        )
        .chain([long.as_str(), &accents, "a\u{1b}[31mb", "a\0b"].map(|note| NewTime { note, ..good }));
    for new in wrong {
        assert_refused!(lab.log("dev", 1, new).await, Invalid, "{new:.20?}");
        let change = TimeEdit {
            minutes: Some(new.minutes),
            day: Some(new.day),
            note: Some(new.note),
            dry_run: false,
        };
        assert_refused!(lab.edit("dev", &id, change).await, Invalid, "{new:.20?}");
    }
    let (today, tomorrow) = (today(), tomorrow());
    let note = "x".repeat(MAX_TIME_NOTE_BYTES);
    for new in [
        NewTime { day: &today, ..good },
        NewTime { day: &tomorrow, ..good },
        NewTime {
            minutes: MAX_TIME_ENTRY_MINUTES,
            note: &note,
            ..good
        },
        // Escaping it is up to whoever shows it.
        NewTime {
            note: "<script>alert(1)</script>",
            ..good
        },
    ] {
        lab.log("dev", 1, new).await.unwrap();
    }
    assert_eq!(lab.time().await.1.len(), 5);
}

async fn fill(lab: &Lab, entries: usize) {
    let (backend, cipher) = (lab.state.backend.as_ref(), &lab.state.cipher);
    let one = TimeEntry {
        person: actor("dev").person,
        minutes: 1,
        ..TimeEntry::default()
    };
    for _ in 0..entries {
        issue_time::add(backend, cipher, &lab.target.uid, 1, &one)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_issue_has_a_limit_of_entries_that_a_race_does_not_pass() {
    let lab = Lab::new().await;
    lab.file(2, false).await;
    fill(&lab, MAX_ISSUE_TIME_ENTRIES - 1).await;
    let (state, target) = (Arc::clone(&lab.state), lab.target.clone());
    let rival = async move {
        let by = "assignee";
        log(&state, &target, &viewer(by), 1, &actor(by), minutes(7), EN)
            .await
            .unwrap();
    };
    let (state, raced) = lab.raced("1-", rival);
    let late = log(&state, &lab.target, &viewer("dev"), 1, &actor("dev"), minutes(500), EN).await;
    assert_refused!(late, LimitReached, "the last place was taken");
    assert!(raced.happened().await);
    assert_eq!(lab.time().await.0, MAX_ISSUE_TIME_ENTRIES as u64 - 1 + 7);

    assert_refused!(lab.log("dev", 1, minutes(5)).await, LimitReached, "one too many");
    lab.log("dev", 2, minutes(5)).await.unwrap();
    let last = lab.read("assignee", 1).await.unwrap().entries.remove(0).id;
    lab.delete("assignee", &last).await.unwrap();
    lab.log("dev", 1, minutes(5)).await.unwrap();
}

#[tokio::test]
async fn entries_logged_at_once_all_count() {
    let lab = Lab::new().await;
    let logs = (1..=12).map(|spent| lab.log(if spent % 2 == 0 { "dev" } else { "assignee" }, 1, minutes(spent)));
    for logged in futures::future::join_all(logs).await {
        logged.unwrap();
    }
    let (spent, entries) = lab.time().await;
    assert_eq!((spent, entries.len()), (78, 12));
}

/// The same person in two tabs, or a developer deleting it: what landed first stays.
#[tokio::test]
async fn an_edit_never_writes_over_what_landed_meanwhile() {
    for deleted in [false, true] {
        let lab = Lab::new().await;
        let id = lab.logged("assignee", 30).await;
        let (state, target, same) = (Arc::clone(&lab.state), lab.target.clone(), id.clone());
        let rival = async move {
            let at = TimeRef { issue: 1, id: &same };
            let (me, dev) = ("assignee", "dev");
            let first = TimeEdit {
                minutes: Some(10),
                ..TimeEdit::default()
            };
            if deleted {
                delete(&state, &target, &viewer(dev), at, &actor(dev), false, EN).await
            } else {
                edit(&state, &target, &viewer(me), at, &actor(me), first, EN).await
            }
            .unwrap();
        };
        let (state, raced) = lab.raced(&format!("1-{id}"), rival);
        let at = TimeRef { issue: 1, id: &id };
        let second = TimeEdit {
            minutes: Some(20),
            ..TimeEdit::default()
        };
        let by = "assignee";
        let late = edit(&state, &lab.target, &viewer(by), at, &actor(by), second, EN).await;
        assert_refused!(late, Conflict, "deleted: {deleted}");
        assert!(raced.happened().await);
        assert_eq!(lab.time().await.0, if deleted { 0 } else { 10 });
    }
}

/// Nothing is said on the thread, which a lock is about, nor in its events.
#[tokio::test]
async fn time_is_logged_on_a_closed_and_locked_issue_without_an_event() {
    let lab = Lab::new().await;
    let closed = issue::close(&lab.state, &lab.target, &viewer("dev"), 1, "dev", EN).await;
    assert_eq!(closed.unwrap(), Cas::Ok);
    let lock = FlagChange {
        actor: "dev",
        is_moderator: true,
        flag: IssueFlag::Locked,
        enabled: true,
        expected_version: None,
    };
    let locked = issue::set_flag(&lab.state, &lab.target, &viewer("dev"), 1, lock, EN).await;
    assert_eq!(locked.unwrap(), Cas::Ok);
    let events = async || {
        let listed = issue::events::list(&lab.state, &lab.target, &viewer("dev"), 1).await;
        listed.unwrap().unwrap().events.len()
    };
    let before = (events().await, lab.stored(1).await);
    lab.logged("assignee", 30).await;
    assert_eq!((events().await, lab.stored(1).await), before);
}

#[tokio::test]
async fn when_the_issue_turns_confidential_whoever_cannot_see_it_is_out() {
    let lab = Lab::new().await;
    lab.rewrite(1, |issue| {
        issue.assignees.push("helper".to_string());
        issue.assignee_uids.insert("helper".to_string(), uid_of("helper"));
    })
    .await;
    let id = lab.logged("helper", 30).await;
    lab.rewrite(1, |issue| issue.confidential = true).await;

    assert!(lab.read("helper", 1).await.is_none());
    let missing = assert_refused!(lab.log("helper", 9, minutes(5)).await, NotFound, "no such issue");
    let missing = missing.replace("#9", "#1");
    let refused = assert_refused!(lab.log("helper", 1, minutes(5)).await, NotFound, "logging");
    assert_eq!(refused, missing);
    let refused = assert_refused!(lab.edit("helper", &id, TimeEdit::default()).await, NotFound, "editing");
    assert_eq!(refused, missing);
    let refused = assert_refused!(lab.delete("helper", &id).await, NotFound, "deleting");
    assert_eq!(refused, missing);

    assert_eq!(lab.read("author", 1).await.unwrap().spent, 30);
    lab.logged("assignee", 5).await;
    assert_eq!(lab.time().await.0, 35);
}

/// Core raises the floor for good when told that nothing else is in the way.
#[tokio::test]
async fn the_reader_floor_is_named_only_when_nothing_else_is_wrong() {
    let lab = Lab::new().await;
    lab.set_floor(TIME_READER_FLOOR - 1).await;
    assert_refused!(lab.log("dev", 1, minutes(0)).await, Invalid, "no time");
    assert_refused!(lab.log("author", 1, minutes(5)).await, Forbidden, "not theirs");
    assert_refused!(lab.log("dev", 9, minutes(5)).await, NotFound, "no issue");
    let dry = NewTime {
        dry_run: true,
        ..minutes(5)
    };
    assert_eq!(lab.log("dev", 1, dry).await.unwrap().id, "");
    assert_refused!(lab.log("dev", 1, minutes(5)).await, ReaderFloor, "a good one");

    let (state, target, sees) = (&lab.state, &lab.target, viewer("dev"));
    let estimate = async |number: u64, minutes: Option<u32>| {
        let change = IssueChange::SetTimeEstimate(minutes);
        issue::change(state, target, &sees, number, "dev", change, EN).await
    };
    assert_refused!(estimate(1, Some(0)).await, Invalid, "nothing to estimate");
    assert_refused!(estimate(9, Some(5)).await, NotFound, "no issue");
    assert_eq!(estimate(1, None).await.unwrap(), Cas::Ok);
    assert_refused!(estimate(1, Some(5)).await, ReaderFloor, "a good one");
    assert_eq!(lab.stored(1).await.0.unwrap().time_estimate, None);
    assert!(lab.time().await.1.is_empty());
}

#[tokio::test]
async fn a_dry_run_checks_all_that_the_write_does_and_stores_nothing() {
    let lab = Lab::new().await;
    let id = lab.logged("assignee", 30).await;
    let (state, target) = (&lab.state, &lab.target);
    let at = TimeRef { issue: 1, id: &id };
    let edit = TimeEdit {
        minutes: Some(5),
        dry_run: true,
        ..TimeEdit::default()
    };
    let would = lab.edit("assignee", &id, edit).await.unwrap().entry;
    assert_eq!((would.minutes, would.edited_at.is_some()), (5, true));
    assert_refused!(lab.edit("dev", &id, edit).await, Forbidden, "a developer");
    let deleted = delete(state, target, &viewer("dev"), at, &actor("dev"), true, EN).await;
    assert_eq!(deleted.unwrap().entry.minutes, 30);
    let refused = delete(state, target, &viewer("author"), at, &actor("author"), true, EN).await;
    assert_refused!(refused, NotFound, "the author");
    let log = NewTime {
        dry_run: true,
        ..minutes(5)
    };
    assert_refused!(lab.log("author", 1, log).await, Forbidden, "the author");
    let (spent, entries) = lab.time().await;
    assert_eq!((spent, entries[0].edited_at.as_ref()), (30, None));
}

#[tokio::test]
async fn an_edit_that_changes_nothing_is_not_marked_as_one() {
    let lab = Lab::new().await;
    let id = lab.logged("dev", 30).await;
    let same = TimeEdit {
        minutes: Some(30),
        day: Some(DAY),
        ..TimeEdit::default()
    };
    assert_eq!(lab.edit("dev", &id, same).await.unwrap().entry.edited_at, None);
    assert_eq!(lab.time().await.1[0].edited_at, None);
}

#[tokio::test]
async fn a_damaged_entry_is_counted_and_the_rest_still_add_up() {
    let lab = Lab::new().await;
    lab.logged("dev", 30).await;
    let id = damage(&lab).await;
    for (by, ids) in [("dev", vec![id]), ("assignee", vec![]), ("stranger", vec![])] {
        let time = lab.read(by, 1).await.unwrap();
        assert_eq!((time.spent, time.unreadable, time.unreadable_ids), (30, 1, ids), "{by}");
    }
}

/// An entry on issue 1 that can't be parsed; gives its id.
async fn damage(lab: &Lab) -> String {
    let entries = Collection::new_owned(format!("repos/{}/issue-time", lab.target.uid)).without_history();
    let id = format!("{:032}-0123abcd", 5);
    let name = format!("1-{id}");
    let (backend, cipher) = (lab.state.backend.as_ref(), &lab.state.cipher);
    let put = entries.put(backend, cipher, &name, &"not an entry", None);
    assert_eq!(put.await.unwrap(), Cas::Ok);
    id
}

#[tokio::test]
async fn a_damaged_entry_is_deleted_by_a_developer_and_missing_to_anybody_else() {
    let lab = Lab::new().await;
    lab.logged("dev", 30).await;
    let id = damage(&lab).await;
    for by in ["assignee", "author", "stranger"] {
        assert_refused!(lab.delete(by, &id).await, NotFound, "{by}");
        assert_refused!(lab.edit(by, &id, TimeEdit::default()).await, NotFound, "{by}");
    }
    assert_refused!(lab.edit("dev", &id, TimeEdit::default()).await, Forbidden, "edit");
    let gone = lab.delete("dev", &id).await.unwrap();
    assert!(gone.damaged);
    assert_eq!(gone.id, id);
    let time = lab.read("dev", 1).await.unwrap();
    assert_eq!((time.spent, time.unreadable), (30, 0));
    assert_refused!(lab.delete("dev", &id).await, NotFound, "again");
}

#[tokio::test]
async fn an_entry_of_another_issue_or_with_a_made_up_id_is_not_found() {
    let lab = Lab::new().await;
    lab.file(2, false).await;
    let of_other = lab.log("dev", 2, minutes(5)).await.unwrap().id;
    for id in [of_other.as_str(), "", "..", "1-2", "../issues/1"] {
        assert_refused!(lab.edit("dev", id, TimeEdit::default()).await, NotFound, "{id:?}");
        assert_refused!(lab.delete("dev", id).await, NotFound, "{id:?}");
    }
    assert_eq!(lab.read("dev", 2).await.unwrap().spent, 5);
}

#[tokio::test]
async fn the_time_estimate_has_its_limits_and_leaves_the_points_alone() {
    let lab = Lab::new().await;
    let (state, target, sees) = (&lab.state, &lab.target, viewer("dev"));
    let change = async |change: IssueChange<'_>| issue::change(state, target, &sees, 1, "dev", change, EN).await;
    assert_eq!(change(IssueChange::SetEstimate(Some(3))).await.unwrap(), Cas::Ok);
    for minutes in [0, MAX_ISSUE_TIME_ESTIMATE + 1] {
        let refused = change(IssueChange::SetTimeEstimate(Some(minutes))).await;
        assert_refused!(refused, Invalid, "{minutes}");
    }
    for minutes in [Some(1), Some(MAX_ISSUE_TIME_ESTIMATE), None] {
        assert_eq!(change(IssueChange::SetTimeEstimate(minutes)).await.unwrap(), Cas::Ok);
        let issue = lab.stored(1).await.0.unwrap();
        assert_eq!((issue.time_estimate, issue.estimate), (minutes, Some(3)));
        assert_eq!(lab.read("stranger", 1).await.unwrap().estimate, minutes);
    }
}

/// The changes of the time estimate of issue 1 that `reader` is told of, who sees what
/// `by` does of the rest, and how many events there are.
async fn told(lab: &Lab, by: &str, reader: &TimeQuery) -> (Vec<(Option<u32>, Option<u32>)>, usize) {
    let listed = issue::events::list_read_by(&lab.state, &lab.target, &viewer(by), 1, reader).await;
    let events = listed.unwrap().unwrap().events;
    let count = events.len();
    let changes = events.into_iter().filter_map(|(_, event)| match event.kind {
        IssueEventKind::TimeEstimateChanged { from, to } => Some((from, to)),
        _ => None,
    });
    (changes.collect(), count)
}

/// An event is of an account by its name and its date, as it holds no uid.
#[tokio::test]
async fn who_changed_the_time_estimate_is_told_as_who_logged_time_is() {
    let lab = Lab::new().await;
    let account = |uid: Uid, created_at: &str| NamedAccount {
        uid,
        created_at: Some(created_at.to_string()),
        vouched_since: None,
    };
    for name in ["author", "assignee", "stranger"] {
        let account = account(uid_of(name), "2020-01-01 00:00:00");
        lab.fake.accounts.lock().unwrap().insert(name.to_string(), account);
    }
    for (by, minutes) in [
        ("dev", Some(60)),
        ("author", Some(90)),
        ("dev", Some(90)),
        ("dev", None),
    ] {
        let change = IssueChange::SetTimeEstimate(minutes);
        let changed = issue::change(&lab.state, &lab.target, &viewer(by), 1, by, change, EN).await;
        assert_eq!(changed.unwrap(), Cas::Ok);
    }
    let points = IssueChange::SetEstimate(Some(3));
    let changed = issue::change(&lab.state, &lab.target, &viewer("dev"), 1, "dev", points, EN).await;
    assert_eq!(changed.unwrap(), Cas::Ok);

    let all = vec![(None, Some(60)), (Some(60), Some(90)), (Some(90), None)];
    let own = vec![(Some(60), Some(90))];
    assert_eq!(told(&lab, "dev", &reader("dev")).await, (all, 4));
    assert_eq!(told(&lab, "author", &reader("author")).await, (own, 2));
    let nobody = TimeQuery {
        uid: Some(Uid::from(String::new())),
        is_moderator: false,
    };
    for (by, reader) in [
        ("assignee", reader("assignee")),
        ("stranger", reader("stranger")),
        ("stranger", TimeQuery::default()),
        ("stranger", nobody),
    ] {
        assert_eq!(told(&lab, by, &reader).await, (Vec::new(), 1), "{by} {reader:?}");
    }

    // Their account is deleted, and somebody else takes the name.
    let second = account(uid_of("second"), "2100-01-01 00:00:00");
    lab.fake.accounts.lock().unwrap().insert("author".to_string(), second);
    for name in ["author", "second"] {
        assert_eq!(told(&lab, name, &reader(name)).await.0, Vec::new(), "{name}");
    }
}

/// As many as anybody else gets, and nothing that says some were left out.
#[tokio::test]
async fn changes_of_the_time_estimate_left_out_give_their_place_to_older_events() {
    let lab = Lab::new().await;
    let (backend, cipher) = (lab.state.backend.as_ref(), &lab.state.cipher);
    let add = async |kind: IssueEventKind| {
        let event = IssueEvent {
            actor: Some("dev".to_string()),
            kind,
            ..IssueEvent::default()
        };
        add_issue_event(backend, cipher, &lab.target.uid, 1, &event)
            .await
            .unwrap();
    };
    for _ in 0..3 {
        add(IssueEventKind::Locked).await;
    }
    for minutes in 0..u32::try_from(MAX_EVENTS_READ).unwrap() {
        let (from, to) = (None, Some(minutes));
        add(IssueEventKind::TimeEstimateChanged { from, to }).await;
    }
    let listed = issue::events::list(&lab.state, &lab.target, &viewer("stranger"), 1).await;
    let listed = listed.unwrap().unwrap();
    assert_eq!((listed.events.len(), listed.partial), (3, false));
}
