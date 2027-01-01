use gitquarry_core::storage::merge_requests::*;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::{backend, cipher};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn sample(number: u64) -> MergeRequestMeta {
    MergeRequestMeta {
        number,
        title: "Add widget".to_string(),
        description: "does a thing".to_string(),
        source_repo: Uid::from("team/proj".to_string()),
        source_branch: "feature".to_string(),
        target_branch: "main".to_string(),
        status: MrStatus::Open,
        author: "alice".to_string(),
        author_uid: None,
        created_at: "2024-01-01T00:00:00Z".to_string(),
        updated_at: "2024-01-01T00:00:00Z".to_string(),
        merged_at: None,
        merged_by: None,
        merge_commit_sha: None,
        is_draft: false,
        labels: Vec::new(),
        assignees: Vec::new(),
        requested_reviewers: Vec::new(),
        milestone: None,
    }
}

#[tokio::test]
async fn next_mr_number_starts_at_one_and_increments() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    assert_eq!(next_mr_number(backend.as_ref(), &cipher, &uid).await.unwrap(), 1);
    assert_eq!(next_mr_number(backend.as_ref(), &cipher, &uid).await.unwrap(), 2);
    assert_eq!(next_mr_number(backend.as_ref(), &cipher, &uid).await.unwrap(), 3);
}

#[tokio::test]
async fn next_mr_number_is_scoped_per_repo_uid() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let a = Uid::from("team/a".to_string());
    let b = Uid::from("team/b".to_string());

    assert_eq!(next_mr_number(backend.as_ref(), &cipher, &a).await.unwrap(), 1);
    assert_eq!(next_mr_number(backend.as_ref(), &cipher, &a).await.unwrap(), 2);
    // A different repo's counter starts fresh, unaffected by `a`'s.
    assert_eq!(next_mr_number(backend.as_ref(), &cipher, &b).await.unwrap(), 1);
}

#[tokio::test]
async fn put_then_get_roundtrips_and_conflicts_on_a_stale_etag() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());
    let mr = sample(1);

    assert_eq!(
        put_merge_request(backend.as_ref(), &cipher, &uid, &mr, None)
            .await
            .unwrap(),
        Cas::Ok
    );
    let (fetched, etag) = get_merge_request(backend.as_ref(), &cipher, &uid, 1).await.unwrap();
    assert_eq!(fetched.unwrap().title, "Add widget");
    assert!(etag.is_some());

    // Re-creating without the fresh etag must not silently overwrite.
    assert_eq!(
        put_merge_request(backend.as_ref(), &cipher, &uid, &mr, None)
            .await
            .unwrap(),
        Cas::Conflict
    );
}

#[tokio::test]
async fn get_is_none_for_a_never_created_number() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());
    assert!(
        get_merge_request(backend.as_ref(), &cipher, &uid, 99)
            .await
            .unwrap()
            .0
            .is_none()
    );
}

#[tokio::test]
async fn list_merge_requests_excludes_the_counter_and_sorts_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    for number in [1, 2, 3] {
        let n = next_mr_number(backend.as_ref(), &cipher, &uid).await.unwrap();
        assert_eq!(n, number);
        let _ = put_merge_request(backend.as_ref(), &cipher, &uid, &sample(number), None)
            .await
            .unwrap();
    }

    let mrs = list_merge_requests(&backend, &cipher, &uid).await.unwrap();
    assert_eq!(mrs.iter().map(|mr| mr.number).collect::<Vec<_>>(), vec![3, 2, 1]);
}

/// Left out, a damaged MR looked like one that never existed (#854).
#[tokio::test]
async fn an_unreadable_merge_request_fails_the_listing() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());
    for number in [1, 2] {
        let _ = put_merge_request(backend.as_ref(), &cipher, &uid, &sample(number), None)
            .await
            .unwrap();
    }
    let key = "repos/team/proj/merges/2.json";
    let (_sealed, etag) = backend.get(key).await.unwrap();
    let _ = backend
        .put_cas(key, b"not sealed".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let error = list_merge_requests(&backend, &cipher, &uid).await.unwrap_err();

    assert!(error.to_string().contains("merge request 2"), "{error:#}");
}

/// What mirrors and events act on: an MR left out would be taken for one
/// that never existed.
#[tokio::test]
async fn the_listing_writes_rely_on_fails_on_an_mr_that_cannot_be_parsed() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());
    let _ = put_merge_request(backend.as_ref(), &cipher, &uid, &sample(1), None)
        .await
        .unwrap();
    let _ = merges_collection(&uid)
        .put(
            backend.as_ref(),
            &cipher,
            "2",
            &serde_json::json!({ "number": 2, "status": "Archived" }),
            None,
        )
        .await
        .unwrap();

    let error = list_merge_requests(&backend, &cipher, &uid).await.unwrap_err();

    assert!(error.to_string().contains("merge request 2"), "{error:#}");
}

/// Comments and reviews live under `merges/<n>/`, inside the collection the
/// MRs themselves are listed from.
#[tokio::test]
async fn an_mrs_comments_and_reviews_are_never_listed_as_mrs() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    let n = next_mr_number(backend.as_ref(), &cipher, &uid).await.unwrap();
    let _ = put_merge_request(backend.as_ref(), &cipher, &uid, &sample(n), None)
        .await
        .unwrap();
    let comment = MrComment {
        author: "alice".to_string(),
        body: "lgtm".to_string(),
        created_at: "2024-01-01T00:00:00Z".to_string(),
        ..Default::default()
    };
    add_mr_comment(backend.as_ref(), &cipher, &uid, n, &comment)
        .await
        .unwrap();
    let review = MrReview {
        author: "bob".to_string(),
        verdict: ReviewVerdict::Approved,
        created_at: "2024-01-01T00:00:00Z".to_string(),
        ..Default::default()
    };
    add_mr_review(backend.as_ref(), &cipher, &uid, n, &review)
        .await
        .unwrap();

    let mrs = list_merge_requests(&backend, &cipher, &uid).await.unwrap();
    assert_eq!(mrs.iter().map(|mr| mr.number).collect::<Vec<_>>(), vec![n]);
}

#[tokio::test]
async fn comments_list_empty_before_any_are_added() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());
    assert_eq!(list_mr_comments(&backend, &cipher, &uid, 1).await.unwrap(), Vec::new());
}

#[tokio::test]
async fn comments_roundtrip_in_chronological_order() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    for (author, body) in [("alice", "first"), ("bob", "second"), ("alice", "third")] {
        let comment = MrComment {
            author: author.to_string(),
            body: body.to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            ..Default::default()
        };
        add_mr_comment(backend.as_ref(), &cipher, &uid, 1, &comment)
            .await
            .unwrap();
    }

    let comments = list_mr_comments(&backend, &cipher, &uid, 1).await.unwrap();
    assert_eq!(
        comments.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(),
        vec!["first", "second", "third"]
    );
}

#[tokio::test]
async fn comments_are_scoped_per_mr_number() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    let comment = MrComment {
        author: "alice".to_string(),
        body: "on mr 1".to_string(),
        created_at: "2024-01-01T00:00:00Z".to_string(),
        ..Default::default()
    };
    add_mr_comment(backend.as_ref(), &cipher, &uid, 1, &comment)
        .await
        .unwrap();

    assert_eq!(list_mr_comments(&backend, &cipher, &uid, 1).await.unwrap().len(), 1);
    assert_eq!(list_mr_comments(&backend, &cipher, &uid, 2).await.unwrap().len(), 0);
}

#[tokio::test]
async fn list_with_keys_gives_every_comment_a_distinct_stable_key() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    for body in ["first", "second"] {
        let comment = MrComment {
            author: "alice".to_string(),
            body: body.to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            ..Default::default()
        };
        add_mr_comment(backend.as_ref(), &cipher, &uid, 1, &comment)
            .await
            .unwrap();
    }

    let with_keys = list_mr_comments_with_keys(&backend, &cipher, &uid, 1).await.unwrap();
    assert_eq!(with_keys.len(), 2);
    assert_ne!(with_keys[0].0, with_keys[1].0);
    assert_eq!(with_keys[0].1.body, "first");
    assert_eq!(with_keys[1].1.body, "second");
}

#[tokio::test]
async fn reviews_roundtrip_in_chronological_order_scoped_per_mr() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    for (author, verdict) in [
        ("bob", ReviewVerdict::ChangesRequested),
        ("carol", ReviewVerdict::Approved),
    ] {
        let review = MrReview {
            author: author.to_string(),
            verdict,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            head_sha: Some("b".repeat(40)),
            ..Default::default()
        };
        add_mr_review(backend.as_ref(), &cipher, &uid, 1, &review)
            .await
            .unwrap();
    }

    let reviews = list_mr_reviews(&backend, &cipher, &uid, 1).await.unwrap();
    assert_eq!(
        reviews.iter().map(|r| r.author.as_str()).collect::<Vec<_>>(),
        vec!["bob", "carol"]
    );
    assert_eq!(reviews[0].verdict, ReviewVerdict::ChangesRequested);
    assert_eq!(reviews[1].head_sha, Some("b".repeat(40)));
    assert!(list_mr_reviews(&backend, &cipher, &uid, 2).await.unwrap().is_empty());
}

/// Reviews already in a bucket were written before they recorded a head;
/// they have to keep reading back, as history with no head, not vanish.
#[tokio::test]
async fn a_review_stored_without_a_head_reads_back_with_none() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    let reviews = s3db::Collection::new_owned(format!("repos/{uid}/merges/1/reviews"));
    let legacy = serde_json::json!({
        "author": "bob",
        "verdict": "Approved",
        "body": "lgtm",
        "created_at": "2024-01-01T00:00:00Z",
    });
    gitquarry_core::storage::thread::append_to_thread(&reviews, backend.as_ref(), &cipher, &legacy, "review")
        .await
        .unwrap();

    let listed = list_mr_reviews(&backend, &cipher, &uid, 1).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].author, "bob");
    assert_eq!(listed[0].verdict, ReviewVerdict::Approved);
    assert_eq!(listed[0].head_sha, None);
}

#[tokio::test]
async fn reviews_and_comments_are_separate_threads() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    add_mr_comment(
        backend.as_ref(),
        &cipher,
        &uid,
        1,
        &MrComment {
            author: "alice".to_string(),
            body: "chatter".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    add_mr_review(
        backend.as_ref(),
        &cipher,
        &uid,
        1,
        &MrReview {
            author: "bob".to_string(),
            verdict: ReviewVerdict::Approved,
            body: "lgtm".to_string(),
            created_at: "2024-01-01T00:00:01Z".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(list_mr_comments(&backend, &cipher, &uid, 1).await.unwrap().len(), 1);
    assert_eq!(list_mr_reviews(&backend, &cipher, &uid, 1).await.unwrap().len(), 1);
}

#[tokio::test]
async fn origin_field_roundtrips_and_defaults_to_none() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    let local = MrComment {
        author: "alice".to_string(),
        body: "local".to_string(),
        created_at: "2024-01-01T00:00:00Z".to_string(),
        origin: None,
        ..Default::default()
    };
    let imported = MrComment {
        author: "bob".to_string(),
        body: "from github".to_string(),
        created_at: "2024-01-01T00:00:01Z".to_string(),
        origin: Some("m1".to_string()),
        ..Default::default()
    };
    add_mr_comment(backend.as_ref(), &cipher, &uid, 1, &local)
        .await
        .unwrap();
    add_mr_comment(backend.as_ref(), &cipher, &uid, 1, &imported)
        .await
        .unwrap();

    let comments = list_mr_comments(&backend, &cipher, &uid, 1).await.unwrap();
    assert_eq!(comments.iter().filter(|c| c.origin.is_none()).count(), 1);
    assert_eq!(comments.iter().filter(|c| c.origin.as_deref() == Some("m1")).count(), 1);
}

#[tokio::test]
async fn an_anchor_roundtrips_alongside_plain_thread_comments() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    let plain = MrComment {
        author: "alice".to_string(),
        body: "thread".to_string(),
        ..Default::default()
    };
    let anchored = MrComment {
        author: "bob".to_string(),
        body: "on this line".to_string(),
        anchor: Some(CommentAnchor {
            path: "src/main.rs".to_string(),
            side: DiffSide::Old,
            line: 42,
        }),
        ..Default::default()
    };
    add_mr_comment(backend.as_ref(), &cipher, &uid, 1, &plain)
        .await
        .unwrap();
    add_mr_comment(backend.as_ref(), &cipher, &uid, 1, &anchored)
        .await
        .unwrap();

    let comments = list_mr_comments(&backend, &cipher, &uid, 1).await.unwrap();
    assert!(comments[0].anchor.is_none());
    let anchor = comments[1].anchor.as_ref().unwrap();
    assert_eq!(anchor.path, "src/main.rs");
    assert_eq!(anchor.side, DiffSide::Old);
    assert_eq!(anchor.line, 42);
}

/// A thread entry that no longer opens (corruption, a wrong key, an object
/// moved from elsewhere) is an error, not a shorter list: dropping it would
/// show a review thread with the unreadable review silently missing.
#[tokio::test]
async fn a_review_that_does_not_decrypt_is_an_error_not_a_shorter_list() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());

    let review = MrReview {
        author: "bob".to_string(),
        verdict: ReviewVerdict::Approved,
        created_at: "2024-01-01T00:00:00Z".to_string(),
        ..Default::default()
    };
    add_mr_review(backend.as_ref(), &cipher, &uid, 1, &review)
        .await
        .unwrap();

    let reviews = s3db::Collection::new_owned(format!("repos/{uid}/merges/1/reviews"));
    let key = reviews.key("zzz-corrupt").unwrap();
    let _ = backend
        .put_cas(&key, b"not a sealed object".to_vec(), None)
        .await
        .unwrap();

    assert!(list_mr_reviews(&backend, &cipher, &uid, 1).await.is_err());
}

/// A bucket whose reads take a moment, counting how many are under way.
#[derive(Debug)]
struct Crowded {
    inner: Arc<dyn Backend>,
    now: AtomicUsize,
    most: AtomicUsize,
}

#[async_trait::async_trait]
impl Backend for Crowded {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let read = self.inner.get(key).await;
        self.now.fetch_sub(1, Ordering::SeqCst);
        read
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Anyone who may comment decides how long a thread is, and every read under
/// way holds a connection and its whole object.
#[tokio::test]
async fn a_long_listing_is_read_a_few_objects_at_a_time_and_in_order() {
    const COUNT: u64 = 150;
    const AT_ONCE: usize = 32;
    let dir = tempfile::tempdir().unwrap();
    let plain = backend(dir.path());
    let cipher = cipher();
    let uid = Uid::from("team/proj".to_string());
    for number in 1..=COUNT {
        let _ = put_merge_request(plain.as_ref(), &cipher, &uid, &sample(number), None)
            .await
            .unwrap();
        let comment = MrComment {
            body: number.to_string(),
            ..Default::default()
        };
        add_mr_comment(plain.as_ref(), &cipher, &uid, 1, &comment)
            .await
            .unwrap();
    }
    let crowded = Arc::new(Crowded {
        inner: plain,
        now: AtomicUsize::new(0),
        most: AtomicUsize::new(0),
    });
    let backend = Arc::clone(&crowded) as Arc<dyn Backend>;

    let comments = list_mr_comments(&backend, &cipher, &uid, 1).await.unwrap();
    let bodies: Vec<u64> = comments.iter().map(|c| c.body.parse().unwrap()).collect();
    assert_eq!(bodies, (1..=COUNT).collect::<Vec<_>>());
    let most = crowded.most.swap(0, Ordering::SeqCst);
    assert!((2..=AT_ONCE).contains(&most), "{most} comments read at once");

    let mrs = list_merge_requests(&backend, &cipher, &uid).await.unwrap();
    let numbers: Vec<u64> = mrs.iter().map(|mr| mr.number).collect();
    assert_eq!(numbers, (1..=COUNT).rev().collect::<Vec<_>>());
    let most = crowded.most.load(Ordering::SeqCst);
    assert!((2..=AT_ONCE).contains(&most), "{most} merge requests read at once");
}
