//! How time logged on an issue, and what it was expected to take, are stored and
//! where they are refused.

use crate::common::test_backend_and_cipher;
use gitquarry_config::{DATA_VERSION, TIME_READER_FLOOR};
use gitquarry_tracker::storage::issue_time::{self, TimeEntry, TimeSpent};
use gitquarry_tracker::storage::issues::{IssueMeta, create_issue, get_issue_unfiltered, put_issue};
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, Collection};
use s3db_crypto::Cipher;
use std::collections::BTreeSet;

async fn record_floor(backend: &dyn Backend, cipher: &Cipher, floor: u32) {
    let state = serde_json::json!({ "version": floor, "min_reader": floor });
    let (_, etag) = DATA_VERSION.get::<serde_json::Value>(backend, cipher).await.unwrap();
    let put = DATA_VERSION.put(backend, cipher, &state, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

fn entry(minutes: u32) -> TimeEntry {
    TimeEntry {
        minutes,
        day: "2026-12-30".to_string(),
        ..TimeEntry::default()
    }
}

fn estimated(number: u64) -> IssueMeta {
    IssueMeta {
        number,
        time_estimate: Some(60),
        ..IssueMeta::default()
    }
}

/// 0.8.0 would leave the entry out of its snapshots and drop the estimate.
#[tokio::test]
async fn a_bucket_that_the_previous_release_opens_takes_no_time() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher, repo) = (backend.as_ref(), cipher.as_ref(), Uid::new());

    for floor in [None, Some(TIME_READER_FLOOR - 1)] {
        if let Some(floor) = floor {
            record_floor(backend, cipher, floor).await;
        }
        issue_time::add(backend, cipher, &repo, 1, &entry(5))
            .await
            .expect_err("an entry");
        put_issue(backend, cipher, &repo, &estimated(1), None)
            .await
            .expect_err("an estimate");
        assert_eq!(issue_time::list_keys(backend, &repo).await.unwrap(), []);
        let (issue, _) = get_issue_unfiltered(backend, cipher, &repo, 1).await.unwrap();
        assert!(issue.is_none());
    }

    record_floor(backend, cipher, TIME_READER_FLOOR).await;
    let key = issue_time::add(backend, cipher, &repo, 1, &entry(5)).await.unwrap();
    let (stored, _) = issue_time::get(backend, cipher, &repo, &key).await.unwrap();
    assert_eq!(stored, Some(entry(5)));
    let put = put_issue(backend, cipher, &repo, &estimated(1), None).await;
    assert_eq!(put.unwrap(), Cas::Ok);
    let (issue, _) = get_issue_unfiltered(backend, cipher, &repo, 1).await.unwrap();
    assert_eq!(issue.unwrap().time_estimate, Some(60));
}

/// Neither a deleted entry nor a stray object counts, and a repeated number doesn't
/// count twice.
#[tokio::test]
async fn what_is_spent_adds_up_the_entries_that_are_there() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher, repo) = (backend.as_ref(), cipher.as_ref(), Uid::new());
    record_floor(backend, cipher, TIME_READER_FLOOR).await;
    for (issue, minutes) in [(1, 5), (1, 7), (11, 100), (2, 1)] {
        issue_time::add(backend, cipher, &repo, issue, &entry(minutes))
            .await
            .unwrap();
    }
    let deleted = issue_time::add(backend, cipher, &repo, 1, &entry(1000)).await.unwrap();
    issue_time::delete(backend, cipher, &repo, &deleted).await.unwrap();
    let stored = Collection::new_owned(format!("repos/{repo}/issue-time")).without_history();
    for name in ["1-2", "notes", "01-00000000000001798761600000000000-0123abcd"] {
        let put = stored.put(backend, cipher, name, &entry(1000), None).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }
    let damaged = "2-00000000000001798761600000000000-0123abcd";
    let put = stored.put(backend, cipher, damaged, &"not an entry", None).await;
    assert_eq!(put.unwrap(), Cas::Ok);

    let spent = issue_time::spent(backend, cipher, &repo, &BTreeSet::from([1, 2, 3]))
        .await
        .unwrap();
    let total = |minutes, unreadable| TimeSpent { minutes, unreadable };
    assert_eq!(spent.len(), 3);
    assert_eq!(
        (spent[&1], spent[&2], spent[&3]),
        (total(12, 0), total(1, 1), total(0, 0))
    );
}

/// The counter is behind, as a restore of an earlier release leaves it: whoever sees
/// the new issue would be told what was logged on one that is gone.
#[tokio::test]
async fn a_new_issue_does_not_take_the_number_of_a_time_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher, repo) = (backend.as_ref(), cipher.as_ref(), Uid::new());
    record_floor(backend, cipher, TIME_READER_FLOOR).await;
    let first = IssueMeta {
        number: 1,
        ..IssueMeta::default()
    };
    assert_eq!(put_issue(backend, cipher, &repo, &first, None).await.unwrap(), Cas::Ok);
    issue_time::add(backend, cipher, &repo, 2, &entry(5)).await.unwrap();

    let mut new = IssueMeta::default();
    create_issue(backend, cipher, &repo, &mut new).await.unwrap();
    assert_eq!(new.number, 3);
}
