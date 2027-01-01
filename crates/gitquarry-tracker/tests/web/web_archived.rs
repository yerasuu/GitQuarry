//! The layer that keeps an archived repo from changing, over a real socket: the
//! last word on a write, whatever core's own pages and API forgot to check.

use crate::common::{FakeCore, test_state, test_target};
use gitquarry_tracker::core_client::CoreClient;
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_wire::tracker::{IssueStatus, IssueSummary, TrackerErrorBody, TrackerErrorCode};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;

struct Tracker {
    base: String,
    target: TrackerTarget,
    _dir: tempfile::TempDir,
}

/// A tracker with issue #1 on `target`, whose core is `core` when given.
async fn tracker(core: Option<CoreClient>) -> (Tracker, FakeCore) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    issue::create(&state, &target, "Bug", "", "alice").await.unwrap();
    let state = match core {
        Some(core) => Arc::new(TrackerState {
            core,
            ..(*state).clone()
        }),
        None => state,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, gitquarry_tracker::web::router(state))
            .await
            .unwrap();
    });
    let tracker = Tracker {
        base: format!("http://{addr}/_internal"),
        target,
        _dir: dir,
    };
    (tracker, fake)
}

impl Tracker {
    async fn post(&self, path: &str, body: &Value) -> (StatusCode, String) {
        let url = format!("{}/{path}?uid={}", self.base, self.target.uid);
        let resp = reqwest::Client::new().post(url).json(body).send().await.unwrap();
        (resp.status(), resp.text().await.unwrap())
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> T {
        let url = format!("{}/{path}?uid={}", self.base, self.target.uid);
        reqwest::get(url).await.unwrap().json().await.unwrap()
    }

    async fn titles(&self) -> Vec<String> {
        let issues: Vec<IssueSummary> = self.get("issues").await;
        issues.into_iter().map(|issue| issue.title).collect()
    }
}

/// A request body isn't even looked at, so a route needs no case of its own here.
#[tokio::test]
async fn an_archived_repo_is_read_and_never_written() {
    let (tracker, fake) = tracker(None).await;
    fake.archived.store(true, Ordering::SeqCst);
    let new = json!({ "title": "New", "body": "", "actor": "alice" });
    for path in [
        "issues",
        "issues/1/edit",
        "issues/1/change",
        "issues/1/relations",
        "issues/1/related",
        "issues/1/close",
        "issues/1/reopen",
        "issues/1/transition",
        "issues/1/flag",
        "issues/1/comments",
        "issues/1/comments/x/edit",
        "issues/1/comments/x/delete",
        "issues/1/questions",
        "issues/1/questions/x/answer",
        "issues/1/time",
        "issues/1/time/x/edit",
        "issues/1/time/x/delete",
        "merge-requests/1/issues",
        "board/columns",
        "board/columns/replace",
        "board/columns/0/cards",
        "board/cards/1/move",
        "milestones",
        "milestones/1/edit",
        "milestones/1/close",
    ] {
        let (status, body) = tracker.post(path, &new).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        let refusal: TrackerErrorBody = serde_json::from_str(&body).unwrap();
        assert_eq!(refusal.code, Some(TrackerErrorCode::Archived), "{path}");
    }
    assert_eq!(tracker.titles().await, ["Bug"]);

    fake.archived.store(false, Ordering::SeqCst);
    let (status, body) = tracker.post("issues", &new).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(tracker.titles().await.len(), 2);
}

#[tokio::test]
async fn nothing_is_written_while_core_cannot_say_whether_the_repo_is_archived() {
    let nobody = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = nobody.local_addr().unwrap();
    drop(nobody);
    let core = CoreClient::new(format!("http://{addr}"), "unused".to_string()).unwrap();
    let (tracker, _) = tracker(Some(core)).await;
    let milestone = json!({ "title": "1.0", "description": "", "due_date": "", "start_date": "" });
    let (status, body) = tracker.post("milestones", &milestone).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(tracker.get::<Value>("milestones").await, json!([]));
}

/// The merge landed before the repo was archived, and core tells of it only once.
#[tokio::test]
async fn a_merge_that_landed_still_closes_its_issues() {
    let (tracker, fake) = tracker(None).await;
    fake.archived.store(true, Ordering::SeqCst);
    let merged = json!({
        "repo_uid": tracker.target.uid, "mr_number": 7, "actor": "alice", "title": "closes #1", "description": ""
    });
    let (status, body) = tracker.post("tracker/merge-request-merged", &merged).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issues: Vec<IssueSummary> = tracker.get("issues").await;
    assert_eq!(issues[0].status, IssueStatus::Closed);
}
