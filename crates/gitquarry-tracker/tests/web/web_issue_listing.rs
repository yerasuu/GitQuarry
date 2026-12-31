//! What repeated `GET /_internal/issues` and reconciled milestone listings
//! cost in storage reads, and that an answer from memory never hides a write,
//! crosses repos or damages a stored milestone counter.

use crate::common;
use crate::counting;

use common::{test_state, test_target};
use counting::CountingBackend;
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::{issue, milestone};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issues::issues_collection;
use gitquarry_wire::tracker::{IssueSummary, MilestoneSummaryDto, Viewer};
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
            issue::create(&self.state, target, &format!("Issue {n}"), "b", "alice")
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

    /// `(open, closed)` of the repo's only milestone, as the milestone pages
    /// ask for it or, not `reconciled`, as stored.
    async fn milestone_counts(&self, target: &TrackerTarget, reconciled: bool) -> (u32, u32) {
        let extra = if reconciled { "&reconcile=1" } else { "" };
        let resp = reqwest::get(format!("{}/milestones?uid={}{extra}", self.base, target.uid))
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let listed: Vec<MilestoneSummaryDto> = resp.json().await.unwrap();
        assert_eq!(listed.len(), 1);
        (listed[0].open_issues, listed[0].closed_issues)
    }

    /// Files an issue, which gets `number`, and puts it on milestone 1.
    async fn issue_on_milestone(&self, target: &TrackerTarget, number: u64) {
        let uid = &target.uid;
        self.post(
            &format!("issues?uid={uid}"),
            serde_json::json!({ "title": "On it", "body": "", "actor": "alice" }),
        )
        .await;
        self.post(
            &format!("issues/{number}/change?uid={uid}"),
            serde_json::json!({ "actor": "alice", "change": { "op": "set_milestone", "value": 1 } }),
        )
        .await;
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

#[tokio::test]
async fn repeated_milestone_views_read_the_issues_once() {
    const VIEWS: usize = 5;
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    served.seed(&target, ISSUES).await;
    milestone::create(&served.state, &target, "v1", "", "", "")
        .await
        .unwrap();

    let before = served.gets();
    for _ in 0..VIEWS {
        assert_eq!(served.milestone_counts(&target, true).await, (0, 0));
        assert_eq!(served.list(&target, "").await.len(), ISSUES);
    }
    let reads = served.gets() - before;
    assert!(
        reads <= ISSUES + VIEWS,
        "{VIEWS} milestone views over {ISSUES} issues took {reads} reads"
    );
}

#[tokio::test]
async fn milestone_counts_follow_every_write_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    let uid = &target.uid;
    milestone::create(&served.state, &target, "v1", "", "", "")
        .await
        .unwrap();
    assert_eq!(served.milestone_counts(&target, true).await, (0, 0));

    served.issue_on_milestone(&target, 1).await;
    assert_eq!(served.milestone_counts(&target, true).await, (1, 0));
    served.issue_on_milestone(&target, 2).await;
    assert_eq!(served.milestone_counts(&target, true).await, (2, 0));

    let actor = serde_json::json!({ "actor": "alice" });
    served.post(&format!("issues/1/close?uid={uid}"), actor.clone()).await;
    assert_eq!(served.milestone_counts(&target, true).await, (1, 1));
    served.post(&format!("issues/1/reopen?uid={uid}"), actor).await;
    assert_eq!(served.milestone_counts(&target, true).await, (2, 0));

    served
        .post(
            &format!("issues/1/edit?uid={uid}"),
            serde_json::json!({ "actor": "alice", "title": "Off it", "body": "", "labels_csv": "", "assignees_csv": "", "milestone": null }),
        )
        .await;
    assert_eq!(served.milestone_counts(&target, true).await, (1, 0));
    assert_eq!(served.milestone_counts(&target, false).await, (1, 0));
}

/// Closing through the domain leaves the kept listing in place, as a write
/// from another process does, or one still running when the page is viewed.
#[tokio::test]
async fn a_view_from_a_kept_listing_leaves_the_stored_counters_alone() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    milestone::create(&served.state, &target, "v1", "", "", "")
        .await
        .unwrap();
    served.issue_on_milestone(&target, 1).await;
    assert_eq!(served.milestone_counts(&target, true).await, (1, 0));

    let _ = issue::close(&served.state, &target, &Viewer::public(), 1, "alice", Locale::En)
        .await
        .unwrap();
    served.milestone_counts(&target, true).await;
    assert_eq!(served.milestone_counts(&target, false).await, (0, 1));
}

#[tokio::test]
async fn a_listing_can_be_narrowed_by_milestone_text_and_count() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    served.seed(&target, 12).await;
    milestone::create(&served.state, &target, "v1", "", "", "")
        .await
        .unwrap();
    served.issue_on_milestone(&target, 13).await;

    for (narrowed, expected) in [
        ("&milestone=1", vec![13]),
        ("&milestone=2", vec![]),
        ("&q=ON%20IT", vec![13]),
        ("&q=1", vec![13, 12, 11, 10, 1]),
        ("&q=1&limit=2", vec![13, 12]),
        ("&q=&limit=3", vec![13, 12, 11]),
        ("&numbers=1,2,13&q=issue&limit=1", vec![1]),
    ] {
        let mut numbers: Vec<_> = served.list(&target, narrowed).await.iter().map(|i| i.number).collect();
        numbers.sort_unstable_by_key(|n| std::cmp::Reverse(*n));
        assert_eq!(numbers, expected, "{narrowed}");
    }
    for bad in ["&milestone=x", "&limit=-1"] {
        let resp = reqwest::get(format!("{}/issues?uid={}{bad}", served.base, target.uid))
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{bad}");
    }
}

/// Ten suggestions, or a milestone's issues, could each bring a body of 64 KiB
/// that nobody shows (#754).
#[tokio::test]
async fn a_brief_listing_leaves_the_bodies_out() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    served.seed(&target, 3).await;

    for narrowed in ["&q=issue&limit=2", "&numbers=1,2"] {
        let full = served.list(&target, narrowed).await;
        let brief = served.list(&target, &format!("{narrowed}&brief=1")).await;
        assert!(full.iter().all(|issue| issue.body == "b"), "{narrowed}");
        assert_eq!(brief.len(), 2, "{narrowed}");
        for (full, brief) in full.iter().zip(&brief) {
            assert_eq!(brief.body, "", "{narrowed}");
            assert_eq!((brief.number, &brief.title), (full.number, &full.title));
        }
    }
}

/// Gives stored issue `number` a status no version writes: it still
/// decrypts, but can't be parsed.
async fn damage_issue(state: &TrackerState, target: &TrackerTarget, number: u64) {
    let (collection, name) = (issues_collection(&target.uid), number.to_string());
    let (record, etag) = collection
        .get::<serde_json::Value>(state.backend.as_ref(), &state.cipher, &name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record["status"] = "Archived".into();
    let _ = collection
        .put(state.backend.as_ref(), &state.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();
}

/// Counting only the issues that can be read would replace a right counter
/// with a wrong one (#918).
#[tokio::test]
async fn milestone_counters_are_not_recomputed_around_a_damaged_issue() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let target = test_target();
    milestone::create(&served.state, &target, "v1", "", "", "")
        .await
        .unwrap();
    served.issue_on_milestone(&target, 1).await;
    served.issue_on_milestone(&target, 2).await;
    damage_issue(&served.state, &target, 2).await;

    let listed = served.list(&target, "").await;
    assert_eq!(listed.iter().map(|i| i.number).collect::<Vec<_>>(), [1]);
    assert_eq!(served.milestone_counts(&target, true).await, (2, 0));
    assert_eq!(served.milestone_counts(&target, false).await, (2, 0), "stored");
}

/// Each of these decides a write on what the issues hold: a state or a
/// priority to delete, a counter to store, how many issues are pinned.
#[tokio::test]
async fn what_writes_rely_on_still_fails_on_a_damaged_issue() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::over(dir.path()).await;
    let (state, target) = (&served.state, test_target());
    served.seed(&target, 2).await;
    let on = milestone::create(state, &target, "v1", "", "", "").await.unwrap();
    damage_issue(state, &target, 2).await;

    assert!(issue::state_ids_in_use(state, &target).await.is_err());
    assert!(issue::field_ids_in_use(state, &target).await.is_err());
    assert!(milestone::recount(state, &target, on.number).await.is_err());
    let pin = issue::FlagChange {
        actor: "alice",
        is_moderator: true,
        flag: issue::IssueFlag::Pinned,
        enabled: true,
        expected_version: None,
    };
    assert!(
        issue::set_flag(state, &target, &Viewer::public(), 1, pin, Locale::En)
            .await
            .is_err()
    );
}
