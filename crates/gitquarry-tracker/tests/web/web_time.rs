//! Time on the loopback routes: that of a hidden issue is told to nobody who may not
//! see it, alone or added up in a milestone.

use crate::counting::CountingBackend;
use crate::web_confidential::{HIDDEN, Repos, call, damage, developer, public_issue, put, repos};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use gitquarry_tracker::domain::milestone;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_questions::Person;
use gitquarry_tracker::storage::issue_time::{self, TimeEntry};
use gitquarry_tracker::storage::issues::IssueMeta;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{IssueTimeDto, MilestoneTimeDto, TIME_PARAM, TimeEntryDto, VIEWER_PARAM, Viewer};
use http_body_util::BodyExt;
use s3db::{Backend, Cas, Collection};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

const NOTE: &str = "zanahoria note";
const TOTALS: [&str; 2] = ["milestones?time_totals=1", "milestones/1?time_totals=1"];

fn actor(uid: &Uid, is_moderator: bool) -> Value {
    json!({ "username": "bob", "uid": uid, "is_moderator": is_moderator })
}

fn read_as(issue: u64, reader: &Value) -> String {
    let mut url = reqwest::Url::parse("http://tracker/").unwrap();
    url.query_pairs_mut().append_pair(TIME_PARAM, &reader.to_string());
    format!("issues/{issue}/time?{}", url.query().unwrap())
}

async fn logged(r: &Repos, target: &TrackerTarget, issue: u64, minutes: u32, by: &Uid) -> String {
    let entry = TimeEntry {
        person: Person {
            username: "bob".to_string(),
            uid: by.clone(),
        },
        minutes,
        day: "2026-12-30".to_string(),
        note: NOTE.to_string(),
        ..TimeEntry::default()
    };
    let key = issue_time::add(r.state.backend.as_ref(), &r.state.cipher, &target.uid, issue, &entry).await;
    key.unwrap().id().to_string()
}

#[tokio::test]
async fn the_time_of_a_hidden_issue_is_as_unreachable_as_one_never_logged() {
    let r = repos().await;
    let bob = Uid::new();
    let id = logged(&r, &r.with, HIDDEN, 30, &bob).await;
    let reads = [
        format!("issues/{HIDDEN}/time"),
        read_as(HIDDEN, &json!({ "uid": bob })),
        read_as(HIDDEN, &json!({ "uid": bob, "is_moderator": true })),
    ];
    let mut writes = Vec::new();
    // Bob logged it and is a moderator as far as core said: the viewer decides.
    for by in [actor(&bob, false), actor(&bob, true), actor(&Uid::new(), true)] {
        let log = json!({ "actor": by, "minutes": 5, "day": "2026-12-30" });
        writes.push(("time".to_string(), log.clone()));
        for (field, value) in [("minutes", json!(0)), ("day", json!("soon")), ("dry_run", json!(true))] {
            let mut log = log.clone();
            log[field] = value;
            writes.push(("time".to_string(), log));
        }
        for id in [id.as_str(), "made-up"] {
            writes.push((format!("time/{id}/edit"), json!({ "actor": by, "minutes": 5 })));
            writes.push((format!("time/{id}/delete"), json!({ "actor": by })));
            writes.push((format!("time/{id}/delete"), json!({ "actor": by, "dry_run": true })));
        }
    }

    let lost = Viewer::account(bob.clone(), false);
    for viewer in [None, Some(&Viewer::public()), Some(&lost)] {
        for route in &reads {
            let with = call(&r.state, &r.with, route, viewer, None).await;
            let without = call(&r.state, &r.without, route, viewer, None).await;
            assert_eq!(with.status, StatusCode::NOT_FOUND, "{route}: {}", with.body);
            assert_eq!(with.comparable(), without.comparable(), "{route} for {viewer:?}");
        }
        for (route, body) in &writes {
            let route = format!("issues/{HIDDEN}/{route}");
            let with = call(&r.state, &r.with, &route, viewer, Some(body)).await;
            let without = call(&r.state, &r.without, &route, viewer, Some(body)).await;
            assert!(with.status.is_client_error(), "{route} {body}: {}", with.body);
            assert_eq!(with.comparable(), without.comparable(), "{route} {body} for {viewer:?}");
        }
    }
    let all = read_as(HIDDEN, &json!({ "is_moderator": true }));
    let after = call(&r.state, &r.with, &all, Some(&developer()), None).await;
    let after: IssueTimeDto = serde_json::from_value(after.json()).unwrap();
    assert_eq!((after.spent, after.entries.len()), (30, 1));
    assert_eq!(after.entries[0].id, id);
}

#[tokio::test]
async fn an_entry_goes_from_logged_to_deleted_over_the_routes() {
    let r = repos().await;
    let bob = Uid::new();
    let post = async |route: &str, body: Value| {
        let answer = call(&r.state, &r.with, &format!("issues/1/{route}"), None, Some(&body)).await;
        assert_eq!(answer.status, StatusCode::OK, "{route} {body}: {}", answer.body);
        serde_json::from_value::<TimeEntryDto>(answer.json()).unwrap()
    };
    let by = actor(&bob, true);
    let log = json!({ "actor": by, "minutes": 90, "day": "2026-12-30", "note": NOTE });
    let entry = post("time", log).await;
    assert_eq!(
        (entry.issue, entry.minutes, entry.person.uid.clone()),
        (1, 90, bob.clone())
    );
    let at = format!("time/{}", entry.id);
    let edited = post(&format!("{at}/edit"), json!({ "actor": by, "minutes": 60 })).await;
    assert_eq!((edited.minutes, edited.note.as_str()), (60, NOTE));
    let set = json!({ "actor": "bob", "change": { "op": "set_time_estimate", "value": 120 } });
    let set = call(&r.state, &r.with, "issues/1/change", None, Some(&set)).await;
    assert_eq!(set.body, "true");

    let read = async |query: Value| {
        let answer = call(&r.state, &r.with, &read_as(1, &query), None, None).await;
        serde_json::from_value::<IssueTimeDto>(answer.json()).unwrap()
    };
    let anybody = read(json!({})).await;
    assert_eq!((anybody.spent, anybody.estimate), (60, Some(120)));
    assert!(anybody.entries.is_empty());
    assert_eq!(read(json!({ "uid": bob })).await.entries, std::slice::from_ref(&edited));
    let issue = call(&r.state, &r.with, "issues/1", None, None).await;
    assert_eq!(issue.json()["time_estimate"], 120, "{}", issue.body);

    assert_eq!(post(&format!("{at}/delete"), json!({ "actor": by })).await, edited);
    assert_eq!(read(json!({ "is_moderator": true })).await.spent, 0);
}

#[tokio::test]
async fn what_cannot_be_read_well_is_refused() {
    let r = repos().await;
    let log = |actor: Value| json!({ "actor": actor, "minutes": 5, "day": "2026-12-30" });
    for actor in [
        json!({ "username": "bob", "uid": "", "is_moderator": true }),
        json!({ "username": "bob", "uid": "../x", "is_moderator": true }),
        json!({ "username": "", "uid": Uid::new(), "is_moderator": true }),
    ] {
        let answer = call(&r.state, &r.with, "issues/1/time", None, Some(&log(actor))).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);
    }
    for minutes in [json!(-5), json!(1.5), json!("5"), json!(4_294_967_296u64), Value::Null] {
        let mut body = log(actor(&Uid::new(), true));
        body["minutes"] = minutes;
        let answer = call(&r.state, &r.with, "issues/1/time", None, Some(&body)).await;
        assert!(answer.status.is_client_error(), "{body}: {}", answer.body);
    }
    for reader in [json!("x"), json!({ "uid": "me" }), json!({ "is_moderator": "yes" })] {
        let answer = call(&r.state, &r.with, &read_as(1, &reader), None, None).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{reader}: {}", answer.body);
    }
}

/// On milestone 1 of both repos #10, estimated, and #11, closed and without an
/// estimate; in the one with hidden issues also #12, read by [`Repos::reader`], and
/// #13, which only developers see. #1 is on none.
async fn on_milestones() -> Repos {
    let r = repos().await;
    let by = Uid::new();
    for target in [&r.without, &r.with] {
        for title in ["v1", "v2"] {
            milestone::create(&r.state, target, title, "", "", "").await.unwrap();
        }
        let on_it = |number: u64, time_estimate: Option<u32>| IssueMeta {
            milestone: Some(1),
            time_estimate,
            ..public_issue(number)
        };
        put(&r.state, target, &on_it(10, Some(60))).await;
        let closed = IssueMeta {
            state: gitquarry_wire::tracker::CLOSED_STATE_ID.to_string(),
            ..on_it(11, None)
        };
        put(&r.state, target, &closed).await;
        for (issue, minutes) in [(1, 1000), (10, 10), (10, 20), (11, 5)] {
            logged(&r, target, issue, minutes, &by).await;
        }
        if target.uid != r.with.uid {
            continue;
        }
        let reader = r.reader.uid().unwrap().clone();
        for (number, estimate, readers, minutes) in [(12, Some(100), vec![reader], 200), (13, None, Vec::new(), 400)] {
            let hidden = IssueMeta {
                confidential: true,
                readers,
                ..on_it(number, estimate)
            };
            put(&r.state, target, &hidden).await;
            logged(&r, target, number, minutes, &by).await;
        }
    }
    r
}

fn total(spent: u64, estimated: u64, without_estimate: u32) -> MilestoneTimeDto {
    MilestoneTimeDto {
        spent,
        estimated,
        without_estimate,
        partial: false,
    }
}

/// The time of milestone `number` in an answer with one or all of them.
fn time_in(answer: &Value, number: u64) -> MilestoneTimeDto {
    let milestones = answer.as_array().cloned().unwrap_or_else(|| vec![answer.clone()]);
    let found = milestones.iter().find(|milestone| milestone["number"] == number);
    serde_json::from_value(found.unwrap()["time"].clone()).unwrap()
}

#[tokio::test]
async fn a_milestone_adds_up_the_time_of_the_issues_each_viewer_sees() {
    let r = on_milestones().await;
    let other = Viewer::account(Uid::new(), false);
    for route in TOTALS {
        for viewer in [None, Some(&Viewer::public()), Some(&other)] {
            let with = call(&r.state, &r.with, route, viewer, None).await;
            let without = call(&r.state, &r.without, route, viewer, None).await;
            assert_eq!(time_in(&with.json(), 1), total(35, 60, 1), "{route} {viewer:?}");
            assert_eq!(time_in(&without.json(), 1), total(35, 60, 1), "{route} {viewer:?}");
        }
        let reader = call(&r.state, &r.with, route, Some(&r.reader), None).await;
        assert_eq!(time_in(&reader.json(), 1), total(235, 160, 1), "{route}");
        let sees = call(&r.state, &r.with, route, Some(&developer()), None).await;
        assert_eq!(time_in(&sees.json(), 1), total(635, 160, 2), "{route}");
    }
    let all = call(&r.state, &r.with, TOTALS[0], None, None).await;
    assert_eq!(time_in(&all.json(), 2), MilestoneTimeDto::default());
    let unasked = call(&r.state, &r.with, "milestones/1?reconcile=1", None, None).await;
    assert!(unasked.json().get("time").is_none(), "{}", unasked.body);
}

/// One process, whose memory lasts from one call to the next.
struct Process<'a> {
    r: &'a Repos,
    router: axum::Router,
}

impl<'a> Process<'a> {
    fn of(r: &'a Repos) -> Self {
        let router = gitquarry_tracker::web::router(Arc::clone(&r.state));
        Process { r, router }
    }

    async fn send(&self, route: &str, viewer: &Viewer, body: Option<Value>) -> Value {
        let resp = self.answer(route, viewer, body).await;
        assert_eq!(resp.status(), StatusCode::OK, "{route}");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn status(&self, route: &str, viewer: &Viewer) -> StatusCode {
        self.answer(route, viewer, None).await.status()
    }

    async fn answer(&self, route: &str, viewer: &Viewer, body: Option<Value>) -> Response {
        let mut url = reqwest::Url::parse("http://tracker/_internal/")
            .unwrap()
            .join(route)
            .unwrap();
        url.query_pairs_mut()
            .append_pair("uid", self.r.with.uid.as_str())
            .append_pair(VIEWER_PARAM, &serde_json::to_string(viewer).unwrap());
        let uri = format!("{}?{}", url.path(), url.query().unwrap());
        let request = match body {
            Some(body) => Request::post(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())),
            None => Request::get(uri).body(Body::empty()),
        };
        self.router.clone().oneshot(request.unwrap()).await.unwrap()
    }

    async fn time(&self, milestone: u64, viewer: &Viewer) -> MilestoneTimeDto {
        let route = format!("milestones/{milestone}?time_totals=1");
        time_in(&self.send(&route, viewer, None).await, milestone)
    }

    async fn change(&self, issue: u64, op: &str, value: Value) {
        // Publishing an issue needs the version that whoever does it was shown.
        let shown = self.send(&format!("issues/{issue}"), &developer(), None).await;
        let body = json!({
            "actor": "carol", "change": { "op": op, "value": value }, "confirmed_version": shown["version"],
        });
        let route = format!("issues/{issue}/change");
        assert_eq!(self.send(&route, &developer(), Some(body)).await, true, "{route} {op}");
    }
}

/// What a developer was told, and is kept, goes to nobody else, and no order of
/// asking mixes them up.
#[tokio::test]
async fn totals_follow_each_write_and_each_viewer_in_one_process() {
    let r = on_milestones().await;
    let one = Process::of(&r);
    let (dev, public) = (developer(), Viewer::public());
    assert_eq!(one.time(1, &public).await, total(35, 60, 1));
    assert_eq!(one.time(1, &dev).await, total(635, 160, 2));
    assert_eq!(one.time(1, &public).await, total(35, 60, 1));
    assert_eq!(one.time(1, &r.reader).await, total(235, 160, 1));

    let by = actor(&Uid::new(), true);
    let log = json!({ "actor": by, "minutes": 3, "day": "2026-12-30" });
    let entry = one.send("issues/10/time", &dev, Some(log)).await;
    assert_eq!(one.time(1, &public).await, total(38, 60, 1));
    let at = format!("issues/10/time/{}", entry["id"].as_str().unwrap());
    let edit = json!({ "actor": by, "minutes": 4 });
    one.send(&format!("{at}/edit"), &dev, Some(edit)).await;
    assert_eq!(one.time(1, &public).await, total(39, 60, 1));
    one.send(&format!("{at}/delete"), &dev, Some(json!({ "actor": by })))
        .await;
    assert_eq!(one.time(1, &public).await, total(35, 60, 1));

    one.change(11, "set_time_estimate", json!(7)).await;
    assert_eq!(one.time(1, &public).await, total(35, 67, 0));
    one.change(10, "set_milestone", json!(2)).await;
    assert_eq!(one.time(1, &public).await, total(5, 7, 0));
    assert_eq!(one.time(2, &public).await, total(30, 60, 0));
    one.change(10, "set_confidential", json!(true)).await;
    assert_eq!(one.time(2, &public).await, MilestoneTimeDto::default());
    assert_eq!(one.time(2, &dev).await, total(30, 60, 0));
    one.change(13, "set_confidential", json!(false)).await;
    assert_eq!(one.time(1, &public).await, total(405, 7, 1));
}

#[tokio::test]
async fn totals_kept_by_one_process_leave_out_an_issue_that_another_marks() {
    let r = on_milestones().await;
    let (one, other) = (Process::of(&r), Process::of(&r));
    let public = Viewer::public();
    assert_eq!(one.time(1, &public).await, total(35, 60, 1));
    other.change(10, "set_confidential", json!(true)).await;
    assert_eq!(one.time(1, &public).await, total(5, 0, 1));
}

/// Every visit to an issue's page asks for its time, signed in or not.
#[tokio::test]
async fn the_time_of_an_issue_is_read_once_and_again_after_a_write() {
    const ENTRIES: usize = 20;
    let r = repos().await;
    let bob = Uid::new();
    for _ in 0..ENTRIES {
        logged(&r, &r.with, 1, 2, &bob).await;
    }
    logged(&r, &r.with, 3, 7, &bob).await;
    let counting = CountingBackend::wrap(Arc::clone(&r.state.backend));
    let state = TrackerState {
        backend: Arc::clone(&counting) as Arc<dyn Backend>,
        ..(*r.state).clone()
    };
    let one = Process {
        r: &r,
        router: gitquarry_tracker::web::router(Arc::new(state)),
    };
    let (dev, public) = (developer(), Viewer::public());
    let read = async |issue: u64, viewer: &Viewer, reader: Value| {
        let answer = one.send(&read_as(issue, &reader), viewer, None).await;
        serde_json::from_value::<IssueTimeDto>(answer).unwrap()
    };
    let cost = async |issue: u64| {
        let before = counting.counts().gets;
        let spent = read(issue, &public, json!({})).await.spent;
        (spent, counting.counts().gets - before)
    };

    let (spent, gets) = cost(1).await;
    assert!(spent == 40 && gets > ENTRIES, "{spent} {gets}");
    // The issue itself, which says who sees it, is read every time.
    let (spent, gets) = cost(1).await;
    assert!(spent == 40 && (1..=2).contains(&gets), "{spent} {gets}");
    let (spent, gets) = cost(3).await;
    assert!(spent == 7 && gets <= 3, "{spent} {gets}");

    // What is kept is the same for all, and each is told their part.
    for (viewer, reader, entries) in [
        (&dev, json!({ "is_moderator": true }), ENTRIES),
        (&public, json!({ "uid": bob }), ENTRIES),
        (&public, json!({ "uid": Uid::new() }), 0),
        (&public, json!({}), 0),
    ] {
        let told = read(1, viewer, reader).await;
        assert_eq!((told.spent, told.entries.len()), (40, entries));
    }

    let log = json!({ "actor": actor(&bob, true), "minutes": 3, "day": "2026-12-30" });
    one.send("issues/1/time", &dev, Some(log)).await;
    assert_eq!(read(1, &public, json!({})).await.spent, 43);
}

#[tokio::test]
async fn time_kept_by_one_process_is_not_told_of_an_issue_that_another_marks() {
    let r = repos().await;
    let bob = Uid::new();
    logged(&r, &r.with, 1, 30, &bob).await;
    let (one, other) = (Process::of(&r), Process::of(&r));
    let route = read_as(1, &json!({ "uid": bob }));
    assert_eq!(one.send(&route, &Viewer::public(), None).await["spent"], 30);
    other.change(1, "set_confidential", json!(true)).await;
    assert_eq!(one.status(&route, &Viewer::public()).await, StatusCode::NOT_FOUND);
    assert_eq!(one.send(&route, &developer(), None).await["spent"], 30);
}

/// Whoever may not be told of a damaged issue, which may be confidential, isn't; a
/// damaged entry is on an issue they see.
#[tokio::test]
async fn totals_that_may_lack_something_say_so_to_whoever_may_know() {
    let r = on_milestones().await;
    let (dev, public) = (developer(), Viewer::public());
    damage(&r.state, &r.with, 13).await;
    let one = Process::of(&r);
    assert_eq!(one.time(1, &public).await, total(35, 60, 1));
    let partial = MilestoneTimeDto {
        partial: true,
        ..total(235, 160, 1)
    };
    assert_eq!(one.time(1, &dev).await, partial);

    let entries = Collection::new_owned(format!("repos/{}/issue-time", r.with.uid)).without_history();
    for (issue, partial) in [(12, false), (11, true)] {
        let name = format!("{issue}-{:032}-0123abcd", 5);
        let (backend, cipher) = (r.state.backend.as_ref(), &r.state.cipher);
        let put = entries.put(backend, cipher, &name, &"not an entry", None).await;
        assert_eq!(put.unwrap(), Cas::Ok);
        let told = Process::of(&r).time(1, &public).await;
        assert_eq!(
            told,
            MilestoneTimeDto {
                partial,
                ..total(35, 60, 1)
            },
            "#{issue}"
        );
    }
}
