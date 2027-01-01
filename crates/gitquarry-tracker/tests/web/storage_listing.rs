//! Listings read one object per name with a bounded number of reads in
//! flight, and still come back in their documented order.

use crate::counting;

use counting::CountingBackend;
use gitquarry_tracker::storage::issues::{
    IssueComment, IssueMeta, add_issue_comment, get_issues_unfiltered, list_issue_comments, list_issues_unfiltered,
    put_issue,
};
use gitquarry_tracker::storage::milestones::{MilestoneMeta, list_milestones, put_milestone};
use gitquarry_wire::Uid;
use s3db::Backend;
use std::sync::Arc;

/// Past the listing's concurrency bound, so a read order that follows
/// completion rather than the listing would show.
const MANY: u64 = 90;

/// The bound `storage` documents for one listing.
const READ_CONCURRENCY: usize = 32;

fn counted(root: &std::path::Path) -> (Arc<CountingBackend>, Arc<dyn Backend>, Arc<s3db_crypto::Cipher>) {
    let backend = s3db::LocalBackend::new(&s3db::LocalParams::new(root.to_string_lossy(), s3db::LocalEngine::Redb));
    let cipher = Arc::new(s3db_crypto::Cipher::derive("test passphrase", &[13u8; s3db_crypto::SALT_LEN]).unwrap());
    let counting = CountingBackend::wrap(Arc::new(backend));
    let backend: Arc<dyn Backend> = Arc::clone(&counting) as Arc<dyn Backend>;
    (counting, backend, cipher)
}

#[tokio::test]
async fn list_issues_bounds_reads_in_flight_and_sorts_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let (counting, backend, cipher) = counted(dir.path());
    let uid = Uid::new();
    for number in 1..=MANY {
        let issue = IssueMeta {
            number,
            title: format!("issue {number}"),
            ..IssueMeta::default()
        };
        let _ = put_issue(backend.as_ref(), &cipher, &uid, &issue, None).await.unwrap();
    }

    let issues = list_issues_unfiltered(&backend, &cipher, &uid).await.unwrap();

    assert_eq!(
        issues.iter().map(|issue| issue.number).collect::<Vec<_>>(),
        (1..=MANY).rev().collect::<Vec<_>>()
    );
    assert!(
        counting.counts().max_in_flight <= READ_CONCURRENCY,
        "{}",
        counting.counts().max_in_flight
    );
    assert!(counting.counts().max_in_flight > 1, "reads ran one at a time");
}

#[tokio::test]
async fn list_issue_comments_bounds_reads_in_flight_and_keeps_thread_order() {
    let dir = tempfile::tempdir().unwrap();
    let (counting, backend, cipher) = counted(dir.path());
    let uid = Uid::new();
    for i in 0..MANY {
        let comment = IssueComment {
            author: "alice".to_string(),
            author_uid: None,
            body: format!("comment {i}"),
            created_at: String::new(),
            unsettled: false,
        };
        add_issue_comment(backend.as_ref(), &cipher, &uid, 1, &comment)
            .await
            .unwrap();
    }

    let comments = list_issue_comments(&backend, &cipher, &uid, 1).await.unwrap();

    assert_eq!(
        comments.iter().map(|(_, c)| c.body.clone()).collect::<Vec<_>>(),
        (0..MANY).map(|i| format!("comment {i}")).collect::<Vec<_>>()
    );
    assert!(
        counting.counts().max_in_flight <= READ_CONCURRENCY,
        "{}",
        counting.counts().max_in_flight
    );
}

#[tokio::test]
async fn get_issues_reads_only_the_numbers_asked_for_in_their_order() {
    let dir = tempfile::tempdir().unwrap();
    let (counting, backend, cipher) = counted(dir.path());
    let uid = Uid::new();
    for number in 1..=MANY {
        let issue = IssueMeta {
            number,
            ..IssueMeta::default()
        };
        let _ = put_issue(backend.as_ref(), &cipher, &uid, &issue, None).await.unwrap();
    }
    let before = counting.counts().gets;

    let issues = get_issues_unfiltered(backend.as_ref(), &cipher, &uid, &[7, 3, 999, 12])
        .await
        .unwrap();

    assert_eq!(
        issues.iter().map(|issue| issue.number).collect::<Vec<_>>(),
        vec![7, 3, 12]
    );
    assert_eq!(counting.counts().gets - before, 4);
}

/// Overwrites `key` with bytes no cipher opens.
async fn damage(backend: &dyn Backend, key: &str) {
    let (_sealed, etag) = backend.get(key).await.unwrap();
    assert!(etag.is_some(), "nothing at {key}");
    let _ = backend
        .put_cas(key, b"not sealed".to_vec(), etag.as_deref())
        .await
        .unwrap();
}

/// Left out, a damaged issue or milestone looked like one that never existed
/// (#854).
#[tokio::test]
async fn an_unreadable_record_fails_its_listing() {
    let dir = tempfile::tempdir().unwrap();
    let (_counting, backend, cipher) = counted(dir.path());
    let uid = Uid::new();
    for number in [1, 2] {
        let issue = IssueMeta {
            number,
            ..IssueMeta::default()
        };
        let _ = put_issue(backend.as_ref(), &cipher, &uid, &issue, None).await.unwrap();
        let milestone = MilestoneMeta {
            number,
            ..MilestoneMeta::default()
        };
        let _ = put_milestone(backend.as_ref(), &cipher, &uid, &milestone, None)
            .await
            .unwrap();
    }
    damage(backend.as_ref(), &format!("repos/{uid}/issues/2.json")).await;
    damage(backend.as_ref(), &format!("repos/{uid}/milestones/1.json")).await;

    let issues = list_issues_unfiltered(&backend, &cipher, &uid).await.unwrap_err();
    let milestones = list_milestones(&backend, &cipher, &uid).await.unwrap_err();

    assert!(issues.to_string().contains("issue 2"), "{issues:#}");
    assert!(milestones.to_string().contains("milestone 1"), "{milestones:#}");
}
