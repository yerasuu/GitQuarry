//! The issue counters of a milestone with confidential issues on it: those stored
//! are for anybody, and whoever sees more is told of more.

use crate::web_confidential::{Repos, call, damage, developer, public_issue, put, repos};

use axum::http::StatusCode;
use gitquarry_tracker::domain::milestone;
use gitquarry_tracker::state::TrackerTarget;
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{CLOSED_STATE_ID, Viewer};
use serde_json::{Value, json};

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
