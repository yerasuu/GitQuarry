//! Two tracker processes on one bucket: what one of them keeps in memory never
//! shows an issue that the other has hidden.

use crate::counting::CountingBackend;
use crate::web_confidential::{HIDDEN, Repos, developer, public_issue, put, repos, view};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_tracker::domain::milestone;
use gitquarry_tracker::state::TrackerState;
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, issues_collection};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{NamedAccount, VIEWER_PARAM, Viewer};
use http_body_util::BodyExt;
use s3db::{Backend, Cas};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tower::ServiceExt;

const CANARY: &str = "calabaza";
/// The public issue that gets marked; #3 is its child.
const MARKED: u64 = 4;

/// One process: unlike [`crate::web_confidential::call`], it remembers.
#[derive(Clone)]
struct Process {
    router: Router,
    uid: Uid,
}

impl Process {
    fn over(r: &Repos, backend: Arc<dyn Backend>) -> Self {
        let state = TrackerState {
            backend,
            ..(*r.state).clone()
        };
        Self {
            router: gitquarry_tracker::web::router(Arc::new(state)),
            uid: r.with.uid.clone(),
        }
    }

    fn of(r: &Repos) -> Self {
        Self::over(r, Arc::clone(&r.state.backend))
    }

    async fn send(&self, route: &str, viewer: &Viewer, body: Option<&Value>) -> String {
        let mut url = reqwest::Url::parse("http://tracker/_internal/")
            .unwrap()
            .join(route)
            .unwrap();
        url.query_pairs_mut()
            .append_pair("uid", self.uid.as_str())
            .append_pair(VIEWER_PARAM, &serde_json::to_string(viewer).unwrap());
        let uri = format!("{}?{}", url.path(), url.query().unwrap());
        let request = match body {
            Some(body) => Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => Request::get(uri).body(Body::empty()),
        };
        let resp = self.router.clone().oneshot(request.unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
        body
    }

    async fn read(&self, route: &str, viewer: &Viewer) -> String {
        self.send(route, viewer, None).await
    }

    async fn write(&self, route: &str, body: Value) {
        assert_eq!(self.send(route, &developer(), Some(&body)).await, "true", "{route}");
    }

    async fn mark(&self, confidential: bool) {
        let shown: Value = serde_json::from_str(&self.read(&format!("issues/{MARKED}"), &developer()).await).unwrap();
        let body = json!({
            "actor": "carol",
            "change": { "op": "set_confidential", "value": confidential },
            "confirmed_version": shown["version"],
        });
        self.write(&format!("issues/{MARKED}/change"), body).await;
    }
}

/// [`repos`] with [`MARKED`] in the repo that the processes serve, on its
/// milestone.
async fn with_one_to_mark() -> Repos {
    let r = repos().await;
    milestone::create(&r.state, &r.with, "v1", "", "", "").await.unwrap();
    let marked = IssueMeta {
        title: format!("{CANARY} title"),
        body: format!("{CANARY} body"),
        milestone: Some(1),
        pinned: true,
        ..public_issue(MARKED)
    };
    put(&r.state, &r.with, &marked).await;
    let (child, etag) = get_issue_unfiltered(r.state.backend.as_ref(), &r.state.cipher, &r.with.uid, 3)
        .await
        .unwrap();
    let child = IssueMeta {
        parent: Some(MARKED),
        ..child.unwrap()
    };
    let linked = issues_collection(&r.with.uid)
        .put(r.state.backend.as_ref(), &r.state.cipher, "3", &child, etag.as_deref())
        .await;
    assert_eq!(linked.unwrap(), Cas::Ok);
    r
}

/// Every route that may answer from memory.
fn kept_routes() -> Vec<String> {
    vec![
        "issues".to_string(),
        "issues?status=open".to_string(),
        format!("issues?q={CANARY}"),
        "issues?milestone=1".to_string(),
        "issues?limit=1".to_string(),
        "milestones?reconcile=1".to_string(),
        "milestones/1?reconcile=1".to_string(),
        view(json!({ "page_size": 10 })),
        view(json!({ "page_size": 10, "text": [CANARY] })),
        view(json!({ "page_size": 10, "confidential": true })),
    ]
}

fn an_edit(more: Value) -> Value {
    let mut body = json!({
        "actor": "carol", "title": format!("{CANARY} title"), "body": format!("{CANARY} body"),
        "labels_csv": "", "assignees_csv": "", "milestone": 1,
    });
    body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    body
}

#[tokio::test]
async fn an_issue_marked_by_one_process_is_gone_at_once_from_the_other() {
    let set = json!({ "actor": "carol", "change": { "op": "set_confidential", "value": true } });
    for (action, body) in [("change", set), ("edit", an_edit(json!({ "confidential": true })))] {
        for route in kept_routes() {
            for viewer in [Viewer::public(), Viewer::account(Uid::new(), false), developer()] {
                let what = format!("{action}, {route}, {viewer:?}");
                let r = with_one_to_mark().await;
                let (one, other) = (Process::of(&r), Process::of(&r));
                let all = other.read("issues", &viewer).await;
                assert!(all.contains(CANARY), "{what}: {all}");
                let before = other.read(&route, &viewer).await;

                one.write(&format!("issues/{MARKED}/{action}"), body.clone()).await;

                let after = other.read(&route, &viewer).await;
                // A process that has kept nothing can't be behind.
                assert_eq!(after, Process::of(&r).read(&route, &viewer).await, "{what}");
                if !viewer.sees_confidential() {
                    assert!(!after.contains(CANARY), "{what}: {after}");
                    let named = before.contains(CANARY) || before.contains("\"open_issues\":1");
                    assert!(!named || after != before, "{what}: {after}");
                }
            }
        }
    }
}

#[tokio::test]
async fn text_taken_out_while_an_issue_was_confidential_does_not_come_back_with_it() {
    let r = with_one_to_mark().await;
    let (one, other) = (Process::of(&r), Process::of(&r));
    let anybody = Viewer::public();
    assert!(other.read("issues", &anybody).await.contains(CANARY));

    one.mark(true).await;
    let redacted = an_edit(json!({ "title": "Redacted", "body": "" }));
    one.write(&format!("issues/{MARKED}/edit"), redacted).await;
    one.mark(false).await;

    let after = other.read("issues", &anybody).await;
    assert!(after.contains("Redacted") && !after.contains(CANARY), "{after}");
}

#[tokio::test]
async fn whoever_is_taken_off_an_issue_by_one_process_loses_it_at_once_in_the_other() {
    let r = with_one_to_mark().await;
    let zoe = Uid::new();
    let account = NamedAccount {
        uid: zoe.clone(),
        created_at: None,
        vouched_since: None,
    };
    r.fake.accounts.lock().unwrap().insert("zoe".to_string(), account);
    r.fake.users.lock().unwrap().insert("zoe".to_string());
    let zoe = Viewer::account(zoe, false);
    let (one, other) = (Process::of(&r), Process::of(&r));
    let assigned = an_edit(json!({ "confidential": true, "assignees_csv": "zoe" }));
    one.write(&format!("issues/{MARKED}/edit"), assigned).await;
    for route in kept_routes() {
        other.read(&route, &zoe).await;
    }
    assert!(other.read("issues", &zoe).await.contains(CANARY));

    let nobody = json!({ "actor": "carol", "change": { "op": "set_assignee", "value": null } });
    one.write(&format!("issues/{MARKED}/change"), nobody).await;

    for route in kept_routes() {
        let after = other.read(&route, &zoe).await;
        assert!(!after.contains(CANARY), "{route}: {after}");
        assert_eq!(after, Process::of(&r).read(&route, &zoe).await, "{route}");
    }
}

/// Lets everything through but the read of one key, which waits for a permit
/// once it has its answer.
#[derive(Debug)]
struct Held {
    inner: Arc<dyn Backend>,
    key: String,
    reached: Semaphore,
    go_on: Semaphore,
}

#[async_trait::async_trait]
impl Backend for Held {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        let found = self.inner.get(key).await;
        if key == self.key {
            self.reached.add_permits(1);
            self.go_on.acquire().await?.forget();
        }
        found
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &std::path::Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &std::path::Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The scan belongs to a request made before the mark, which may still show the
/// issue; the one that joins it was made after.
#[tokio::test]
async fn a_scan_that_read_the_issue_before_the_mark_does_not_answer_a_request_made_after_it() {
    let r = with_one_to_mark().await;
    let held = Arc::new(Held {
        inner: Arc::clone(&r.state.backend),
        key: issues_collection(&r.with.uid).key(&MARKED.to_string()).unwrap(),
        reached: Semaphore::new(0),
        go_on: Semaphore::new(0),
    });
    let (one, other) = (
        Process::of(&r),
        Process::over(&r, Arc::clone(&held) as Arc<dyn Backend>),
    );
    let reader = |process: Process| tokio::spawn(async move { process.read("issues", &Viewer::public()).await });

    let first = reader(other.clone());
    held.reached.acquire().await.unwrap().forget();
    one.mark(true).await;
    let second = reader(other.clone());
    // For it to be waiting on the scan; if it isn't yet, it has less to get wrong.
    tokio::time::sleep(Duration::from_millis(200)).await;
    held.go_on.add_permits(100);

    first.await.unwrap();
    let second = second.await.unwrap();
    assert!(!second.contains(CANARY), "{second}");
}

/// The listings after the one that found out are kept as any other, also with
/// an issue that is public again and that is read each time.
#[tokio::test]
async fn a_mark_costs_the_other_process_one_scan() {
    const MORE: u64 = 30;
    const LISTINGS: usize = 10;
    let r = with_one_to_mark().await;
    for number in 10..10 + MORE {
        put(&r.state, &r.with, &public_issue(number)).await;
    }
    let counting = CountingBackend::wrap(Arc::clone(&r.state.backend));
    let (one, other) = (
        Process::of(&r),
        Process::over(&r, Arc::clone(&counting) as Arc<dyn Backend>),
    );
    let stored = MORE as usize + 4;
    let anybody = Viewer::public();
    other.read("issues", &anybody).await;

    for (marked, reads) in [(true, 1 + stored), (false, LISTINGS)] {
        one.mark(marked).await;
        // Made public, an issue only shows in the other process once it reads them all.
        let other = if marked {
            other.clone()
        } else {
            let other = Process::over(&r, Arc::clone(&counting) as Arc<dyn Backend>);
            assert!(other.read("issues", &anybody).await.contains(CANARY));
            other
        };
        let before = counting.counts().gets;
        for _ in 0..LISTINGS {
            let listed = other.read("issues", &anybody).await;
            assert_eq!(listed.contains(CANARY), !marked, "{listed}");
        }
        let took = counting.counts().gets - before;
        assert!(took <= reads, "marked: {marked}, {LISTINGS} listings took {took} reads");
    }
    assert!(
        !other
            .read(&format!("issues?q={HIDDEN}"), &anybody)
            .await
            .contains("zanahoria")
    );
}
