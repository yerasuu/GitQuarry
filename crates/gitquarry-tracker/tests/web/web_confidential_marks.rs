//! Filing an issue as confidential, marking one and taking the mark off: who may,
//! who is left reading it, and what it leaves behind on everything public.

use crate::web_confidential::{Answer, HIDDEN, Repos, STAMP, call, developer, public_issue, put, repos, view};

use axum::http::StatusCode;
use futures::future::join_all;
use gitquarry_config::DATA_VERSION;
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::{issue, milestone};
use gitquarry_tracker::state::TrackerTarget;
use gitquarry_tracker::storage::issue_events::{IssueEventKind, list_issue_events};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, list_issues_unfiltered};
use gitquarry_tracker::storage::milestones::get_milestone;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{NamedAccount, Viewer};
use s3db::Cas;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const BEFORE: &str = "2025-01-01T00:00:00Z";
const AFTER: &str = "2026-06-01T00:00:00Z";
const CANARY: &str = "remolacha";

/// An account called `name`, which the repo can assign, created at `created_at`.
fn person(r: &Repos, name: &str, created_at: Option<&str>) -> Viewer {
    let uid = Uid::new();
    let account = NamedAccount {
        uid: uid.clone(),
        created_at: created_at.map(str::to_string),
        vouched_since: None,
    };
    r.fake.accounts.lock().unwrap().insert(name.to_string(), account);
    r.fake.users.lock().unwrap().insert(name.to_string());
    Viewer::account(uid, false)
}

async fn stored(r: &Repos, target: &TrackerTarget, number: u64) -> IssueMeta {
    let (issue, _etag) = get_issue_unfiltered(r.state.backend.as_ref(), &r.state.cipher, &target.uid, number)
        .await
        .unwrap();
    issue.unwrap()
}

async fn readers(r: &Repos, number: u64) -> BTreeSet<String> {
    let issue = stored(r, &r.with, number).await;
    assert!(issue.confidential, "#{number}");
    issue.readers.iter().map(Uid::to_string).collect()
}

fn uids(people: &[&Viewer]) -> BTreeSet<String> {
    people.iter().map(|viewer| viewer.uid().unwrap().to_string()).collect()
}

async fn events(r: &Repos, target: &TrackerTarget, number: u64) -> Vec<IssueEventKind> {
    let listed = list_issue_events(&r.state.backend, &r.state.cipher, &target.uid, number)
        .await
        .unwrap();
    listed.events.into_iter().map(|(_, event)| event.kind).collect()
}

async fn stored_counts(r: &Repos, target: &TrackerTarget, number: u64) -> (u32, u32) {
    let (found, _etag) = get_milestone(r.state.backend.as_ref(), &r.state.cipher, &target.uid, number)
        .await
        .unwrap();
    let found = found.unwrap();
    (found.open_issues, found.closed_issues)
}

fn change(op: &str, value: impl Into<Value>) -> Value {
    json!({ "actor": "carol", "change": { "op": op, "value": value.into() } })
}

fn edit(of: &IssueMeta, more: Value) -> Value {
    let mut body = json!({
        "actor": "carol", "title": of.title, "body": of.body, "labels_csv": "",
        "assignees_csv": of.assignees.join(","), "milestone": of.milestone,
    });
    body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    body
}

async fn write(r: &Repos, route: &str, viewer: &Viewer, body: Value) -> Answer {
    call(&r.state, &r.with, route, Some(viewer), Some(&body)).await
}

async fn done(r: &Repos, route: &str, viewer: &Viewer, body: Value) {
    let answer = write(r, route, viewer, body).await;
    assert_eq!(
        (answer.status, answer.body.as_str()),
        (StatusCode::OK, "true"),
        "{route}"
    );
}

/// The version a developer is shown, which taking the mark off needs.
async fn shown(r: &Repos, number: u64) -> Value {
    let route = format!("issues/{number}");
    let issue = call(&r.state, &r.with, &route, Some(&developer()), None).await;
    issue.json()["version"].take()
}

async fn mark(r: &Repos, number: u64, confidential: bool) {
    let route = format!("issues/{number}/change");
    let mut body = change("set_confidential", confidential);
    body["confirmed_version"] = shown(r, number).await;
    done(r, &route, &developer(), body).await;
}

/// What an answer says but for ids, versions and the moment of each write, which
/// two repos can't share.
fn told(answer: &Answer) -> (StatusCode, Value) {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.retain(|name, _| !["id", "version", "created_at", "updated_at"].contains(&name.as_str()));
                fields.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let (status, _headers, mut body) = answer.comparable();
    strip(&mut body);
    (status, body)
}

/// Everything a viewer who may see no confidential issue reads, in both repos.
async fn assert_alike(r: &Repos, what: &str) {
    for route in [
        "issues",
        "issues/1",
        "issues/1/events",
        "issues/1/relations",
        "issues/3",
        "issues/3/events",
        "issues/3/relations",
        "issues/4",
        "issues/4/events",
        "issues/4/relations",
        "issues/4/comments",
        "milestones",
        "milestones/1",
        &view(json!({ "page_size": 10 })),
        &view(json!({ "page_size": 10, "confidential": true })),
    ] {
        for viewer in [Viewer::public(), Viewer::account(Uid::new(), false)] {
            let with = call(&r.state, &r.with, route, Some(&viewer), None).await;
            let without = call(&r.state, &r.without, route, Some(&viewer), None).await;
            assert_eq!(told(&with), told(&without), "{what}: {route}");
            assert!(!with.body.contains(CANARY), "{what}: {route}: {}", with.body);
        }
    }
}

#[tokio::test]
async fn whoever_files_one_reads_it_and_nobody_else_learns_of_it() {
    let r = repos().await;
    let author = person(&r, "zoe", None);
    let body = json!({ "title": CANARY, "body": CANARY, "actor": "zoe", "confidential": true });
    let answer = write(&r, "issues", &author, body).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let created = answer.json();
    assert_eq!(created["confidential"], true);
    let number = created["number"].as_u64().unwrap();
    assert_eq!(readers(&r, number).await, uids(&[&author]));

    let route = format!("issues/{number}");
    for (viewer, status) in [
        (&author, StatusCode::OK),
        (&developer(), StatusCode::OK),
        (&Viewer::public(), StatusCode::NOT_FOUND),
        (&Viewer::account(Uid::new(), false), StatusCode::NOT_FOUND),
    ] {
        let read = call(&r.state, &r.with, &route, Some(viewer), None).await;
        assert_eq!(read.status, status, "{viewer:?}: {}", read.body);
    }
    assert_eq!(*r.fake.events.lock().unwrap(), []);
    assert_alike(&r, "filed").await;
}

#[tokio::test]
async fn filing_one_takes_an_account_and_assigning_it_a_developer() {
    let r = repos().await;
    let zoe = person(&r, "zoe", None);
    let yan = person(&r, "yan", None);
    let count = async || {
        list_issues_unfiltered(&r.state.backend, &r.state.cipher, &r.with.uid)
            .await
            .unwrap()
            .len()
    };
    let before = count().await;
    let new = |assignees: &[&str]| json!({ "title": "t", "body": "", "actor": "zoe", "confidential": true, "assignees": assignees });
    for (viewer, body) in [(Viewer::public(), new(&[])), (zoe.clone(), new(&["yan"]))] {
        let answer = write(&r, "issues", &viewer, body).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{viewer:?}: {}", answer.body);
    }
    assert_eq!(count().await, before);

    let sees = Viewer::account(zoe.uid().unwrap().clone(), true);
    let answer = write(&r, "issues", &sees, new(&["yan"])).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let number = answer.json()["number"].as_u64().unwrap();
    assert_eq!(readers(&r, number).await, uids(&[&zoe, &yan]));
}

#[tokio::test]
async fn only_whoever_sees_every_one_marks_an_issue_or_takes_the_mark_off() {
    let r = repos().await;
    let author = person(&r, "alice", Some(BEFORE));
    let of = stored(&r, &r.with, 3).await;
    for viewer in [Viewer::public(), author] {
        for (route, body) in [
            ("issues/3/change", change("set_confidential", true)),
            (
                "issues/3/edit",
                edit(&of, json!({ "confidential": true, "title": "x" })),
            ),
        ] {
            let answer = write(&r, route, &viewer, body).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{route}: {}", answer.body);
        }
    }
    assert_eq!(stored(&r, &r.with, 3).await, of);

    // One who reads it may not take the mark off, and one who doesn't learns nothing.
    let hidden = stored(&r, &r.with, HIDDEN).await;
    for (viewer, status) in [
        (r.reader.clone(), StatusCode::FORBIDDEN),
        (Viewer::public(), StatusCode::NOT_FOUND),
        (Viewer::account(Uid::new(), false), StatusCode::NOT_FOUND),
    ] {
        for (action, body) in [
            ("change", change("set_confidential", false)),
            ("edit", edit(&hidden, json!({ "confidential": false }))),
        ] {
            let answer = write(&r, &format!("issues/{HIDDEN}/{action}"), &viewer, body.clone()).await;
            assert_eq!(answer.status, status, "{action}: {}", answer.body);
            if status == StatusCode::NOT_FOUND {
                let missing = write(&r, &format!("issues/9/{action}"), &viewer, body).await;
                assert_eq!(answer.status, missing.status);
                assert_eq!(answer.body.replace("#2", "#9"), missing.body, "{action}");
            }
        }
    }
    assert_eq!(stored(&r, &r.with, HIDDEN).await, hidden);
}

#[tokio::test]
async fn marking_lets_in_only_accounts_known_to_be_older_than_the_issue() {
    let r = repos().await;
    let author = person(&r, "alice", Some(BEFORE));
    let older = person(&r, "older", Some(BEFORE));
    // The name may have changed hands within the second the issue was filed.
    person(&r, "same", Some(STAMP));
    person(&r, "newer", Some(AFTER));
    person(&r, "undated", None);
    let vouched = person(&r, "vouched", None);
    person(&r, "vouched-later", None);
    for (name, since) in [("vouched", BEFORE), ("vouched-later", AFTER)] {
        let mut accounts = r.fake.accounts.lock().unwrap();
        accounts.get_mut(name).unwrap().vouched_since = Some(since.to_string());
    }
    for (number, author) in [(4, "alice"), (5, "newer"), (6, "gone")] {
        let issue = IssueMeta {
            author: author.to_string(),
            assignees: [
                "older",
                "same",
                "newer",
                "undated",
                "vouched",
                "vouched-later",
                "deleted",
            ]
            .map(str::to_string)
            .to_vec(),
            ..public_issue(number)
        };
        put(&r.state, &r.with, &issue).await;
        mark(&r, number, true).await;
    }
    assert_eq!(readers(&r, 4).await, uids(&[&author, &older, &vouched]));
    assert_eq!(readers(&r, 5).await, uids(&[&older, &vouched]));
    assert_eq!(readers(&r, 6).await, uids(&[&older, &vouched]));

    // Assigning somebody is choosing the account there is now.
    let of = stored(&r, &r.with, 3).await;
    let both = edit(&of, json!({ "confidential": true, "assignees_csv": "newer" }));
    done(&r, "issues/3/edit", &developer(), both).await;
    let newer = r.fake.accounts.lock().unwrap()["newer"].uid.clone();
    assert_eq!(readers(&r, 3).await, uids(&[&author, &Viewer::account(newer, false)]));
}

#[tokio::test]
async fn its_readers_follow_its_assignees() {
    let r = repos().await;
    let author = person(&r, "alice", Some(BEFORE));
    let (one, two) = (person(&r, "one", None), person(&r, "two", Some(AFTER)));
    mark(&r, 3, true).await;
    assert_eq!(readers(&r, 3).await, uids(&[&author]));
    let sees = developer();
    let of = stored(&r, &r.with, 3).await;
    for (route, body, expected) in [
        ("change", change("set_assignees", json!(["one"])), vec![&author, &one]),
        ("change", change("set_estimate", 3), vec![&author, &one]),
        (
            "edit",
            edit(&of, json!({ "assignees_csv": "one,two" })),
            vec![&author, &one, &two],
        ),
        ("change", change("set_assignee", "two"), vec![&author, &two]),
        ("change", change("set_assignee", Value::Null), vec![&author]),
        // The author stays one when assigned and then not.
        ("change", change("set_assignee", "alice"), vec![&author]),
        ("change", change("set_assignees", json!([])), vec![&author]),
    ] {
        done(&r, &format!("issues/3/{route}"), &sees, body.clone()).await;
        let expected = uids(&expected);
        assert_eq!(readers(&r, 3).await, expected, "{body}");
        for viewer in [&author, &one, &two] {
            let read = call(&r.state, &r.with, "issues/3", Some(viewer), None).await;
            let shown = expected.contains(viewer.uid().unwrap().as_str());
            assert_eq!(read.status == StatusCode::OK, shown, "{body}: {}", read.body);
        }
    }
}

#[tokio::test]
async fn a_name_taken_by_another_account_does_not_bring_it_in() {
    let r = repos().await;
    person(&r, "alice", Some(BEFORE));
    person(&r, "one", Some(BEFORE));
    let two = person(&r, "two", Some(BEFORE));
    mark(&r, 3, true).await;
    done(
        &r,
        "issues/3/change",
        &developer(),
        change("set_assignees", json!(["one"])),
    )
    .await;
    for name in ["alice", "one"] {
        person(&r, name, Some(AFTER));
    }
    let both = change("set_assignees", json!(["one", "two"]));
    done(&r, "issues/3/change", &developer(), both).await;
    assert_eq!(readers(&r, 3).await, uids(&[&two]));

    // Assigned on purpose, the new account called as the author gets in, and out
    // again once it isn't.
    done(&r, "issues/3/change", &developer(), change("set_assignee", "alice")).await;
    assert_eq!(readers(&r, 3).await.len(), 1);
    done(&r, "issues/3/change", &developer(), change("set_assignee", Value::Null)).await;
    assert_eq!(readers(&r, 3).await, BTreeSet::new());
}

#[tokio::test]
async fn a_reader_who_is_no_developer_edits_it_but_assigns_nobody() {
    let r = repos().await;
    let author = person(&r, "alice", Some(BEFORE));
    person(&r, "one", None);
    mark(&r, 3, true).await;
    done(&r, "issues/3/change", &developer(), change("set_assignee", "one")).await;
    let of = stored(&r, &r.with, 3).await;
    for (route, body) in [
        ("change", change("set_assignee", "alice")),
        ("change", change("set_assignee", Value::Null)),
        ("change", change("set_assignees", json!(["one", "alice"]))),
        ("edit", edit(&of, json!({ "assignees_csv": "alice" }))),
    ] {
        let answer = write(&r, &format!("issues/3/{route}"), &author, body).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{route}: {}", answer.body);
    }
    assert_eq!(stored(&r, &r.with, 3).await, of);
    let renamed = edit(&of, json!({ "title": "renamed" }));
    done(&r, "issues/3/edit", &author, renamed).await;
    let after = stored(&r, &r.with, 3).await;
    assert_eq!((after.title.as_str(), after.readers), ("renamed", of.readers));
}

#[tokio::test]
async fn nothing_done_to_one_reaches_the_webhooks() {
    let r = repos().await;
    let sees = developer();
    let actor = json!({ "actor": "carol" });
    let transition = |to: &str| json!({ "actor": "carol", "state": to });
    for (route, body) in [
        ("issues/2/close", actor.clone()),
        ("issues/2/reopen", actor.clone()),
        ("issues/2/transition", transition("closed")),
        ("issues/2/transition", transition("open")),
    ] {
        done(&r, route, &sees, body).await;
    }
    issue::close_referenced_by_merge_request(&r.state, &r.with, 41, "closes #2", "", "carol", Locale::En)
        .await
        .unwrap();
    assert!(matches!(
        events(&r, &r.with, HIDDEN).await.last(),
        Some(IssueEventKind::ClosedByMergeRequest { number: 41 })
    ));
    mark(&r, 3, true).await;
    done(&r, "issues/3/close", &sees, actor.clone()).await;
    mark(&r, 3, false).await;
    assert_eq!(*r.fake.events.lock().unwrap(), []);

    done(&r, "issues/3/reopen", &sees, actor).await;
    assert_eq!(r.fake.events.lock().unwrap().len(), 1, "a public one again");
}

/// Both repos with #1 and #3, a milestone that #3 is on, and in `with` a public
/// #4 on it too, blocked by #1, blocking #3 and under #1.
async fn entangled() -> Repos {
    let r = repos().await;
    person(&r, "alice", Some(BEFORE));
    let sees = developer();
    for target in [&r.without, &r.with] {
        let created = milestone::create(&r.state, target, "v1", "", "", "").await.unwrap();
        assert_eq!(created.number, 1);
        let body = change("set_milestone", 1);
        let answer = call(&r.state, target, "issues/3/change", Some(&sees), Some(&body)).await;
        assert_eq!(answer.body, "true");
    }
    let four = IssueMeta {
        title: CANARY.to_string(),
        milestone: Some(1),
        parent: Some(1),
        blocks: vec![3],
        blocked_by: vec![1],
        ..public_issue(4)
    };
    put(&r.state, &r.with, &four).await;
    for (number, blocks, blocked_by) in [(1, vec![4], vec![]), (3, vec![], vec![4])] {
        let (issue, etag) = get_issue_unfiltered(r.state.backend.as_ref(), &r.state.cipher, &r.with.uid, number)
            .await
            .unwrap();
        let issue = IssueMeta {
            blocks,
            blocked_by,
            ..issue.unwrap()
        };
        let put = gitquarry_tracker::storage::issues::put_issue(
            r.state.backend.as_ref(),
            &r.state.cipher,
            &r.with.uid,
            &issue,
            etag.as_deref(),
        );
        assert_eq!(put.await.unwrap(), Cas::Ok);
    }
    milestone::recount(&r.state, &r.with, 1).await.unwrap();
    assert_eq!(stored_counts(&r, &r.with, 1).await, (2, 0));
    r
}

#[tokio::test]
async fn marking_one_leaves_a_repo_that_never_had_it() {
    let r = entangled().await;
    let others = [stored(&r, &r.with, 1).await, stored(&r, &r.with, 3).await];
    mark(&r, 4, true).await;
    assert_eq!(stored_counts(&r, &r.with, 1).await, (1, 0));
    assert_alike(&r, "marked").await;
    for before in others {
        let after = stored(&r, &r.with, before.number).await;
        assert_eq!((&after.blocks, &after.blocked_by), (&vec![], &vec![]));
        assert_eq!(after.updated_at, before.updated_at);
    }

    let four = stored(&r, &r.with, 4).await;
    assert_eq!(
        (&four.blocks, &four.blocked_by, four.parent),
        (&vec![3], &vec![1], Some(1)),
        "it keeps every link"
    );
    assert_eq!(events(&r, &r.with, 4).await, [IssueEventKind::MadeConfidential]);
    let relations = call(&r.state, &r.with, "issues/1/relations", Some(&developer()), None).await;
    let relations = relations.json();
    assert_eq!(relations["blocks"][0]["number"], 4, "{relations}");
    assert_eq!(relations["children"]["issues"][0]["number"], 4, "{relations}");
}

#[tokio::test]
async fn a_link_that_only_the_other_issue_stored_is_not_lost() {
    let r = entangled().await;
    let (issue, etag) = get_issue_unfiltered(r.state.backend.as_ref(), &r.state.cipher, &r.with.uid, 4)
        .await
        .unwrap();
    let halved = IssueMeta {
        blocks: vec![],
        blocked_by: vec![],
        ..issue.unwrap()
    };
    let put = gitquarry_tracker::storage::issues::put_issue(
        r.state.backend.as_ref(),
        &r.state.cipher,
        &r.with.uid,
        &halved,
        etag.as_deref(),
    );
    assert_eq!(put.await.unwrap(), Cas::Ok);
    mark(&r, 4, true).await;
    let four = stored(&r, &r.with, 4).await;
    assert_eq!((four.blocks, four.blocked_by), (vec![3], vec![1]));
    assert_alike(&r, "marked").await;
}

#[tokio::test]
async fn taking_the_mark_off_gives_back_all_but_what_is_still_hidden() {
    let r = entangled().await;
    mark(&r, 4, true).await;
    let sees = developer();
    // #4 is the one that stores its link to #2, which stays confidential.
    let relations = json!({
        "actor": "carol", "parent": 1, "blocks": [3, HIDDEN], "blocked_by": [1], "estimate": null, "is_moderator": true,
    });
    done(&r, "issues/4/relations", &sees, relations).await;
    assert_eq!(stored(&r, &r.with, 4).await.blocks, [3, HIDDEN]);
    mark(&r, 4, false).await;

    let four = stored(&r, &r.with, 4).await;
    assert!(!four.confidential && four.readers.is_empty());
    assert_eq!((four.blocks, four.blocked_by), (vec![3], vec![1]));
    assert_eq!(stored(&r, &r.with, HIDDEN).await.blocked_by, [4]);
    assert_eq!(stored(&r, &r.with, 1).await.blocks, [4]);
    assert_eq!(stored(&r, &r.with, 3).await.blocked_by, [4]);
    assert_eq!(stored_counts(&r, &r.with, 1).await, (2, 0));
    assert_eq!(events(&r, &r.with, 4).await.last(), Some(&IssueEventKind::MadePublic));

    let read = async |route: &str, viewer: &Viewer| {
        let answer = call(&r.state, &r.with, route, Some(viewer), None).await;
        assert_eq!(answer.status, StatusCode::OK, "{route}: {}", answer.body);
        answer.json()
    };
    let blocks = |relations: Value| -> Vec<u64> {
        let blocks = relations["blocks"].as_array().unwrap().iter();
        blocks.map(|issue| issue["number"].as_u64().unwrap()).collect()
    };
    let public = read("issues/4/relations", &Viewer::public()).await;
    assert_eq!(blocks(public), [3]);
    assert_eq!(blocks(read("issues/4/relations", &sees).await).len(), 2);
    let history = read("issues/4/events", &Viewer::public()).await;
    let named = |event: &&Value| event["kind"]["issue"] == HIDDEN || event["issue"] == HIDDEN;
    assert_eq!(history["events"].as_array().unwrap().iter().find(named), None);
}

#[tokio::test]
async fn the_index_agrees_after_a_mark_comes_and_goes() {
    let r = entangled().await;
    let sees = developer();
    for confidential in [true, false, true] {
        mark(&r, 4, confidential).await;
        // The first read may ask for a rebuild, which the later ones use.
        for _ in 0..3 {
            for (issue, field) in [(1, "blocks"), (3, "blocked_by")] {
                let route = format!("issues/{issue}/relations");
                let relations = call(&r.state, &r.with, &route, Some(&sees), None).await.json();
                let linked = relations[field].as_array().unwrap();
                assert_eq!(linked.len(), 1, "{confidential}: {relations}");
                assert_eq!(linked[0]["number"], 4, "{confidential}: {relations}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn an_edit_that_marks_it_moves_it_between_milestones_out_of_every_count() {
    let r = entangled().await;
    let created = milestone::create(&r.state, &r.with, "v2", "", "", "").await.unwrap();
    assert_eq!(created.number, 2);
    let four = stored(&r, &r.with, 4).await;
    let sees = developer();
    let to_two = |confidential: bool, milestone: u64| {
        edit(&four, json!({ "milestone": milestone, "confidential": confidential }))
    };
    for (confidential, on, first, second) in [
        (true, 2, (1, 0), (0, 0)),
        (false, 2, (1, 0), (1, 0)),
        (true, 1, (1, 0), (0, 0)),
        (false, 1, (2, 0), (0, 0)),
    ] {
        let mut body = to_two(confidential, on);
        body["expected_version"] = shown(&r, 4).await;
        done(&r, "issues/4/edit", &sees, body).await;
        assert_eq!(stored_counts(&r, &r.with, 1).await, first, "{confidential} {on}");
        assert_eq!(stored_counts(&r, &r.with, 2).await, second, "{confidential} {on}");
    }
}

/// Core raises the floor when told of it, which can't be undone, so a request with
/// anything else wrong has to be refused for that.
#[tokio::test]
async fn only_a_good_request_is_told_that_an_older_release_could_still_open_the_bucket() {
    let r = entangled().await;
    let (backend, cipher) = (r.state.backend.as_ref(), &r.state.cipher);
    let (_, etag) = DATA_VERSION.get::<Value>(backend, cipher).await.unwrap();
    let floor = json!({ "version": 4, "min_reader": 4 });
    let lowered = DATA_VERSION.put(backend, cipher, &floor, etag.as_deref()).await;
    assert_eq!(lowered.unwrap(), Cas::Ok);
    let sees = developer();
    let four = stored(&r, &r.with, 4).await;
    let new = |more: Value| {
        let mut body = json!({ "title": "t", "body": "", "actor": "carol", "confidential": true });
        body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        body
    };
    let marked = |more: Value| {
        let mut body = edit(&four, more);
        body["confidential"] = json!(true);
        body
    };
    let refused = StatusCode::BAD_REQUEST;
    for (viewer, route, body, status) in [
        (&sees, "issues", new(json!({ "title": "" })), refused),
        (&sees, "issues", new(json!({ "labels": ["nope"] })), refused),
        (&sees, "issues", new(json!({ "assignees": ["nope"] })), refused),
        (&sees, "issues", new(json!({ "milestone": 9 })), refused),
        (&sees, "issues", new(json!({ "parent": 9 })), refused),
        (&sees, "issues", new(json!({ "kind": "nope" })), refused),
        (&Viewer::public(), "issues", new(json!({})), StatusCode::FORBIDDEN),
        (&sees, "issues/4/edit", marked(json!({ "title": "" })), refused),
        (&sees, "issues/4/edit", marked(json!({ "labels_csv": "nope" })), refused),
        (
            &sees,
            "issues/4/edit",
            marked(json!({ "parent": { "set": 9 } })),
            refused,
        ),
        (&sees, "issues/9/edit", marked(json!({})), StatusCode::NOT_FOUND),
        (&r.reader, "issues/4/edit", marked(json!({})), StatusCode::FORBIDDEN),
        (
            &r.reader,
            "issues/4/change",
            change("set_confidential", true),
            StatusCode::FORBIDDEN,
        ),
        (
            &sees,
            "issues/9/change",
            change("set_confidential", true),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let answer = write(&r, route, viewer, body.clone()).await;
        assert_eq!(answer.status, status, "{route} {body}: {}", answer.body);
    }
    let stale = marked(json!({ "expected_version": "stale" }));
    let answer = write(&r, "issues/4/edit", &sees, stale).await;
    assert_eq!(answer.json()["code"], "edit_conflict", "{}", answer.body);

    for (route, body) in [
        ("issues", new(json!({}))),
        ("issues/4/edit", marked(json!({}))),
        ("issues/4/change", change("set_confidential", true)),
    ] {
        let answer = write(&r, route, &sees, body).await;
        assert_eq!(answer.status, StatusCode::CONFLICT, "{route}: {}", answer.body);
        assert_eq!(answer.json()["code"], "reader_floor", "{route}");
    }
    assert_eq!(stored(&r, &r.with, 4).await, four);
    assert_eq!(stored_counts(&r, &r.with, 1).await, (2, 0));
    let public = write(&r, "issues", &sees, new(json!({ "confidential": false }))).await;
    assert_eq!(public.json()["number"], 5, "no number was spent: {}", public.body);
}

#[tokio::test]
async fn the_filter_gives_the_confidential_ones_that_the_viewer_may_see() {
    let r = repos().await;
    let only = view(json!({ "page_size": 10, "confidential": true }));
    for (viewer, expected) in [(developer(), 1), (r.reader.clone(), 1), (Viewer::public(), 0)] {
        let answer = call(&r.state, &r.with, &only, Some(&viewer), None).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        let page = answer.json();
        assert_eq!(page["issues"].as_array().unwrap().len(), expected, "{viewer:?}");
        assert_eq!(page["open"], expected, "{viewer:?}");
    }
}

/// Whichever of them win, nobody is left reading it who isn't its author or
/// assigned to it, and no count tells of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn marking_and_assigning_at_once_never_leave_a_reader_behind() {
    for round in 0..8 {
        let r = entangled().await;
        let people = [("one", person(&r, "one", None)), ("two", person(&r, "two", None))];
        let sees = developer();
        let bodies = [
            change("set_confidential", true),
            change("set_assignees", json!(["one"])),
            change("set_confidential", true),
            change("set_assignees", json!(["two"])),
            change("set_confidential", false),
            change("set_assignees", json!([])),
            change("set_confidential", true),
            change("set_milestone", Value::Null),
        ];
        let writes = bodies.iter().map(async |body| {
            let mut body = body.clone();
            body["confirmed_version"] = shown(&r, 4).await;
            write(&r, "issues/4/change", &sees, body).await
        });
        for (body, answer) in bodies.iter().zip(join_all(writes).await) {
            let refused = answer.status == StatusCode::CONFLICT && body["change"]["value"] == false;
            assert!(answer.status == StatusCode::OK || refused, "{body}: {}", answer.body);
        }
        // Whatever order they took, the last word is a mark.
        while write(&r, "issues/4/change", &sees, change("set_confidential", true))
            .await
            .body
            != "true"
        {}

        let four = stored(&r, &r.with, 4).await;
        assert!(four.confidential);
        for (name, viewer) in &people {
            let reads = four.readers.contains(viewer.uid().unwrap());
            let assigned = four.assignees.iter().any(|assignee| assignee == name);
            assert!(!reads || assigned, "round {round}: {name} reads {four:?}");
        }
        for number in [1, 3] {
            let route = format!("issues/{number}/relations");
            let relations = call(&r.state, &r.with, &route, Some(&Viewer::public()), None).await;
            assert!(!relations.body.contains(CANARY), "round {round}: {}", relations.body);
        }
        let counted = call(&r.state, &r.with, "milestones/1?reconcile=1", None, None)
            .await
            .json();
        assert_eq!(counted["open_issues"], 1, "round {round}");
    }
}
