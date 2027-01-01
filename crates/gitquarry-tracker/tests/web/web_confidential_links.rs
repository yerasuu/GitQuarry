//! What names a confidential issue, for a viewer who may not see it: parents,
//! dependencies, related issues, mentions, histories and merge requests answer,
//! and take edits, as in a repo that never had it.

use crate::web_confidential::{HIDDEN, Repos, STAMP, call, developer, public_issue, put, repos, view};

use axum::http::StatusCode;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::{IssueEvent, IssueEventKind, MAX_EVENTS_READ, add_issue_event};
use gitquarry_tracker::storage::issue_index;
use gitquarry_tracker::storage::issue_links::{self, IssueLink, MergeLink};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, issues_collection, put_issue};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// The merge request linked to the hidden issue.
const MR: u64 = 41;
/// One without links.
const PLAIN_MR: u64 = 42;

async fn stored(state: &TrackerState, target: &TrackerTarget, number: u64) -> (IssueMeta, Option<String>) {
    let (issue, etag) = get_issue_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, number)
        .await
        .unwrap();
    (issue.unwrap(), etag)
}

async fn store(state: &TrackerState, target: &TrackerTarget, number: u64, change: impl FnOnce(&mut IssueMeta)) {
    let (mut issue, etag) = stored(state, target, number).await;
    change(&mut issue);
    let put = put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

async fn relate(state: &TrackerState, target: &TrackerTarget, one: u64, other: u64) {
    let link = IssueLink {
        actor: "alice".to_string(),
        created_at: STAMP.to_string(),
    };
    let backend = state.backend.as_ref();
    assert!(
        issue_links::add_related(backend, &state.cipher, &target.uid, one, other, &link)
            .await
            .unwrap()
    );
}

async fn link_mr(state: &TrackerState, target: &TrackerTarget, mr: u64, number: u64) {
    let link = MergeLink {
        actor: "alice".to_string(),
        created_at: STAMP.to_string(),
        closes: true,
    };
    let backend = state.backend.as_ref();
    assert!(
        issue_links::set_merge_link(backend, &state.cipher, &target.uid, (mr, number), &link)
            .await
            .unwrap()
    );
}

async fn record(state: &TrackerState, target: &TrackerTarget, number: u64, kind: IssueEventKind) {
    let event = IssueEvent {
        actor: Some("alice".to_string()),
        created_at: STAMP.to_string(),
        kind,
    };
    add_issue_event(state.backend.as_ref(), &state.cipher, &target.uid, number, &event)
        .await
        .unwrap();
}

/// [`repos`] with #1 blocking #3, related to it and linked to [`MR`] in both,
/// and in the one with [`HIDDEN`] every kind of link to it besides, stored on
/// both sides as a tracker that didn't know of confidential issues left them.
async fn linked() -> Repos {
    let r = repos().await;
    r.fake.merge_requests.lock().unwrap().extend([MR, PLAIN_MR]);
    let text = format!("closes #{HIDDEN}, closes #3");
    r.fake.merge_request_texts.lock().unwrap().insert(MR, text);
    for target in [&r.without, &r.with] {
        store(&r.state, target, 1, |issue| issue.blocks = vec![3]).await;
        store(&r.state, target, 3, |issue| issue.blocked_by = vec![1]).await;
        relate(&r.state, target, 1, 3).await;
        link_mr(&r.state, target, MR, 1).await;
        record(&r.state, target, 1, IssueEventKind::BlocksAdded { issue: 3 }).await;
    }
    store(&r.state, &r.with, 1, |issue| {
        issue.parent = Some(HIDDEN);
        issue.blocks = vec![HIDDEN, 3];
    })
    .await;
    store(&r.state, &r.with, 3, |issue| issue.blocked_by = vec![1, HIDDEN]).await;
    store(&r.state, &r.with, HIDDEN, |issue| {
        issue.parent = Some(3);
        issue.blocked_by = vec![1];
        issue.blocks = vec![3];
        issue.body = format!("see #1, #3 and !{MR}");
    })
    .await;
    for other in [1, 3] {
        relate(&r.state, &r.with, HIDDEN, other).await;
    }
    link_mr(&r.state, &r.with, MR, HIDDEN).await;
    for kind in [
        IssueEventKind::ParentChanged {
            from: None,
            to: Some(HIDDEN),
        },
        IssueEventKind::BlocksAdded { issue: HIDDEN },
        IssueEventKind::BlockedByRemoved { issue: HIDDEN },
        IssueEventKind::RelatedAdded { issue: HIDDEN },
    ] {
        record(&r.state, &r.with, 1, kind).await;
    }
    r
}

/// Ids are random and what was written during the test has the time of then,
/// which is told apart from an untouched [`STAMP`] and nothing more. Versions
/// are digests of it, so they go too unless `versions`.
fn plain(value: Value, versions: bool) -> Value {
    match value {
        Value::Object(fields) => fields
            .into_iter()
            .filter(|(name, _)| name != "id" && (versions || name != "version"))
            .map(|(name, value)| {
                let dated = matches!(name.as_str(), "updated_at" | "created_at" | "closed_at");
                let moved = dated && !value.is_null() && value != STAMP;
                let value = if moved { json!("now") } else { plain(value, versions) };
                (name, value)
            })
            .collect(),
        Value::Array(items) => items.into_iter().map(|item| plain(item, versions)).collect(),
        value => value,
    }
}

async fn answer(
    r: &Repos,
    target: &TrackerTarget,
    route: &str,
    viewer: Option<&Viewer>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let answer = call(&r.state, target, route, viewer, body).await;
    let body = serde_json::from_str(&answer.body).unwrap_or(Value::String(answer.body));
    (answer.status, body)
}

fn reads() -> Vec<String> {
    let mut reads = vec![
        "issues".to_string(),
        "issues?numbers=1,2,3".to_string(),
        view(json!({ "page_size": 10 })),
        format!("merge-requests/{MR}/issues"),
        format!("merge-requests/{MR}/mentions"),
    ];
    for number in [1, 3] {
        for of in ["", "/relations", "/related", "/events", "/merge-requests"] {
            reads.push(format!("issues/{number}{of}"));
        }
    }
    reads
}

/// What `viewer` reads around the visible issues.
async fn snapshot(r: &Repos, target: &TrackerTarget, viewer: Option<&Viewer>) -> Vec<(String, StatusCode, Value)> {
    let mut answers = Vec::new();
    for route in reads() {
        let (status, body) = answer(r, target, &route, viewer, None).await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
        answers.push((route, status, plain(body, true)));
    }
    answers
}

async fn index_built(state: &Arc<TrackerState>, target: &TrackerTarget) {
    for _ in 0..400 {
        // A view of an index that isn't trusted starts its rebuild.
        let route = "issues/1/relations";
        let _ = call(state, target, route, None, None).await;
        let index = issue_index::read_state(state.backend.as_ref(), &target.uid).await;
        if index.unwrap().trusted() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the issue index was never rebuilt");
}

/// Leaves [`HIDDEN`] so that it can't be parsed.
async fn damage(r: &Repos) {
    let issues = issues_collection(&r.with.uid);
    let (backend, cipher) = (r.state.backend.as_ref(), &r.state.cipher);
    let name = HIDDEN.to_string();
    let (record, etag) = issues.get::<Value>(backend, cipher, &name).await.unwrap();
    let mut record = record.unwrap();
    record["status"] = json!("Archived");
    let put = issues.put(backend, cipher, &name, &record, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

fn moderated(mut body: Value) -> Value {
    body["actor"] = json!("mallory");
    body["is_moderator"] = json!(true);
    body
}

fn create(more: Value) -> (String, Value) {
    let mut body = json!({ "title": "new", "body": "", "actor": "mallory" });
    body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    ("issues".to_string(), body)
}

fn edit(more: Value) -> Value {
    let mut body = json!({ "title": "t", "body": "b", "labels_csv": "", "assignees_csv": "" });
    body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    moderated(body)
}

fn relations(parent: Option<u64>, blocks: &[u64], blocked_by: &[u64]) -> Value {
    moderated(json!({ "parent": parent, "blocks": blocks, "blocked_by": blocked_by }))
}

/// Edits that name [`HIDDEN`], each sent on its own to a new repo.
fn naming_it() -> Vec<(String, Value)> {
    let mut edits = vec![create(json!({ "parent": HIDDEN }))];
    for number in [1, 3] {
        for (route, body) in [
            ("edit", edit(json!({ "parent": { "set": HIDDEN } }))),
            (
                "change",
                moderated(json!({ "change": { "op": "set_parent", "value": HIDDEN } })),
            ),
            ("relations", relations(Some(HIDDEN), &[], &[])),
            ("relations", relations(None, &[HIDDEN], &[])),
            ("relations", relations(None, &[], &[HIDDEN])),
            ("related", moderated(json!({ "add": [HIDDEN] }))),
            ("related", moderated(json!({ "add": [HIDDEN], "dry_run": true }))),
            ("related", moderated(json!({ "remove": [HIDDEN] }))),
            ("related", moderated(json!({ "remove": [HIDDEN], "dry_run": true }))),
        ] {
            edits.push((format!("issues/{number}/{route}"), body));
        }
    }
    for mr in [MR, PLAIN_MR] {
        for body in [
            json!({ "add": [{ "number": HIDDEN }] }),
            json!({ "add": [{ "number": HIDDEN, "closes": false }] }),
            json!({ "add": [{ "number": HIDDEN }], "dry_run": true }),
            json!({ "remove": [HIDDEN] }),
        ] {
            edits.push((format!("merge-requests/{mr}/issues"), moderated(body)));
        }
    }
    edits
}

/// Edits of the visible issues that a hidden relative could get in the way of.
fn around_it() -> Vec<(String, Value)> {
    vec![
        // Its own parent is #3, so with #1 under it this closes a loop.
        ("issues/3/relations".to_string(), relations(Some(1), &[], &[1])),
        (
            "issues/3/change".to_string(),
            moderated(json!({ "change": { "op": "set_parent", "value": 1 } })),
        ),
        // Its kind is an epic, over #1 and under #3.
        ("issues/1/edit".to_string(), edit(json!({ "kind": "epic" }))),
        (
            "issues/3/change".to_string(),
            moderated(json!({ "change": { "op": "set_kind", "value": "subtask" } })),
        ),
        ("issues/1/relations".to_string(), relations(None, &[3], &[])),
        ("issues/1/relations".to_string(), relations(None, &[], &[])),
        ("issues/1/relations".to_string(), relations(None, &[], &[3])),
        ("issues/1/edit".to_string(), edit(json!({}))),
        ("issues/1/edit".to_string(), edit(json!({ "parent": "clear" }))),
        (
            "issues/1/change".to_string(),
            moderated(json!({ "change": { "op": "set_parent", "value": null } })),
        ),
        (
            "issues/1/change".to_string(),
            moderated(json!({ "change": { "op": "set_estimate", "value": 5 } })),
        ),
        ("issues/1/close".to_string(), moderated(json!({}))),
        ("issues/1/related".to_string(), moderated(json!({ "remove": [3] }))),
        (
            format!("merge-requests/{MR}/issues"),
            moderated(json!({ "remove": [1], "add": [{ "number": 3 }] })),
        ),
    ]
}

/// Everything of the hidden issue's that #1, #3 and [`MR`] had is still there.
async fn assert_still_linked(r: &Repos, what: &str) {
    let (backend, cipher, uid) = (r.state.backend.as_ref(), &r.state.cipher, &r.with.uid);
    let (one, _) = stored(&r.state, &r.with, 1).await;
    assert_eq!(one.parent, Some(HIDDEN), "{what}");
    assert!(one.blocks.contains(&HIDDEN), "{what}: {:?}", one.blocks);
    let (three, _) = stored(&r.state, &r.with, 3).await;
    assert!(three.blocked_by.contains(&HIDDEN), "{what}: {:?}", three.blocked_by);
    let related = issue_links::list_related(backend, uid).await.unwrap();
    assert!(
        related.contains(&(1, HIDDEN)) && related.contains(&(HIDDEN, 3)),
        "{what}"
    );
    let links = issue_links::list_merge_links(backend, uid).await.unwrap();
    assert!(links.contains(&(MR, HIDDEN)), "{what}");
    let closing = issue_links::merge_links_closing(backend, cipher, uid, &[(MR, HIDDEN)]).await;
    assert!(closing.unwrap()[&(MR, HIDDEN)], "{what}");
}

async fn assert_reads_alike(r: &Repos, viewer: Option<&Viewer>, what: &str) {
    let with = snapshot(r, &r.with, viewer).await;
    let without = snapshot(r, &r.without, viewer).await;
    for (with, without) in with.into_iter().zip(without) {
        assert_eq!(with, without, "{what} for {viewer:?}");
    }
}

#[tokio::test]
async fn no_answer_about_another_issue_tells_of_it() {
    let r = linked().await;
    let other = Viewer::account(Uid::new(), false);
    let viewers = [None, Some(&other)];
    for viewer in viewers {
        assert_reads_alike(&r, viewer, "by scan").await;
    }
    for target in [&r.with, &r.without] {
        index_built(&r.state, target).await;
    }
    for viewer in viewers {
        assert_reads_alike(&r, viewer, "by index").await;
    }
}

#[tokio::test]
async fn one_that_cannot_be_parsed_tells_no_more() {
    let r = linked().await;
    damage(&r).await;
    // Of a confidential issue, but nothing says whether this one still is it.
    for viewer in [None, Some(&r.reader)] {
        assert_reads_alike(&r, viewer, "by scan").await;
    }
    for target in [&r.with, &r.without] {
        index_built(&r.state, target).await;
    }
    for viewer in [None, Some(&r.reader)] {
        assert_reads_alike(&r, viewer, "by index").await;
    }
    let relations = call(&r.state, &r.with, "issues/1/relations", Some(&developer()), None).await;
    assert_eq!(relations.json()["unreadable"], 1, "{}", relations.body);
    assert_eq!(relations.json()["related_unreadable"], json!([HIDDEN]));
}

#[tokio::test]
async fn whoever_may_see_it_still_gets_every_link() {
    let r = linked().await;
    for viewer in [developer(), r.reader.clone()] {
        for route in reads() {
            let (status, body) = answer(&r, &r.with, &route, Some(&viewer), None).await;
            assert_eq!(status, StatusCode::OK, "{route}: {body}");
            // #1 has a merge request of its own only.
            if !route.ends_with("/merge-requests") && route != "issues/3/events" {
                let named = body.to_string().replace(&format!("closes #{HIDDEN}"), "");
                assert!(
                    [":2,", ":2}", "[2,", ",2]", "[2]"].iter().any(|n| named.contains(n)),
                    "{route} for {viewer:?}: {body}"
                );
            }
        }
    }
}

#[tokio::test]
async fn naming_it_is_naming_a_number_that_was_never_filed() {
    for damaged in [false, true] {
        let mut refused = 0;
        for (route, body) in naming_it() {
            let r = linked().await;
            if damaged {
                damage(&r).await;
            }
            let with = answer(&r, &r.with, &route, None, Some(&body)).await;
            let without = answer(&r, &r.without, &route, None, Some(&body)).await;
            let what = format!("{route} {body}, damaged: {damaged}");
            assert_eq!(with.0, without.0, "{what}: {} {}", with.1, without.1);
            assert_eq!(plain(with.1, false), plain(without.1, false), "{what}");
            refused += usize::from(with.0 == StatusCode::BAD_REQUEST);
            assert_still_linked(&r, &what).await;
        }
        // All but the ones that take a link away.
        assert_eq!(refused, naming_it().len() - 6);
    }
}

#[tokio::test]
async fn editing_the_issues_around_it_keeps_its_links_without_a_word() {
    for damaged in [false, true] {
        for (route, body) in around_it() {
            let r = linked().await;
            store(&r.state, &r.with, HIDDEN, |issue| issue.kind = Some("epic".to_string())).await;
            for target in [&r.with, &r.without] {
                store(&r.state, target, 1, |issue| issue.kind = Some("task".to_string())).await;
                store(&r.state, target, 3, |issue| issue.kind = None).await;
            }
            if damaged {
                damage(&r).await;
            }
            let with = answer(&r, &r.with, &route, None, Some(&body)).await;
            let without = answer(&r, &r.without, &route, None, Some(&body)).await;
            let what = format!("{route} {body}, damaged: {damaged}");
            assert!(without.0.is_success(), "{what}: {}", without.1);
            assert_eq!(with.0, without.0, "{what}: {}", with.1);
            assert_eq!(plain(with.1, false), plain(without.1, false), "{what}");
            for route in reads() {
                let (_, with) = answer(&r, &r.with, &route, None, None).await;
                let (_, without) = answer(&r, &r.without, &route, None, None).await;
                assert_eq!(plain(with, false), plain(without, false), "{route} after {what}");
            }
            assert_still_linked(&r, &what).await;
        }
    }
}

#[tokio::test]
async fn a_version_read_before_a_hidden_link_was_made_still_saves() {
    let r = repos().await;
    let read = call(&r.state, &r.with, "issues/1", None, None).await;
    let version = read.json()["version"].clone();
    let sees = developer();
    let link = relations(None, &[HIDDEN], &[]);
    let made = call(&r.state, &r.with, "issues/1/relations", Some(&sees), Some(&link)).await;
    assert!(made.status.is_success(), "{}", made.body);
    let parent = moderated(json!({ "change": { "op": "set_parent", "value": HIDDEN } }));
    let made = call(&r.state, &r.with, "issues/1/change", Some(&sees), Some(&parent)).await;
    assert!(made.status.is_success(), "{}", made.body);

    let save = edit(json!({ "expected_version": version }));
    let saved = call(&r.state, &r.with, "issues/1/edit", None, Some(&save)).await;
    assert!(saved.status.is_success(), "{}", saved.body);
    assert_eq!(stored(&r.state, &r.with, 1).await.0.parent, Some(HIDDEN));
    let again = call(&r.state, &r.with, "issues/1/edit", None, Some(&save)).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);
}

/// Whoever sees it links it, from either side, and nothing that the others read
/// of the public issues moves: dates, versions and histories included.
#[tokio::test]
async fn linking_it_leaves_the_public_issue_as_it_was() {
    let r = repos().await;
    r.fake.merge_requests.lock().unwrap().insert(MR);
    let sees = developer();
    let before = snapshot(&r, &r.with, None).await;
    let (one, etag) = stored(&r.state, &r.with, 1).await;
    for (route, body, linked) in [
        ("issues/1/relations", relations(None, &[HIDDEN], &[]), Some((1, 0))),
        ("issues/1/relations", relations(None, &[], &[]), Some((0, 0))),
        ("issues/1/relations", relations(None, &[], &[HIDDEN]), Some((0, 1))),
        ("issues/2/relations", relations(None, &[], &[]), Some((0, 0))),
        ("issues/2/relations", relations(None, &[], &[1]), Some((1, 0))),
        ("issues/2/relations", relations(None, &[1], &[]), Some((0, 1))),
        ("issues/1/relations", relations(None, &[], &[]), Some((0, 0))),
        ("issues/1/related", moderated(json!({ "add": [HIDDEN] })), None),
        ("issues/1/related", moderated(json!({ "remove": [HIDDEN] })), None),
        ("issues/2/related", moderated(json!({ "add": [1] })), None),
        (
            "merge-requests/41/issues",
            moderated(json!({ "add": [{ "number": HIDDEN }] })),
            None,
        ),
        ("issues/2/relations", relations(Some(1), &[], &[]), None),
    ] {
        let made = call(&r.state, &r.with, route, Some(&sees), Some(&body)).await;
        assert!(made.status.is_success(), "{route} {body}: {}", made.body);
        assert_eq!(snapshot(&r, &r.with, None).await, before, "{route} {body}");
        assert_eq!(
            stored(&r.state, &r.with, 1).await,
            (one.clone(), etag.clone()),
            "{route} {body}"
        );
        if let Some((blocks, blocked_by)) = linked {
            let seen = call(&r.state, &r.with, "issues/1/relations", Some(&sees), None)
                .await
                .json();
            let count = |list: &str| seen[list].as_array().unwrap().len();
            assert_eq!(
                (count("blocks"), count("blocked_by")),
                (blocks, blocked_by),
                "{route} {body}"
            );
        }
    }
    let history = call(&r.state, &r.with, "issues/2/events", Some(&sees), None).await.body;
    for kind in ["blocked_by_added", "blocks_removed", "related_added", "related_removed"] {
        assert!(history.contains(kind), "{kind} is not in {history}");
    }

    // A parent has no other side to be stored on.
    let parent = moderated(json!({ "change": { "op": "set_parent", "value": HIDDEN } }));
    let clear = relations(None, &[], &[]);
    let detach = relations(None, &[], &[]);
    for (route, body, stored_parent) in [
        ("issues/2/relations", detach, None),
        ("issues/1/change", parent, Some(HIDDEN)),
        ("issues/1/relations", clear, None),
        ("issues/1/relations", relations(Some(HIDDEN), &[], &[]), Some(HIDDEN)),
    ] {
        let made = call(&r.state, &r.with, route, Some(&sees), Some(&body)).await;
        assert!(made.status.is_success(), "{route} {body}: {}", made.body);
        assert_eq!(snapshot(&r, &r.with, None).await, before, "{route} {body}");
        assert_eq!(
            stored(&r.state, &r.with, 1).await.0.parent,
            stored_parent,
            "{route} {body}"
        );
    }
}

/// A link between two public issues is still on both.
#[tokio::test]
async fn a_public_link_is_still_stored_and_told_on_both_sides() {
    let r = repos().await;
    let link = relations(None, &[3], &[]);
    let made = call(&r.state, &r.with, "issues/1/relations", None, Some(&link)).await;
    assert!(made.status.is_success(), "{}", made.body);
    assert_eq!(stored(&r.state, &r.with, 1).await.0.blocks, [3]);
    let (three, _) = stored(&r.state, &r.with, 3).await;
    assert_eq!(three.blocked_by, [1]);
    assert_ne!(three.updated_at, STAMP);
    let history = call(&r.state, &r.with, "issues/3/events", None, None).await;
    assert!(history.body.contains("blocked_by_added"), "{}", history.body);
}

/// An outsider can't keep a parent they don't know of and set another.
#[tokio::test]
async fn another_parent_replaces_the_hidden_one_and_its_history_tells_of_one() {
    let r = linked().await;
    let body = moderated(json!({ "change": { "op": "set_parent", "value": 3 } }));
    for target in [&r.with, &r.without] {
        let made = call(&r.state, target, "issues/1/change", None, Some(&body)).await;
        assert!(made.status.is_success(), "{}", made.body);
        assert_eq!(stored(&r.state, target, 1).await.0.parent, Some(3));
    }
    let (_, with) = answer(&r, &r.with, "issues/1/events", None, None).await;
    let (_, without) = answer(&r, &r.without, "issues/1/events", None, None).await;
    assert_eq!(plain(with, false), plain(without, false));
}

/// Lists are cut at 100, what is around the children at 200 and links at 50.
#[tokio::test]
async fn hidden_issues_take_no_room_in_any_list() {
    let r = repos().await;
    r.fake.merge_requests.lock().unwrap().extend([MR, PLAIN_MR]);
    // As many public children and mentions as fit, #10 with a child of its own
    // and #11 with most of what the page counts.
    for target in [&r.without, &r.with] {
        for number in 10..110 {
            let issue = IssueMeta {
                parent: Some(1),
                body: format!("see #1 and !{MR}"),
                ..public_issue(number)
            };
            put(&r.state, target, &issue).await;
        }
        for number in 200..390 {
            let issue = IssueMeta {
                parent: Some(11),
                ..public_issue(number)
            };
            put(&r.state, target, &issue).await;
        }
        let links = 49;
        store(&r.state, target, 3, |issue| {
            issue.blocked_by = (10..10 + links).collect()
        })
        .await;
        for number in 10..10 + links {
            relate(&r.state, target, 3, number).await;
            link_mr(&r.state, target, MR, number).await;
        }
    }
    for number in 110..200 {
        let issue = IssueMeta {
            confidential: true,
            parent: Some(if number % 2 == 0 { 1 } else { 10 }),
            body: format!("see #1 and !{MR}"),
            ..public_issue(number)
        };
        put(&r.state, &r.with, &issue).await;
    }
    // Lower and higher than any public one, so they come first in every order.
    for number in [4, 5, 500, 501] {
        let issue = IssueMeta {
            confidential: true,
            parent: Some(1),
            body: format!("see #1 and !{MR}"),
            blocks: vec![3],
            ..public_issue(number)
        };
        put(&r.state, &r.with, &issue).await;
        relate(&r.state, &r.with, 3, number).await;
        link_mr(&r.state, &r.with, MR, number).await;
    }
    store(&r.state, &r.with, 3, |issue| issue.blocked_by.extend([4, 5, 500, 501])).await;

    let compare = async |when: &str| {
        for route in [
            "issues/1/relations",
            "issues/3/relations",
            "issues/3/related",
            "merge-requests/41/mentions",
            "merge-requests/41/issues",
        ] {
            let (_, with) = answer(&r, &r.with, route, None, None).await;
            let (_, without) = answer(&r, &r.without, route, None, None).await;
            assert_eq!(with, without, "{route} {when}");
        }
    };
    compare("by scan").await;
    let (_, page) = answer(&r, &r.without, "issues/1/relations", None, None).await;
    assert_eq!(page["children"]["issues"].as_array().unwrap().len(), 100);
    assert_eq!(page["children"]["partial"], false);
    assert_eq!(page["children"]["issues"][1]["child"]["around"]["total"], 190);
    for target in [&r.with, &r.without] {
        index_built(&r.state, target).await;
    }
    compare("by index").await;

    // The last place in each list, and one more.
    for number in [109, 108] {
        for (route, body) in [
            (format!("issues/{number}/relations"), relations(Some(1), &[3], &[])),
            (format!("issues/{number}/related"), moderated(json!({ "add": [3] }))),
            (
                "issues/3/related".to_string(),
                moderated(json!({ "add": [number - 10] })),
            ),
            (
                format!("merge-requests/{MR}/issues"),
                moderated(json!({ "add": [{ "number": number }] })),
            ),
        ] {
            let mut answers = Vec::new();
            for target in [&r.without, &r.with] {
                let (status, body) = answer(&r, target, &route, None, Some(&body)).await;
                answers.push((status, plain(body, false)));
            }
            assert_eq!(answers[1], answers[0], "{route} {body}");
            let room = number == 109 && !route.starts_with("issues/3/");
            assert_eq!(answers[0].0.is_success(), room, "{route} {body}: {}", answers[0].1);
        }
    }
}

#[tokio::test]
async fn events_that_name_it_take_no_room_in_a_history() {
    let r = repos().await;
    for number in 0..MAX_EVENTS_READ + 1 {
        let label = |label| IssueEventKind::Labeled { label };
        for target in [&r.without, &r.with] {
            record(&r.state, target, 1, label(format!("l{number}"))).await;
        }
        if number % 100 == 0 || number > MAX_EVENTS_READ - 3 {
            record(&r.state, &r.with, 1, IssueEventKind::BlocksAdded { issue: HIDDEN }).await;
        }
    }
    let (_, with) = answer(&r, &r.with, "issues/1/events", None, None).await;
    let (_, without) = answer(&r, &r.without, "issues/1/events", None, None).await;
    assert_eq!(without["partial"], true);
    assert_eq!(without["events"].as_array().unwrap().len(), MAX_EVENTS_READ);
    assert_eq!(plain(with, false), plain(without, false));
}
