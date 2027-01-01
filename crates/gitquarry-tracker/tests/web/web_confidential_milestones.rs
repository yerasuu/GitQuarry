//! The issue counters of a milestone with confidential issues on it: those stored
//! are for anybody, and whoever sees more is told of more.

use crate::web_confidential::{Repos, call, damage, developer, public_issue, put, repos};

use axum::http::StatusCode;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_tracker::domain::milestone;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, issues_collection};
use gitquarry_tracker::storage::milestones::milestones_collection;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{CLOSED_STATE_ID, Viewer};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Semaphore;

const STORED: [&str; 2] = ["milestones", "milestones/1"];
const RECONCILED: [&str; 2] = ["milestones?reconcile=1", "milestones/1?reconcile=1"];

/// On milestone 1 of both repos #10, open, and #11, closed; in the one with
/// hidden issues also #12, open and read by [`Repos::reader`], and #13, closed.
async fn on_milestones() -> Repos {
    let r = repos().await;
    let on_it = |number: u64, closed: bool| IssueMeta {
        milestone: Some(1),
        state: if closed {
            CLOSED_STATE_ID.to_string()
        } else {
            String::new()
        },
        ..public_issue(number)
    };
    for target in [&r.without, &r.with] {
        let created = milestone::create(&r.state, target, "v1", "", "", "").await.unwrap();
        assert_eq!(created.number, 1);
        put(&r.state, target, &on_it(10, false)).await;
        put(&r.state, target, &on_it(11, true)).await;
    }
    let confidential = |issue: IssueMeta, readers: Vec<Uid>| IssueMeta {
        confidential: true,
        readers,
        ..issue
    };
    let reader = r.reader.uid().unwrap().clone();
    put(&r.state, &r.with, &confidential(on_it(12, false), vec![reader])).await;
    put(&r.state, &r.with, &confidential(on_it(13, true), Vec::new())).await;
    r
}

async fn counts(r: &Repos, target: &TrackerTarget, route: &str, viewer: Option<&Viewer>) -> (u64, u64) {
    let answer = call(&r.state, target, route, viewer, None).await;
    assert_eq!(answer.status, StatusCode::OK, "{route}: {}", answer.body);
    let mut milestone = answer.json();
    if milestone.is_array() {
        milestone = milestone[0].take();
    }
    let count = |field: &str| milestone[field].as_u64().unwrap();
    (count("open_issues"), count("closed_issues"))
}

#[tokio::test]
async fn each_viewer_is_told_of_the_issues_they_may_see() {
    let r = on_milestones().await;
    let other = Viewer::account(Uid::new(), false);
    // The first to ask has the stored counters written.
    assert_eq!(counts(&r, &r.with, RECONCILED[0], Some(&developer())).await, (2, 2));
    assert_eq!(counts(&r, &r.without, RECONCILED[0], None).await, (1, 1));
    for route in STORED.into_iter().chain(RECONCILED) {
        for viewer in [None, Some(&Viewer::public()), Some(&other)] {
            assert_eq!(counts(&r, &r.with, route, viewer).await, (1, 1), "{route} {viewer:?}");
            assert_eq!(counts(&r, &r.without, route, viewer).await, (1, 1), "{route}");
        }
    }
    for route in RECONCILED {
        assert_eq!(counts(&r, &r.with, route, Some(&r.reader)).await, (2, 1), "{route}");
        assert_eq!(counts(&r, &r.with, route, Some(&developer())).await, (2, 2), "{route}");
    }
}

#[tokio::test]
async fn writing_to_a_hidden_issue_moves_no_stored_counter() {
    let r = on_milestones().await;
    counts(&r, &r.with, RECONCILED[0], None).await;
    let sees = developer();
    let edit = json!({
        "actor": "carol", "title": "t", "body": "b", "labels_csv": "", "assignees_csv": "", "milestone": 1,
    });
    let set = |value: Value| json!({ "actor": "carol", "change": { "op": "set_milestone", "value": value } });
    for (route, body, seen) in [
        ("issues/12/close", json!({ "actor": "carol" }), (1, 3)),
        ("issues/12/reopen", json!({ "actor": "carol" }), (2, 2)),
        (
            "issues/12/transition",
            json!({ "actor": "carol", "state": "closed" }),
            (1, 3),
        ),
        ("issues/13/change", set(Value::Null), (1, 2)),
        ("issues/13/change", set(json!(1)), (1, 3)),
        ("issues/2/edit", edit, (2, 3)),
    ] {
        let answer = call(&r.state, &r.with, route, Some(&sees), Some(&body)).await;
        assert_eq!(answer.status, StatusCode::OK, "{route}: {}", answer.body);
        assert_eq!(counts(&r, &r.with, STORED[0], None).await, (1, 1), "{route}");
        assert_eq!(counts(&r, &r.with, RECONCILED[0], Some(&sees)).await, seen, "{route}");
        assert_eq!(counts(&r, &r.with, STORED[0], None).await, (1, 1), "{route}");
    }
    let (issue, _) = get_issue_unfiltered(r.state.backend.as_ref(), &r.state.cipher, &r.with.uid, 2)
        .await
        .unwrap();
    assert!(issue.unwrap().confidential);
}

/// The stored counter may be right about the one that can't be read (#918), and
/// says nothing of the confidential ones.
#[tokio::test]
async fn a_damaged_issue_does_not_mix_up_the_two_counts() {
    let r = on_milestones().await;
    counts(&r, &r.with, RECONCILED[0], None).await;
    damage(&r.state, &r.with, 10).await;
    for route in RECONCILED {
        assert_eq!(counts(&r, &r.with, route, None).await, (1, 1), "{route}");
        assert_eq!(counts(&r, &r.with, route, Some(&developer())).await, (2, 2), "{route}");
    }
    assert_eq!(counts(&r, &r.with, STORED[1], None).await, (1, 1));
}

/// `r.state` as the process that `action` lands in the middle of, right before its
/// first write to `key`.
fn interrupted(
    r: &Repos,
    key: String,
    action: impl Future<Output = ()> + Send + 'static,
) -> (Arc<TrackerState>, Arc<Interrupted>) {
    let backend = Arc::new(Interrupted::new(Arc::clone(&r.state.backend), Before::Put, key, action));
    let state = TrackerState {
        backend: Arc::clone(&backend) as Arc<dyn s3db::Backend>,
        ..(*r.state).clone()
    };
    (Arc::new(state), backend)
}

fn milestone_key(r: &Repos) -> String {
    milestones_collection(&r.with.uid).key("1").unwrap()
}

/// Makes #10, open and public until then, confidential.
async fn mark(state: Arc<TrackerState>, target: TrackerTarget) {
    let body = json!({ "actor": "carol", "change": { "op": "set_confidential", "value": true } });
    let answer = call(&state, &target, "issues/10/change", Some(&developer()), Some(&body)).await;
    assert_eq!((answer.status, answer.body.as_str()), (StatusCode::OK, "true"));
}

#[tokio::test]
async fn a_count_made_before_a_mark_is_not_stored_after_it() {
    for route in RECONCILED {
        // The stored counters are still those of an empty milestone.
        let r = on_milestones().await;
        let (state, raced) = interrupted(&r, milestone_key(&r), mark(Arc::clone(&r.state), r.with.clone()));
        let answer = call(&state, &r.with, route, None, None).await;
        assert_eq!(answer.status, StatusCode::OK, "{route}: {}", answer.body);
        assert!(raced.happened().await, "{route}");
        assert_eq!(counts(&r, &r.with, STORED[1], None).await, (0, 1), "{route}");
    }

    let r = on_milestones().await;
    let (state, raced) = interrupted(&r, milestone_key(&r), mark(Arc::clone(&r.state), r.with.clone()));
    let recounted = milestone::recount(&state, &r.with, 1).await.unwrap().unwrap();
    assert!(raced.happened().await);
    assert_eq!((recounted.open_issues, recounted.closed_issues), (0, 1));
    assert_eq!(counts(&r, &r.with, STORED[1], None).await, (0, 1));
}

/// The issue is out of the counters by then, and still public for whoever counts.
#[tokio::test]
async fn a_count_stored_right_before_an_issue_is_marked_does_not_stay() {
    let r = on_milestones().await;
    counts(&r, &r.with, RECONCILED[1], None).await;
    let (other, target) = (Arc::clone(&r.state), r.with.clone());
    let count = async move {
        milestone::recount(&other, &target, 1).await.unwrap();
    };
    let key = issues_collection(&r.with.uid).key("10").unwrap();
    let (state, raced) = interrupted(&r, key, count);

    mark(state, r.with.clone()).await;

    assert!(raced.happened().await);
    assert_eq!(counts(&r, &r.with, STORED[1], None).await, (0, 1));
}

/// As above, but it is only stored once the mark is done and the counters right.
#[tokio::test]
async fn a_count_made_right_before_an_issue_is_marked_is_not_stored_later() {
    let r = on_milestones().await;
    counts(&r, &r.with, RECONCILED[1], None).await;
    let [counted, marked] = [(); 2].map(|()| Arc::new(Semaphore::new(0)));
    let (tell, wait) = (Arc::clone(&counted), Arc::clone(&marked));
    let (reading, stalled) = interrupted(&r, milestone_key(&r), async move {
        tell.add_permits(1);
        wait.acquire().await.unwrap().forget();
    });
    let (reader, reads) = tokio::sync::oneshot::channel();
    let target = r.with.clone();
    let count = async move {
        let read = tokio::spawn(async move { call(&reading, &target, RECONCILED[1], None, None).await.status });
        counted.acquire().await.unwrap().forget();
        reader.send(read).unwrap();
    };
    let key = issues_collection(&r.with.uid).key("10").unwrap();
    let (state, raced) = interrupted(&r, key, count);

    mark(state, r.with.clone()).await;
    assert!(raced.happened().await);
    marked.add_permits(1);

    assert_eq!(reads.await.unwrap().await.unwrap(), StatusCode::OK);
    assert!(stalled.happened().await);
    assert_eq!(counts(&r, &r.with, STORED[1], None).await, (0, 1));
}

#[tokio::test]
async fn an_issue_marked_before_its_last_change_is_counted_is_in_no_counter() {
    let set = json!({ "actor": "carol", "change": { "op": "set_milestone", "value": 1 } });
    for (route, body, damaged) in [
        ("issues/10/close", json!({ "actor": "carol" }), false),
        ("issues/10/change", set.clone(), false),
        // Nothing can be counted again with one that can't be read.
        ("issues/10/change", set, true),
    ] {
        let r = on_milestones().await;
        if route.ends_with("change") {
            let off = json!({ "actor": "carol", "change": { "op": "set_milestone", "value": null } });
            call(&r.state, &r.with, route, Some(&developer()), Some(&off)).await;
        }
        counts(&r, &r.with, RECONCILED[1], None).await;
        if damaged {
            damage(&r.state, &r.with, 3).await;
        }
        let (state, raced) = interrupted(&r, milestone_key(&r), mark(Arc::clone(&r.state), r.with.clone()));

        let answer = call(&state, &r.with, route, Some(&developer()), Some(&body)).await;

        assert_eq!(answer.body, "true", "{route}");
        assert!(raced.happened().await, "{route}");
        assert_eq!(counts(&r, &r.with, STORED[1], None).await, (0, 1), "{route}, {damaged}");
    }
}
