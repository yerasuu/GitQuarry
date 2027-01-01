//! A confidential issue on the loopback routes, for a viewer who may not see
//! it: every answer is the one of a repo that never had it.

use crate::common;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use common::{FakeCore, test_state, test_target};
use gitquarry_config::{CONFIDENTIAL_READER_FLOOR, DATA_VERSION};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue::{self, FlagChange, IssueChange, IssueFlag, events};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, issues_collection, put_issue};
use gitquarry_wire::tracker::{MAX_PINNED_ISSUES, VIEWER_PARAM, Viewer};
use gitquarry_wire::{UNREADABLE_HEADER, Uid};
use http_body_util::BodyExt;
use s3db::Cas;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

pub(crate) const CANARY: &str = "zanahoria";
pub(crate) const HIDDEN: u64 = 2;
pub(crate) const STAMP: &str = "2026-01-01T00:00:00Z";

pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    headers: HeaderMap,
    pub(crate) body: String,
}

impl Answer {
    /// What two repos with the same issues answer alike: versions are the
    /// bucket's, one for each write.
    pub(crate) fn comparable(&self) -> (StatusCode, Vec<(String, String)>, Value) {
        fn without_versions(value: &mut Value) {
            match value {
                Value::Object(fields) => {
                    fields.remove("version");
                    fields.values_mut().for_each(without_versions);
                }
                Value::Array(items) => items.iter_mut().for_each(without_versions),
                _ => {}
            }
        }
        let mut body = serde_json::from_str(&self.body).unwrap_or_else(|_| Value::String(self.body.clone()));
        without_versions(&mut body);
        let headers = self
            .headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
            .collect();
        (self.status, headers, body)
    }

    pub(crate) fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

pub(crate) struct Repos {
    _dir: tempfile::TempDir,
    pub(crate) fake: FakeCore,
    pub(crate) state: Arc<TrackerState>,
    /// Issues 1 and 3 only.
    pub(crate) without: TrackerTarget,
    /// The same, and a confidential [`HIDDEN`] with a thread.
    pub(crate) with: TrackerTarget,
    /// The hidden one's comment.
    pub(crate) comment: String,
    pub(crate) reader: Viewer,
}

pub(crate) async fn put(state: &TrackerState, target: &TrackerTarget, issue: &IssueMeta) {
    let put = put_issue(state.backend.as_ref(), &state.cipher, &target.uid, issue, None).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

pub(crate) fn public_issue(number: u64) -> IssueMeta {
    IssueMeta {
        number,
        title: format!("Issue {number}"),
        body: "a body".to_string(),
        author: "alice".to_string(),
        created_at: STAMP.to_string(),
        updated_at: STAMP.to_string(),
        ..IssueMeta::default()
    }
}

pub(crate) fn developer() -> Viewer {
    Viewer::account(Uid::new(), true)
}

pub(crate) async fn repos() -> Repos {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let floor = json!({ "version": CONFIDENTIAL_READER_FLOOR, "min_reader": CONFIDENTIAL_READER_FLOOR });
    let recorded = DATA_VERSION
        .put(state.backend.as_ref(), &state.cipher, &floor, None)
        .await;
    assert_eq!(recorded.unwrap(), Cas::Ok);
    let (without, with) = (test_target(), test_target());
    for target in [&without, &with] {
        for number in [1, 3] {
            put(&state, target, &public_issue(number)).await;
        }
    }
    let reader = Uid::new();
    let hidden = IssueMeta {
        title: format!("{CANARY} title"),
        body: format!("{CANARY} body, see #1"),
        labels: vec![format!("{CANARY}-label")],
        author: format!("{CANARY}-author"),
        assignees: vec![format!("{CANARY}-assignee")],
        confidential: true,
        readers: vec![reader.clone()],
        ..public_issue(HIDDEN)
    };
    put(&state, &with, &hidden).await;

    let sees = developer();
    issue::add_comment(
        &state,
        &with,
        &sees,
        HIDDEN,
        "alice",
        &format!("{CANARY} comment"),
        Locale::En,
    )
    .await
    .unwrap();
    let priority = IssueChange::SetEstimate(Some(3));
    let changed = issue::change(&state, &with, &sees, HIDDEN, "alice", priority, Locale::En).await;
    assert_eq!(changed.unwrap(), Cas::Ok);
    for flag in [IssueFlag::Pinned, IssueFlag::Locked] {
        let change = FlagChange {
            actor: "alice",
            is_moderator: true,
            flag,
            enabled: true,
            expected_version: None,
        };
        let set = issue::set_flag(&state, &with, &sees, HIDDEN, change, Locale::En).await;
        assert_eq!(set.unwrap(), Cas::Ok);
    }
    let thread = issue::list_readable_comments(&state, &with, &sees, HIDDEN)
        .await
        .unwrap()
        .unwrap();
    let events = events::list(&state, &with, &sees, HIDDEN).await.unwrap().unwrap();
    assert!(!events.events.is_empty());
    Repos {
        _dir: dir,
        fake,
        state,
        without,
        with,
        comment: thread.items[0].0.clone(),
        reader: Viewer::account(reader, false),
    }
}

/// `route` is under `/_internal/` and may have a query; `viewer` is left out of
/// it when `None`.
pub(crate) async fn call(
    state: &Arc<TrackerState>,
    target: &TrackerTarget,
    route: &str,
    viewer: Option<&Viewer>,
    body: Option<&Value>,
) -> Answer {
    let mut url = reqwest::Url::parse("http://tracker/_internal/")
        .unwrap()
        .join(route)
        .unwrap();
    url.query_pairs_mut().append_pair("uid", target.uid.as_str());
    if let Some(viewer) = viewer {
        url.query_pairs_mut()
            .append_pair(VIEWER_PARAM, &serde_json::to_string(viewer).unwrap());
    }
    let uri = format!("{}?{}", url.path(), url.query().unwrap());
    let request = match body {
        Some(body) => Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => Request::get(uri).body(Body::empty()),
    };
    let resp = gitquarry_tracker::web::router(Arc::clone(state))
        .oneshot(request.unwrap())
        .await
        .unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

pub(crate) fn view(request: Value) -> String {
    let mut whole = serde_json::to_value(gitquarry_wire::tracker::IssueViewRequest::default()).unwrap();
    whole
        .as_object_mut()
        .unwrap()
        .extend(request.as_object().unwrap().clone());
    let mut url = reqwest::Url::parse("http://tracker/").unwrap();
    url.query_pairs_mut().append_pair("view", &whole.to_string());
    format!("issues/view?{}", url.query().unwrap())
}

fn reads() -> Vec<String> {
    let mut reads: Vec<String> = [
        "issues",
        "issues?status=open",
        "issues?limit=2",
        "issues?brief=1",
        "issues?q=2",
        "issues?q=zanahoria",
        "issues?numbers=1,2,3",
        "issues?numbers=2",
        "issues/2",
        "issues/2/comments",
        "issues/2/events",
        "issues/2/relations",
        "issues/2/related",
        "issues/2/merge-requests",
    ]
    .map(str::to_string)
    .to_vec();
    reads.extend(
        [
            json!({ "page_size": 10 }),
            json!({ "page_size": 1, "page": 2 }),
            // Past the last page is the last page, whose number tells how many there are.
            json!({ "page_size": 1, "page": 9 }),
            json!({ "page_size": 10, "status": "closed" }),
            json!({ "page_size": 10, "text": [CANARY] }),
            json!({ "page_size": 10, "labels": [format!("{CANARY}-label")] }),
            json!({ "page_size": 10, "author": format!("{CANARY}-author") }),
        ]
        .map(view),
    );
    reads
}

fn writes(comment: &str) -> Vec<(String, Value)> {
    let actor = "mallory";
    let edit = json!({ "actor": actor, "title": "t", "body": "b", "labels_csv": "", "assignees_csv": "" });
    let flag = |flag: &str, enabled: bool| json!({ "actor": actor, "is_moderator": true, "flag": flag, "enabled": enabled, "expected_version": "stale" });
    let said = |is_moderator: bool| json!({ "actor": actor, "body": "hi", "is_moderator": is_moderator });
    let mut writes = vec![
        ("edit".to_string(), edit.clone()),
        ("edit".to_string(), {
            let mut stale = edit;
            stale["expected_version"] = json!("stale");
            stale
        }),
        (
            "change".to_string(),
            json!({ "actor": actor, "change": { "op": "set_estimate", "value": 5 } }),
        ),
        (
            "relations".to_string(),
            json!({ "actor": actor, "parent": 1, "blocks": [], "blocked_by": [], "estimate": null }),
        ),
        (
            "related".to_string(),
            json!({ "actor": actor, "add": [1], "remove": [], "is_moderator": true }),
        ),
        ("close".to_string(), json!({ "actor": actor })),
        ("reopen".to_string(), json!({ "actor": actor })),
        ("transition".to_string(), json!({ "actor": actor, "state": "open" })),
        ("transition".to_string(), json!({ "actor": actor, "state": "closed" })),
        ("flag".to_string(), flag("pinned", true)),
        ("flag".to_string(), flag("locked", false)),
        ("comments".to_string(), said(false)),
        ("comments".to_string(), said(true)),
    ];
    for is_moderator in [false, true] {
        writes.push((format!("comments/{comment}/edit"), said(is_moderator)));
        writes.push((
            format!("comments/{comment}/delete"),
            json!({ "actor": actor, "is_moderator": is_moderator }),
        ));
    }
    writes
}

#[tokio::test]
async fn whoever_may_not_see_it_reads_a_repo_without_it() {
    let r = repos().await;
    let other = Viewer::account(Uid::new(), false);
    for viewer in [None, Some(&Viewer::public()), Some(&other)] {
        for route in reads() {
            let with = call(&r.state, &r.with, &route, viewer, None).await;
            let without = call(&r.state, &r.without, &route, viewer, None).await;
            assert_eq!(with.comparable(), without.comparable(), "{route} for {viewer:?}");
            assert!(!with.body.contains(CANARY), "{route}: {}", with.body);
        }
    }
}

#[tokio::test]
async fn its_thread_is_not_found_instead_of_empty() {
    let r = repos().await;
    for route in ["issues/2", "issues/2/comments", "issues/2/events"] {
        let answer = call(&r.state, &r.with, route, None, None).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{route}: {}", answer.body);
    }
}

#[tokio::test]
async fn whoever_may_see_it_still_reads_it_all() {
    let r = repos().await;
    for viewer in [developer(), r.reader.clone()] {
        for route in ["issues", "issues/2", "issues/2/comments", "issues?numbers=2"] {
            let answer = call(&r.state, &r.with, route, Some(&viewer), None).await;
            assert_eq!(answer.status, StatusCode::OK, "{route}: {}", answer.body);
            assert!(answer.body.contains(CANARY), "{route} for {viewer:?}: {}", answer.body);
        }
        let events = call(&r.state, &r.with, "issues/2/events", Some(&viewer), None).await;
        assert_ne!(events.json()["events"], json!([]), "{}", events.body);
        let page = call(
            &r.state,
            &r.with,
            &view(json!({ "page_size": 10 })),
            Some(&viewer),
            None,
        )
        .await;
        assert_eq!(page.json()["open"], 3, "{}", page.body);
        assert_eq!(page.json()["pinned"][0]["number"], HIDDEN, "{}", page.body);
    }
}

#[tokio::test]
async fn a_write_to_it_is_refused_as_one_to_a_missing_issue_and_changes_nothing() {
    let r = repos().await;
    let (backend, cipher) = (r.state.backend.as_ref(), &r.state.cipher);
    let before = get_issue_unfiltered(backend, cipher, &r.with.uid, HIDDEN)
        .await
        .unwrap();
    let other = Viewer::account(Uid::new(), false);
    for viewer in [None, Some(&Viewer::public()), Some(&other)] {
        for (route, body) in writes(&r.comment) {
            let route = format!("issues/{HIDDEN}/{route}");
            let with = call(&r.state, &r.with, &route, viewer, Some(&body)).await;
            let without = call(&r.state, &r.without, &route, viewer, Some(&body)).await;
            assert_eq!(with.status, StatusCode::NOT_FOUND, "{route} {body}: {}", with.body);
            assert_eq!(with.comparable(), without.comparable(), "{route} {body}");
        }
    }
    let after = get_issue_unfiltered(backend, cipher, &r.with.uid, HIDDEN)
        .await
        .unwrap();
    assert_eq!(before.1, after.1, "the issue was rewritten");
    let comments = issue::list_readable_comments(&r.state, &r.with, &r.reader, HIDDEN)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(comments.items.len(), 1);
    assert_eq!(comments.items[0].1.body, format!("{CANARY} comment"));
}

/// The refusal names the pinned ones, and a lower limit would tell of one more.
#[tokio::test]
async fn a_hidden_pin_takes_no_room_from_the_ones_that_show() {
    let r = repos().await;
    let pin = json!({ "actor": "carol", "is_moderator": true, "flag": "pinned", "enabled": true });
    let numbers: Vec<u64> = (10..).take(MAX_PINNED_ISSUES).collect();
    for number in &numbers {
        put(&r.state, &r.with, &public_issue(*number)).await;
        let answer = call(&r.state, &r.with, &format!("issues/{number}/flag"), None, Some(&pin)).await;
        assert_eq!(answer.status, StatusCode::OK, "#{number}: {}", answer.body);
    }
    let answer = call(&r.state, &r.with, "issues/1/flag", None, Some(&pin)).await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.body);
    assert!(!answer.body.contains(&format!("#{HIDDEN}")), "{}", answer.body);
}

/// Gives stored issue `number` a status no version writes: it still decrypts, but
/// can't be parsed.
pub(crate) async fn damage(state: &TrackerState, target: &TrackerTarget, number: u64) {
    let issues = issues_collection(&target.uid);
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let name = number.to_string();
    let (record, etag) = issues.get::<Value>(backend, cipher, &name).await.unwrap();
    let mut record = record.unwrap();
    record["status"] = json!("Archived");
    let damaged = issues.put(backend, cipher, &name, &record, etag.as_deref()).await;
    assert_eq!(damaged.unwrap(), Cas::Ok);
}

/// Whether it is confidential can't be told, so it is treated as such.
#[tokio::test]
async fn an_issue_that_cannot_be_parsed_is_only_told_to_whoever_sees_every_issue() {
    let r = repos().await;
    damage(&r.state, &r.with, HIDDEN).await;

    for viewer in [None, Some(&r.reader)] {
        for route in reads() {
            let with = call(&r.state, &r.with, &route, viewer, None).await;
            let without = call(&r.state, &r.without, &route, viewer, None).await;
            assert_eq!(with.comparable(), without.comparable(), "{route} for {viewer:?}");
        }
        for (route, body) in writes(&r.comment) {
            let route = format!("issues/{HIDDEN}/{route}");
            let answer = call(&r.state, &r.with, &route, viewer, Some(&body)).await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{route} {body}: {}", answer.body);
        }
    }

    let sees = developer();
    for route in ["issues", "issues?numbers=2"] {
        let answer = call(&r.state, &r.with, route, Some(&sees), None).await;
        assert_eq!(answer.headers[UNREADABLE_HEADER], "1", "{route}");
    }
    let page = call(&r.state, &r.with, &view(json!({ "page_size": 10 })), Some(&sees), None).await;
    assert_eq!(page.json()["unreadable"], 1, "{}", page.body);
    let thread = call(&r.state, &r.with, "issues/2/comments", Some(&sees), None).await;
    assert!(thread.body.contains(CANARY), "{}", thread.body);
    let answer = call(&r.state, &r.with, "issues/2", Some(&sees), None).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", answer.body);
}
