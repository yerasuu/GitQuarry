//! How a question on an issue is stored, and where it is refused.

use crate::common::test_backend_and_cipher;
use gitquarry_config::{DATA_VERSION, QUESTION_READER_FLOOR};
use gitquarry_tracker::storage::issue_questions::{self, IssueQuestion, QuestionKey, QuestionState};
use gitquarry_tracker::storage::issues::{IssueMeta, create_issue, issues_collection, put_issue};
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, Collection};
use s3db_crypto::Cipher;

async fn record_floor(backend: &dyn Backend, cipher: &Cipher, floor: u32) {
    let state = serde_json::json!({ "version": floor, "min_reader": floor });
    let (_, etag) = DATA_VERSION.get::<serde_json::Value>(backend, cipher).await.unwrap();
    let put = DATA_VERSION.put(backend, cipher, &state, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

fn question() -> IssueQuestion {
    IssueQuestion {
        body: "Which one?".to_string(),
        state: QuestionState::Open,
        ..IssueQuestion::default()
    }
}

/// 0.8.0 would leave it without an answer and out of its snapshots.
#[tokio::test]
async fn a_bucket_that_the_previous_release_opens_takes_no_question() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher, repo) = (backend.as_ref(), cipher.as_ref(), Uid::new());

    for floor in [None, Some(QUESTION_READER_FLOOR - 1)] {
        if let Some(floor) = floor {
            record_floor(backend, cipher, floor).await;
        }
        issue_questions::add(backend, cipher, &repo, 1, &question())
            .await
            .expect_err("a floor that lets the previous release in");
        assert_eq!(issue_questions::list_keys(backend, &repo).await.unwrap(), []);
    }

    record_floor(backend, cipher, QUESTION_READER_FLOOR).await;
    let key = issue_questions::add(backend, cipher, &repo, 1, &question())
        .await
        .unwrap();
    let (stored, _) = issue_questions::get(backend, cipher, &repo, &key).await.unwrap();
    assert_eq!(stored, Some(question()));
}

#[test]
fn an_id_that_no_question_gets_makes_no_key() {
    let nanos = "00000000000001798761600000000000";
    assert!(QuestionKey::new(1, &format!("{nanos}-0123abcd")).is_some());
    for id in [
        String::new(),
        "..".to_string(),
        nanos.to_string(),
        format!("{nanos}-0123ABCD"),
        format!("{nanos}-0123abcd/../../issues/1"),
        format!("{nanos}-0123abcd.json"),
        format!("1-{nanos}-0123abcd"),
        format!("+{}-0123abcd", &nanos[1..]),
        format!("{nanos}-0123abc\u{e9}"),
    ] {
        assert!(QuestionKey::new(1, &id).is_none(), "{id:?}");
    }
}

/// Whatever else is under the prefix is no question of any issue.
#[tokio::test]
async fn a_listing_passes_over_names_that_no_question_gets() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher, repo) = (backend.as_ref(), cipher.as_ref(), Uid::new());
    let stray = Collection::new_owned(format!("repos/{repo}/issue-questions")).without_history();
    for name in ["notes", "1-2", "01-00000000000001798761600000000000-0123abcd"] {
        let put = stray.put(backend, cipher, name, &question(), None).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }
    assert_eq!(issue_questions::list_keys(backend, &repo).await.unwrap(), []);
}

/// A state of a release to come reads as unknown and keeps the rest.
#[tokio::test]
async fn a_state_of_a_newer_release_is_read_as_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher, repo) = (backend.as_ref(), cipher.as_ref(), Uid::new());
    let name = "00000000000001798761600000000000-0123abcd";
    let newer = serde_json::json!({ "body": "Which one?", "state": { "type": "postponed", "until": "later" } });
    let questions = Collection::new_owned(format!("repos/{repo}/issue-questions")).without_history();
    let put = questions.put(backend, cipher, &format!("1-{name}"), &newer, None).await;
    assert_eq!(put.unwrap(), Cas::Ok);

    let key = QuestionKey::new(1, name).unwrap();
    let (read, _) = issue_questions::get(backend, cipher, &repo, &key).await.unwrap();
    let read = read.unwrap();
    assert_eq!((read.body.as_str(), read.state), ("Which one?", QuestionState::Unknown));
}

/// The counter is behind, as a restore of an earlier release leaves it, and the
/// issue that was asked on is gone: whoever sees the new one would read what was
/// asked on the other, which may have been confidential.
#[tokio::test]
async fn a_new_issue_does_not_take_the_number_of_a_question() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher, repo) = (backend.as_ref(), cipher.as_ref(), Uid::new());
    record_floor(backend, cipher, QUESTION_READER_FLOOR).await;
    let first = IssueMeta {
        number: 1,
        ..IssueMeta::default()
    };
    assert_eq!(put_issue(backend, cipher, &repo, &first, None).await.unwrap(), Cas::Ok);
    let _ = issue_questions::add(backend, cipher, &repo, 2, &question())
        .await
        .unwrap();
    let counter = issues_collection(&repo)
        .get::<serde_json::Value>(backend, cipher, "_counter")
        .await;
    assert!(counter.unwrap().0.is_none());

    let mut new = IssueMeta::default();
    create_issue(backend, cipher, &repo, &mut new).await.unwrap();
    assert_eq!(new.number, 3);
}
