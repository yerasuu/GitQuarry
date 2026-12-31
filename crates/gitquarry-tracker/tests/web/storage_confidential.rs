//! Who a confidential issue is there for, and what it is stored as.

use crate::common::test_backend_and_cipher;
use gitquarry_config::{CONFIDENTIAL_READER_FLOOR, DATA_VERSION};
use gitquarry_tracker::storage::issues::{
    IssueMeta, get_issue, get_issue_unfiltered, get_readable_issues, issues_collection, put_issue,
};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;
use s3db::{Backend, Cas};
use s3db_crypto::Cipher;

/// The data revision of 0.8.0, which refuses to open a bucket with a higher
/// reader floor.
const PREVIOUS_RELEASE: u32 = 4;

fn issue(number: u64, confidential: bool, readers: &[&Uid]) -> IssueMeta {
    IssueMeta {
        number,
        title: "Token leak".to_string(),
        author: "alice".to_string(),
        assignees: vec!["bob".to_string()],
        confidential,
        readers: readers.iter().copied().cloned().collect(),
        ..IssueMeta::default()
    }
}

async fn record_floor(backend: &dyn Backend, cipher: &Cipher, floor: u32) {
    let state = serde_json::json!({ "version": floor, "min_reader": floor });
    let (_, etag) = DATA_VERSION.get::<serde_json::Value>(backend, cipher).await.unwrap();
    let put = DATA_VERSION.put(backend, cipher, &state, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

async fn store(backend: &dyn Backend, cipher: &Cipher, repo: &Uid, issue: &IssueMeta) {
    if issue.confidential {
        record_floor(backend, cipher, CONFIDENTIAL_READER_FLOOR).await;
    }
    assert_eq!(put_issue(backend, cipher, repo, issue, None).await.unwrap(), Cas::Ok);
}

#[tokio::test]
async fn a_confidential_issue_is_there_only_for_developers_and_its_readers() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher) = (backend.as_ref(), cipher.as_ref());
    let [repo, author, assignee, other] = [(); 4].map(|()| Uid::new());
    store(backend, cipher, &repo, &issue(1, true, &[&author, &assignee])).await;

    for (who, viewer, sees) in [
        ("developer", Viewer::account(other.clone(), true), true),
        ("author", Viewer::account(author, false), true),
        ("assignee", Viewer::account(assignee, false), true),
        ("another account", Viewer::account(other, false), false),
        ("nobody", Viewer::public(), false),
    ] {
        let (found, etag) = get_issue(backend, cipher, &repo, &viewer, 1).await.unwrap();
        assert_eq!((found.is_some(), etag.is_some()), (sees, sees), "{who}");
        let listed = get_readable_issues(backend, cipher, &repo, &viewer, &[1])
            .await
            .unwrap();
        assert_eq!(listed.issues.len(), usize::from(sees), "{who}");
    }
}

/// `author` and `assignees` still say the name, whoever has it now.
#[tokio::test]
async fn an_account_that_takes_the_name_of_a_reader_sees_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher) = (backend.as_ref(), cipher.as_ref());
    let [repo, first_alice, second_alice] = [(); 3].map(|()| Uid::new());
    store(backend, cipher, &repo, &issue(1, true, &[&first_alice])).await;
    // Marked once the first account was already gone.
    store(backend, cipher, &repo, &issue(2, true, &[])).await;

    let viewer = Viewer::account(second_alice, false);
    for number in [1, 2] {
        let (found, _) = get_issue(backend, cipher, &repo, &viewer, number).await.unwrap();
        assert!(found.is_none(), "#{number}");
    }
}

#[tokio::test]
async fn readers_restrict_nothing_on_a_public_issue() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher) = (backend.as_ref(), cipher.as_ref());
    let [repo, reader] = [(); 2].map(|()| Uid::new());
    store(backend, cipher, &repo, &issue(1, false, &[&reader])).await;

    let (found, _) = get_issue(backend, cipher, &repo, &Viewer::public(), 1).await.unwrap();
    assert!(found.is_some());
}

/// An issue stored before 0.9.0 reads as public and is written back without
/// the keys.
#[tokio::test]
async fn an_issue_without_the_mark_is_public_and_is_written_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher) = (backend.as_ref(), cipher.as_ref());
    let repo = Uid::new();
    let old = serde_json::json!({ "number": 1, "title": "old issue", "status": "Open", "author": "alice" });
    let _ = issues_collection(&repo)
        .put(backend, cipher, "1", &old, None)
        .await
        .unwrap();

    let (found, etag) = get_issue(backend, cipher, &repo, &Viewer::public(), 1).await.unwrap();
    let written = put_issue(backend, cipher, &repo, &found.unwrap(), etag.as_deref()).await;
    assert_eq!(written.unwrap(), Cas::Ok);

    let (raw, _) = issues_collection(&repo)
        .get::<serde_json::Value>(backend, cipher, "1")
        .await
        .unwrap();
    let raw = raw.unwrap();
    assert!(raw.get("confidential").is_none(), "{raw}");
    assert!(raw.get("readers").is_none(), "{raw}");
}

#[tokio::test]
async fn the_mark_and_its_readers_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher) = (backend.as_ref(), cipher.as_ref());
    let [repo, author, assignee] = [(); 3].map(|()| Uid::new());
    store(backend, cipher, &repo, &issue(1, true, &[&author, &assignee])).await;

    let (read, _) = get_issue_unfiltered(backend, cipher, &repo, 1).await.unwrap();
    let read = read.unwrap();
    assert!(read.confidential);
    assert_eq!(read.readers, [author, assignee]);
}

/// 0.8.0 would show it to anyone, so it never lands where that release starts.
#[tokio::test]
async fn a_bucket_that_the_previous_release_opens_takes_no_confidential_issue() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (backend, cipher) = (backend.as_ref(), cipher.as_ref());
    let repo = Uid::new();
    let marked = issue(1, true, &[]);

    put_issue(backend, cipher, &repo, &marked, None)
        .await
        .expect_err("a bucket without a floor");
    record_floor(backend, cipher, PREVIOUS_RELEASE).await;
    put_issue(backend, cipher, &repo, &marked, None)
        .await
        .expect_err("the floor of the previous release");
    let (found, _) = get_issue_unfiltered(backend, cipher, &repo, 1).await.unwrap();
    assert!(found.is_none());

    store(backend, cipher, &repo, &issue(1, false, &[])).await;
    let (_, etag) = get_issue_unfiltered(backend, cipher, &repo, 1).await.unwrap();
    put_issue(backend, cipher, &repo, &marked, etag.as_deref())
        .await
        .expect_err("marking a public one");

    record_floor(backend, cipher, PREVIOUS_RELEASE + 1).await;
    let marking = put_issue(backend, cipher, &repo, &marked, etag.as_deref()).await;
    assert_eq!(marking.unwrap(), Cas::Ok);
}
