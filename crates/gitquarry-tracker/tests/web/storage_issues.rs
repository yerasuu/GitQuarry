use gitquarry_tracker::storage::issues::*;
use gitquarry_wire::Uid;
use s3db::LocalBackend;
use s3db::{Backend, Cas};
use s3db::{LocalEngine, LocalParams};
use s3db_crypto::{Cipher, SALT_LEN};
use std::sync::Arc;

fn test_backend_and_cipher(root: &std::path::Path) -> (LocalBackend, Cipher) {
    let backend = LocalBackend::new(&LocalParams::new(root.to_string_lossy(), LocalEngine::Redb));
    let cipher = Cipher::derive("test passphrase", &[7u8; SALT_LEN]).unwrap();
    (backend, cipher)
}

fn sample(number: u64) -> IssueMeta {
    IssueMeta {
        number,
        title: "Something is broken".to_string(),
        body: "steps to reproduce".to_string(),
        state: String::new(),
        status: IssueStatus::Open,
        author: "alice".to_string(),
        author_uid: None,
        assignee_uids: Default::default(),
        assignees: Vec::new(),
        labels: Vec::new(),
        milestone: None,
        parent: None,
        blocks: Vec::new(),
        blocked_by: Vec::new(),
        estimate: None,
        time_estimate: None,
        priority: None,
        kind: None,
        created_at: "2024-01-01T00:00:00Z".to_string(),
        updated_at: "2024-01-01T00:00:00Z".to_string(),
        closed_by: None,
        closed_at: None,
        close_reason: None,
        locked: false,
        pinned: false,
        confidential: false,
        readers: Vec::new(),
    }
}

#[tokio::test]
async fn next_issue_number_starts_at_one_and_increments() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();

    assert_eq!(next_issue_number(&backend, &cipher, &uid).await.unwrap(), 1);
    assert_eq!(next_issue_number(&backend, &cipher, &uid).await.unwrap(), 2);
    assert_eq!(next_issue_number(&backend, &cipher, &uid).await.unwrap(), 3);
}

#[tokio::test]
async fn next_issue_number_is_scoped_per_repo_uid() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let a = Uid::new();
    let b = Uid::new();

    assert_eq!(next_issue_number(&backend, &cipher, &a).await.unwrap(), 1);
    assert_eq!(next_issue_number(&backend, &cipher, &a).await.unwrap(), 2);
    assert_eq!(next_issue_number(&backend, &cipher, &b).await.unwrap(), 1);
}

#[tokio::test]
async fn put_then_get_roundtrips_and_conflicts_on_a_stale_etag() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();
    let issue = sample(1);

    assert_eq!(put_issue(&backend, &cipher, &uid, &issue, None).await.unwrap(), Cas::Ok);
    let (fetched, etag) = get_issue_unfiltered(&backend, &cipher, &uid, 1).await.unwrap();
    assert_eq!(fetched.unwrap().title, "Something is broken");
    assert!(etag.is_some());

    assert_eq!(
        put_issue(&backend, &cipher, &uid, &issue, None).await.unwrap(),
        Cas::Conflict
    );
}

#[tokio::test]
async fn get_is_none_for_a_never_created_number() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();
    assert!(
        get_issue_unfiltered(&backend, &cipher, &uid, 99)
            .await
            .unwrap()
            .0
            .is_none()
    );
}

#[tokio::test]
async fn list_issues_excludes_the_counter_and_sorts_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let backend: Arc<dyn Backend> = Arc::new(backend);
    let cipher = Arc::new(cipher);
    let uid = Uid::new();

    for number in [1, 2, 3] {
        let n = next_issue_number(backend.as_ref(), &cipher, &uid).await.unwrap();
        assert_eq!(n, number);
        let _ = put_issue(backend.as_ref(), &cipher, &uid, &sample(number), None)
            .await
            .unwrap();
    }

    let issues = list_issues_unfiltered(&backend, &cipher, &uid).await.unwrap();
    assert_eq!(
        issues.iter().map(|issue| issue.number).collect::<Vec<_>>(),
        vec![3, 2, 1]
    );
}

#[tokio::test]
async fn list_issues_skips_the_comment_threads_nested_under_each_issue() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let backend: Arc<dyn Backend> = Arc::new(backend);
    let cipher = Arc::new(cipher);
    let uid = Uid::new();

    let _ = put_issue(backend.as_ref(), &cipher, &uid, &sample(1), None)
        .await
        .unwrap();
    let comment = IssueComment {
        author: "bob".to_string(),
        author_uid: None,
        body: "a comment, not an issue".to_string(),
        created_at: "2024-01-01T00:00:00Z".to_string(),
        unsettled: false,
    };
    add_issue_comment(backend.as_ref(), &cipher, &uid, 1, &comment)
        .await
        .unwrap();

    let issues = list_issues_unfiltered(&backend, &cipher, &uid).await.unwrap();
    assert_eq!(issues.iter().map(|issue| issue.number).collect::<Vec<_>>(), vec![1]);
}

#[tokio::test]
async fn comments_list_empty_before_any_are_added() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let backend: Arc<dyn Backend> = Arc::new(backend);
    let cipher = Arc::new(cipher);
    let uid = Uid::new();
    assert_eq!(
        list_issue_comments(&backend, &cipher, &uid, 1).await.unwrap(),
        Vec::new()
    );
}

#[tokio::test]
async fn comments_roundtrip_in_chronological_order() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let backend: Arc<dyn Backend> = Arc::new(backend);
    let cipher = Arc::new(cipher);
    let uid = Uid::new();

    for (author, body) in [("alice", "first"), ("bob", "second"), ("alice", "third")] {
        let comment = IssueComment {
            author: author.to_string(),
            author_uid: None,
            body: body.to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            unsettled: false,
        };
        add_issue_comment(backend.as_ref(), &cipher, &uid, 1, &comment)
            .await
            .unwrap();
    }

    let comments = list_issue_comments(&backend, &cipher, &uid, 1).await.unwrap();
    assert_eq!(
        comments.iter().map(|(_id, c)| c.body.as_str()).collect::<Vec<_>>(),
        vec!["first", "second", "third"]
    );
}

#[tokio::test]
async fn comments_are_scoped_per_issue_number() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let backend: Arc<dyn Backend> = Arc::new(backend);
    let cipher = Arc::new(cipher);
    let uid = Uid::new();

    let comment = IssueComment {
        author: "alice".to_string(),
        author_uid: None,
        body: "on issue 1".to_string(),
        created_at: "2024-01-01T00:00:00Z".to_string(),
        unsettled: false,
    };
    add_issue_comment(backend.as_ref(), &cipher, &uid, 1, &comment)
        .await
        .unwrap();

    assert_eq!(list_issue_comments(&backend, &cipher, &uid, 1).await.unwrap().len(), 1);
    assert_eq!(list_issue_comments(&backend, &cipher, &uid, 2).await.unwrap().len(), 0);
}

fn in_progress() -> gitquarry_wire::tracker::WorkflowState {
    gitquarry_wire::tracker::WorkflowState {
        id: "in-progress".to_string(),
        name: "In progress".to_string(),
        terminal: false,
    }
}

/// The exact shape every issue had before workflow states: `status` as a
/// bare enum variant name, no `state` key.
#[tokio::test]
async fn an_issue_stored_before_workflow_states_reads_back_in_the_default_pair() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();
    for (number, status) in [(1, "Open"), (2, "Closed")] {
        let old = serde_json::json!({
            "number": number,
            "title": "old issue",
            "body": "",
            "status": status,
            "author": "alice",
            "assignees": [],
            "labels": [],
            "milestone": null,
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:00Z",
        });
        let _ = issues_collection(&uid)
            .put(&backend, &cipher, &number.to_string(), &old, None)
            .await
            .unwrap();
    }
    let defaults = gitquarry_wire::tracker::default_workflow_states();

    let (open, _) = get_issue_unfiltered(&backend, &cipher, &uid, 1).await.unwrap();
    let open = open.unwrap();
    assert_eq!(open.state_id(), "open");
    assert!(open.is_open(&defaults));

    let (closed, _) = get_issue_unfiltered(&backend, &cipher, &uid, 2).await.unwrap();
    let closed = closed.unwrap();
    assert_eq!(closed.state_id(), "closed");
    assert!(!closed.is_open(&defaults));
}

/// A release without workflow states only reads `status`: it has to keep
/// saying `Closed` for an issue in any terminal state.
#[tokio::test]
async fn setting_a_state_keeps_the_status_an_older_release_reads_in_step() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();
    let wont_fix = gitquarry_wire::tracker::WorkflowState {
        id: "wont-fix".to_string(),
        name: "Won't fix".to_string(),
        terminal: true,
    };
    let mut issue = sample(1);
    issue.set_state(&wont_fix);
    let _ = put_issue(&backend, &cipher, &uid, &issue, None).await.unwrap();

    let (raw, _) = issues_collection(&uid)
        .get::<serde_json::Value>(&backend, &cipher, "1")
        .await
        .unwrap();
    let raw = raw.unwrap();
    assert_eq!(raw["state"], "wont-fix");
    assert_eq!(raw["status"], "Closed");

    issue.set_state(&in_progress());
    assert_eq!(issue.status, IssueStatus::Open);
}

#[test]
fn an_issue_in_a_state_the_repo_no_longer_has_counts_as_open() {
    let mut issue = sample(1);
    issue.set_state(&in_progress());
    let states = gitquarry_wire::tracker::default_workflow_states();
    assert_eq!(issue.state_id(), "in-progress");
    assert!(issue.is_open(&states));
    assert_eq!(issue.status(&states), IssueStatus::Open);
}

/// An issue stored before priority and kind existed has neither, and one
/// that never set them is written without the keys, so it stays exactly
/// what an older tracker wrote.
#[tokio::test]
async fn an_issue_without_priority_or_kind_loads_and_is_written_without_them() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();
    let old = serde_json::json!({
        "number": 1,
        "title": "old issue",
        "status": "Open",
        "author": "alice",
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": "2024-01-01T00:00:00Z",
    });
    let _ = issues_collection(&uid)
        .put(&backend, &cipher, "1", &old, None)
        .await
        .unwrap();
    let (issue, etag) = get_issue_unfiltered(&backend, &cipher, &uid, 1).await.unwrap();
    let issue = issue.unwrap();
    assert_eq!(issue.priority, None);
    assert_eq!(issue.kind, None);

    let _ = put_issue(&backend, &cipher, &uid, &issue, etag.as_deref())
        .await
        .unwrap();
    let (raw, _) = issues_collection(&uid)
        .get::<serde_json::Value>(&backend, &cipher, "1")
        .await
        .unwrap();
    let raw = raw.unwrap();
    assert!(raw.get("priority").is_none(), "{raw}");
    assert!(raw.get("kind").is_none(), "{raw}");
}

#[tokio::test]
async fn priority_and_kind_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();
    let issue = IssueMeta {
        priority: Some("urgent".to_string()),
        kind: Some("bug".to_string()),
        ..sample(1)
    };
    let _ = put_issue(&backend, &cipher, &uid, &issue, None).await.unwrap();
    let (read, _) = get_issue_unfiltered(&backend, &cipher, &uid, 1).await.unwrap();
    let read = read.unwrap();
    assert_eq!(read.priority.as_deref(), Some("urgent"));
    assert_eq!(read.kind.as_deref(), Some("bug"));
}

/// An issue stored before locking and pinning existed reads as neither, and
/// one that never set them is written back without the keys.
#[tokio::test]
async fn an_issue_without_lock_or_pin_loads_and_is_written_without_them() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();
    let old = serde_json::json!({
        "number": 1,
        "title": "old issue",
        "status": "Open",
        "author": "alice",
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": "2024-01-01T00:00:00Z",
    });
    let _ = issues_collection(&uid)
        .put(&backend, &cipher, "1", &old, None)
        .await
        .unwrap();
    let (issue, etag) = get_issue_unfiltered(&backend, &cipher, &uid, 1).await.unwrap();
    let issue = issue.unwrap();
    assert!(!issue.locked);
    assert!(!issue.pinned);

    let _ = put_issue(&backend, &cipher, &uid, &issue, etag.as_deref())
        .await
        .unwrap();
    let (raw, _) = issues_collection(&uid)
        .get::<serde_json::Value>(&backend, &cipher, "1")
        .await
        .unwrap();
    let raw = raw.unwrap();
    assert!(raw.get("locked").is_none(), "{raw}");
    assert!(raw.get("pinned").is_none(), "{raw}");
}

#[tokio::test]
async fn lock_and_pin_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let uid = Uid::new();
    let issue = IssueMeta {
        locked: true,
        pinned: true,
        ..sample(1)
    };
    let _ = put_issue(&backend, &cipher, &uid, &issue, None).await.unwrap();
    let (read, _) = get_issue_unfiltered(&backend, &cipher, &uid, 1).await.unwrap();
    let read = read.unwrap();
    assert!(read.locked);
    assert!(read.pinned);
}
