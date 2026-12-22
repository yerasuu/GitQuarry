//! What repeated `GET /_internal/issues` cost in storage reads, and that a
//! listing answered from memory never hides a write or crosses repos.

mod common;
mod counting;

use common::{test_state, test_target};
use counting::CountingBackend;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_wire::tracker::IssueSummary;
use s3db::Backend;
use std::sync::Arc;

const ISSUES: usize = 30;

struct Served {
    base: String,
    state: Arc<TrackerState>,
    counting: Arc<CountingBackend>,
    fake: common::FakeCore,
}

impl Served {
    async fn over(root: &std::path::Path) -> Self {
        let (plain, fake) = test_state(root).await;
        let counting = CountingBackend::wrap(Arc::clone(&plain.backend));
        let state = Arc::new(TrackerState {
            backend: Arc::clone(&counting) as Arc<dyn Backend>,
            ..(*plain).clone()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = gitquarry_tracker::web::router(Arc::clone(&state));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Served {
            base: format!("http://{addr}/_internal"),
            state,
            counting,
            fake,
        }
    }

    async fn seed(&self, target: &TrackerTarget, issues: usize) {
        for n in 1..=issues {
            gitquarry_tracker::domain::issue::create(&self.state, target, &format!("Issue {n}"), "b", "alice")
                .await
                .unwrap();
        }
    }

    async fn list(&self, target: &TrackerTarget, extra: &str) -> Vec<IssueSummary> {
        let resp = reqwest::get(format!("{}/issues?uid={}{extra}", self.base, target.uid))
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        resp.json().await.unwrap()
    }

    async fn post(&self, path: &str, body: serde_json::Value) {
        let resp = reqwest::Client::new()
            .post(format!("{}/{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        assert!(status.is_success(), "{path}: {status} {}", resp.text().await.unwrap());
    }

    fn gets(&self) -> usize {
        self.counting.counts().gets
    }
}

#[tokio::test]
async fn repeated_listings_read_the_issues_once() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    served.seed(&target, ISSUES).await;

    let before = served.gets();
    for status in ["", "&status=open", "&status=closed", "", "&status=open"] {
        let expected = if status == "&status=closed" { 0 } else { ISSUES };
        assert_eq!(served.list(&target, status).await.len(), expected, "{status}");
    }
    let reads = served.gets() - before;
    assert!(reads <= ISSUES, "5 listings of {ISSUES} issues took {reads} reads");
}

#[tokio::test]
async fn a_burst_of_listings_shares_one_scan() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    served.seed(&target, ISSUES).await;

    let before = served.gets();
    let listed = futures::future::join_all((0..20).map(|_| served.list(&target, ""))).await;
    assert!(listed.iter().all(|issues| issues.len() == ISSUES));
    let in_flight = served.counting.counts().max_in_flight;
    assert!(in_flight <= ISSUES, "{in_flight} reads in flight at once");
    let reads = served.gets() - before;
    assert!(
        reads <= ISSUES,
        "20 listings at once of {ISSUES} issues took {reads} reads"
    );
}

#[tokio::test]
async fn every_kind_of_write_shows_in_the_next_listing() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    let uid = &target.uid;
    served.seed(&target, 2).await;
    assert_eq!(served.list(&target, "").await.len(), 2);

    served
        .post(
            &format!("issues?uid={uid}"),
            serde_json::json!({ "title": "Third", "body": "", "actor": "alice" }),
        )
        .await;
    assert_eq!(served.list(&target, "").await[0].title, "Third");

    served
        .post(
            &format!("issues/3/close?uid={uid}"),
            serde_json::json!({ "actor": "alice" }),
        )
        .await;
    assert_eq!(served.list(&target, "&status=closed").await.len(), 1);

    // Names its repo in the body, not in `?uid=`.
    served.fake.merge_requests.lock().unwrap().insert(7);
    served
        .post(
            "tracker/merge-request-merged",
            serde_json::json!({ "repo_uid": uid, "mr_number": 7, "actor": "bob", "title": "closes #1", "description": "" }),
        )
        .await;
    assert_eq!(served.list(&target, "&status=closed").await.len(), 2);
}

/// Listings keep running while issues are filed, so scans overlap the
/// writes at every point; one that began before a write must not answer a
/// request made after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scan_overlapping_a_write_never_hides_it_afterwards() {
    let dir = tempfile::tempdir().unwrap();
    let served = Arc::new(Served::over(dir.path()).await);
    let target = test_target();
    served.seed(&target, 5).await;

    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (served, target) = (Arc::clone(&served), target.clone());
            tokio::spawn(async move {
                loop {
                    served.list(&target, "").await;
                }
            })
        })
        .collect();
    for n in 6..=30 {
        served
            .post(
                &format!("issues?uid={}", target.uid),
                serde_json::json!({ "title": format!("Issue {n}"), "body": "", "actor": "alice" }),
            )
            .await;
        assert_eq!(served.list(&target, "").await[0].number, n);
    }
    for reader in readers {
        reader.abort();
    }
}

#[tokio::test]
async fn one_repos_listing_never_answers_for_another() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let (secret, other) = (test_target(), test_target());
    served.seed(&secret, 3).await;
    assert_eq!(served.list(&secret, "").await.len(), 3);
    assert!(served.list(&other, "").await.is_empty());
}
