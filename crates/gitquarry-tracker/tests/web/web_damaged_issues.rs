//! An issue page's relations and a merge request's mentions, over the
//! loopback API, in a repo holding an issue that decrypts but can't be parsed.

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue::{self, RelatedEdit, RelationsEdit};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_index;
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, issues_collection, put_issue};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{VIEWER_PARAM, Viewer};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

/// Only who sees every issue is told of a damaged one, which may be confidential.
fn sees() -> Viewer {
    Viewer::account(Uid::new(), true)
}

/// The query of a call for [`sees`].
fn query(target: &TrackerTarget) -> String {
    let mut url = reqwest::Url::parse("http://tracker/").unwrap();
    url.query_pairs_mut()
        .append_pair("uid", target.uid.as_str())
        .append_pair(VIEWER_PARAM, &serde_json::to_string(&sees()).unwrap());
    url.query().unwrap().to_string()
}

/// `path` is under `/_internal/`.
async fn get(state: &Arc<TrackerState>, target: &TrackerTarget, path: &str) -> (StatusCode, Value) {
    let request = Request::get(format!("/_internal/{path}?{}", query(target)))
        .body(Body::empty())
        .unwrap();
    let resp = gitquarry_tracker::web::router(Arc::clone(state))
        .oneshot(request)
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// `[parents, children, blockers, mentioning issues, damaged]` of an issue.
async fn around(state: &Arc<TrackerState>, target: &TrackerTarget, number: u64) -> Value {
    let (status, body) = get(state, target, &format!("issues/{number}/relations")).await;
    assert_eq!(status, StatusCode::OK, "#{number}: {body}");
    json!([
        numbers(&body["ancestors"]),
        numbers(&body["children"]["issues"]),
        numbers(&body["blocked_by"]),
        numbers(&body["mentioned_in"]["issues"]),
        body["unreadable"],
    ])
}

fn numbers(refs: &Value) -> Vec<u64> {
    refs.as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["number"].as_u64().unwrap())
        .collect()
}

/// `[mentioning issues, damaged]` of merge request 7.
async fn mentions(state: &Arc<TrackerState>, target: &TrackerTarget) -> Value {
    let (status, body) = get(state, target, "merge-requests/7/mentions").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    json!([numbers(&body["mentioned_in"]["issues"]), body["unreadable"]])
}

/// Written around the index, as a restore or a repair would.
async fn put_bare(state: &TrackerState, target: &TrackerTarget, issue: IssueMeta) {
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    let (_, etag) = issues_collection(&target.uid)
        .get::<Value>(backend, cipher, &issue.number.to_string())
        .await
        .unwrap();
    let _ = put_issue(backend, cipher, &target.uid, &issue, etag.as_deref())
        .await
        .unwrap();
}

fn bare(number: u64, parent: Option<u64>, body: &str) -> IssueMeta {
    IssueMeta {
        number,
        title: format!("issue {number}"),
        body: body.to_string(),
        parent,
        ..IssueMeta::default()
    }
}

/// #1 has the children #2 and #4, is blocked by #4 and is mentioned by #3 and
/// #4; #3 and #4 mention !7; #5 is a child of #4.
async fn seeded(state: &TrackerState, target: &TrackerTarget) {
    let blocker = IssueMeta {
        blocks: vec![1],
        ..bare(4, Some(1), "#1 before !7")
    };
    for issue in [
        bare(1, None, ""),
        bare(2, Some(1), ""),
        bare(3, None, "see #1 and !7"),
        blocker,
        bare(5, Some(4), ""),
    ] {
        put_bare(state, target, issue).await;
    }
}

/// Gives a stored issue a status no version writes: it still decrypts, but
/// can't be parsed.
async fn damage(state: &TrackerState, target: &TrackerTarget, number: u64) {
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    let (collection, name) = (issues_collection(&target.uid), number.to_string());
    let (record, etag) = collection.get::<Value>(backend, cipher, &name).await.unwrap();
    let mut record = record.unwrap();
    record["status"] = "Archived".into();
    let _ = collection
        .put(backend, cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();
}

async fn trusted(state: &TrackerState, target: &TrackerTarget) -> bool {
    issue_index::read_state(state.backend.as_ref(), &target.uid)
        .await
        .unwrap()
        .trusted()
}

/// Views of an unbuilt index start its rebuild in the background.
async fn wait_until_trusted(state: &TrackerState, target: &TrackerTarget) {
    for _ in 0..400 {
        if trusted(state, target).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the issue index was never rebuilt");
}

/// One damaged issue failed every issue page and every merge request page of
/// the repo, and the index that would have spared them the scan could never be
/// built (#930).
#[tokio::test]
async fn views_count_a_damaged_issue_and_the_index_is_built_around_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    seeded(&state, &target).await;
    damage(&state, &target, 4).await;

    let expected = json!([[], [2], [], [3], 1]);
    assert_eq!(around(&state, &target, 1).await, expected, "by scan");
    assert_eq!(mentions(&state, &target).await, json!([[3], 1]), "by scan");
    wait_until_trusted(&state, &target).await;
    assert_eq!(around(&state, &target, 1).await, expected, "by index");
    assert_eq!(around(&state, &target, 5).await, json!([[], [], [], [], 1]));
    assert_eq!(mentions(&state, &target).await, json!([[3], 1]), "by index");
    assert!(trusted(&state, &target).await, "a view gave the index up");

    // Repaired by something that doesn't keep the index: what it says shows at
    // once, and the next index holds it.
    put_bare(&state, &target, bare(4, Some(1), "after !7")).await;
    assert_eq!(around(&state, &target, 1).await, json!([[], [2, 4], [], [3], 0]));
    for _ in 0..400 {
        let (links, _) = issue_index::get_issue_links(state.backend.as_ref(), &state.cipher, &target.uid, 1)
            .await
            .unwrap();
        if links.children.contains(&4) && trusted(&state, &target).await {
            assert_eq!(mentions(&state, &target).await, json!([[4, 3], 0]));
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the index never learned about #4");
}

/// The index still names an issue damaged after it was built.
#[tokio::test]
async fn an_issue_damaged_under_a_built_index_is_counted_where_it_belongs() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    seeded(&state, &target).await;
    assert_eq!(
        around(&state, &target, 1).await,
        json!([[], [2, 4], [4], [4, 3], 0]),
        "whole"
    );
    wait_until_trusted(&state, &target).await;
    damage(&state, &target, 4).await;

    assert_eq!(around(&state, &target, 1).await, json!([[], [2], [], [3], 1]));
    assert_eq!(around(&state, &target, 5).await, json!([[], [], [], [], 1]), "parent");
    assert_eq!(around(&state, &target, 2).await, json!([[1], [], [], [], 0]));
    assert_eq!(mentions(&state, &target).await, json!([[3], 1]));
    assert!(trusted(&state, &target).await, "a view gave the index up");
}

/// Failing to decrypt means the wrong key or a swapped object, which leaving
/// the issue out would hide.
#[tokio::test]
async fn an_issue_that_does_not_decrypt_still_fails_the_views() {
    for built in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (state, _fake) = test_state(dir.path()).await;
        let target = test_target();
        seeded(&state, &target).await;
        if built {
            around(&state, &target, 1).await;
            wait_until_trusted(&state, &target).await;
        }
        let key = issues_collection(&target.uid).key("4").unwrap();
        let (_sealed, etag) = state.backend.get(&key).await.unwrap();
        let _ = state
            .backend
            .put_cas(&key, b"not sealed".to_vec(), etag.as_deref())
            .await
            .unwrap();

        for path in ["issues/1/relations", "issues/5/relations", "merge-requests/7/mentions"] {
            let (status, body) = get(&state, &target, path).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{built} {path}: {body}");
        }
        if !built {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!trusted(&state, &target).await, "an index built around tampering");
        }
    }
}

/// The damaged issue may be the other half of a pair the edit has to rewrite.
#[tokio::test]
async fn relations_are_not_edited_from_an_index_that_leaves_an_issue_out() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    seeded(&state, &target).await;
    damage(&state, &target, 4).await;
    around(&state, &target, 1).await;
    wait_until_trusted(&state, &target).await;

    let edit = RelationsEdit {
        actor: "alice",
        is_moderator: true,
        parent: None,
        blocks: &[],
        blocked_by: &[3],
        estimate: None,
    };
    assert!(
        issue::edit_relations(&state, &target, &sees(), 1, edit, Locale::En)
            .await
            .is_err()
    );
    let (stored, _) = get_issue_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, 1)
        .await
        .unwrap();
    assert!(stored.unwrap().blocked_by.is_empty());
}

/// A repo whose index leaves #4 out, its marker overwritten with what `junk`
/// makes of the marker's key. Returns that key and what is there now.
async fn with_marker(
    state: &Arc<TrackerState>,
    target: &TrackerTarget,
    junk: impl Fn(&str) -> Vec<u8>,
) -> (String, Vec<u8>) {
    seeded(state, target).await;
    damage(state, target, 4).await;
    around(state, target, 1).await;
    wait_until_trusted(state, target).await;
    let marker = s3db::Collection::new_owned(format!("repos/{}/issue-index/state", target.uid))
        .key("partly-built-v1")
        .unwrap();
    let (_, etag) = state.backend.get(&marker).await.unwrap();
    let junk = junk(&marker);
    let _ = state
        .backend
        .put_cas(&marker, junk.clone(), etag.as_deref())
        .await
        .unwrap();
    (marker, junk)
}

/// The marker names the issues the index leaves out; while it couldn't be read
/// every view scanned, and nothing asked for a new one (#939).
#[tokio::test]
async fn a_partly_built_marker_that_does_not_parse_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let sealed = |key: &str| {
        let how = s3db_crypto::CompressionStrategy::None;
        state.cipher.seal(key, b"\xff", how).unwrap()
    };
    let (marker, junk) = with_marker(&state, &target, sealed).await;

    for _ in 0..400 {
        assert_eq!(around(&state, &target, 1).await, json!([[], [2], [], [3], 1]));
        if trusted(&state, &target).await && state.backend.get(&marker).await.unwrap().0 != junk {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the damaged marker stayed");
}

#[tokio::test]
async fn a_partly_built_marker_that_does_not_decrypt_is_left_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let (marker, junk) = with_marker(&state, &target, |_| b"sealed with some other key".to_vec()).await;

    assert_eq!(around(&state, &target, 1).await, json!([[], [2], [], [3], 1]));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let unbuilt = issue_index::set_built(state.backend.as_ref(), &state.cipher, &target.uid, false).await;
    assert!(unbuilt.is_err());
    assert_eq!(state.backend.get(&marker).await.unwrap().0, junk);
    assert_eq!(around(&state, &target, 1).await, json!([[], [2], [], [3], 1]));
}

fn relations_of_one(parent: Option<u64>, blocked_by: &[u64]) -> RelationsEdit<'_> {
    RelationsEdit {
        actor: "alice",
        is_moderator: true,
        parent,
        blocks: &[],
        blocked_by,
        estimate: None,
    }
}

async fn stored(state: &TrackerState, target: &TrackerTarget, number: u64) -> IssueMeta {
    let (issue, _) = get_issue_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, number)
        .await
        .unwrap();
    issue.unwrap()
}

/// `POST /_internal/issues/1/relations`.
async fn save_relations(state: &Arc<TrackerState>, target: &TrackerTarget, blocked_by: &[u64]) -> (StatusCode, Value) {
    let body = json!({
        "actor": "alice", "is_moderator": true, "parent": null,
        "blocks": [], "blocked_by": blocked_by, "estimate": null,
    });
    let request = Request::post(format!("/_internal/issues/1/relations?{}", query(target)))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = gitquarry_tracker::web::router(Arc::clone(state))
        .oneshot(request)
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// A damaged issue made every relation edit of the repo answer a bare 500,
/// with no way to remove the link to it (#1477).
#[tokio::test]
async fn a_link_to_a_damaged_issue_can_be_removed_and_nothing_else_is_written_around_it() {
    for built in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (state, _fake) = test_state(dir.path()).await;
        let target = test_target();
        for number in 1..=4 {
            put_bare(&state, &target, bare(number, None, "")).await;
        }
        // Built first: a rebuild that the edit below overlapped would give up.
        if built {
            around(&state, &target, 1).await;
            wait_until_trusted(&state, &target).await;
        }
        let _ = issue::edit_relations(&state, &target, &sees(), 1, relations_of_one(None, &[2, 3]), Locale::En)
            .await
            .unwrap();
        damage(&state, &target, 2).await;
        let record = |state: &Arc<TrackerState>| {
            let (backend, cipher) = (Arc::clone(&state.backend), Arc::clone(&state.cipher));
            let collection = issues_collection(&target.uid);
            async move { collection.get::<Value>(backend.as_ref(), &cipher, "2").await.unwrap().0 }
        };
        let damaged = record(&state).await;

        // Removing the healthy link, or adding one, would write around #2.
        for blocked_by in [&[2][..], &[2, 3, 4][..], &[4][..]] {
            let (status, body) = save_relations(&state, &target, blocked_by).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{built} {blocked_by:?}: {body}");
            assert!(body["error"].as_str().unwrap().contains("task #2 is damaged"), "{body}");
        }
        assert_eq!(stored(&state, &target, 1).await.blocked_by, [2, 3], "{built}");
        assert!(stored(&state, &target, 4).await.blocks.is_empty(), "{built}");

        let (status, body) = save_relations(&state, &target, &[3]).await;
        assert_eq!((status, &body), (StatusCode::OK, &json!(true)), "{built}");
        assert_eq!(stored(&state, &target, 1).await.blocked_by, [3], "{built}");
        assert_eq!(stored(&state, &target, 3).await.blocks, [1], "{built}");
        assert_eq!(record(&state).await, damaged, "{built}: #2 was written");
    }
}

#[tokio::test]
async fn a_damaged_parent_can_be_removed_but_not_set() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    for number in 1..=3 {
        put_bare(&state, &target, bare(number, (number == 1).then_some(2), "")).await;
    }
    damage(&state, &target, 2).await;

    let edit = relations_of_one(None, &[]);
    let _ = issue::edit_relations(&state, &target, &sees(), 1, edit, Locale::En)
        .await
        .unwrap();
    assert_eq!(stored(&state, &target, 1).await.parent, None);
    for number in [1, 3] {
        let refused = issue::change(
            &state,
            &target,
            &sees(),
            number,
            "alice",
            issue::IssueChange::SetParent(Some(2)),
            Locale::En,
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("task #2 is damaged"), "{refused:#}");
    }
}

#[tokio::test]
async fn a_damaged_related_issue_is_named_and_a_moderator_can_unrelate_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    for number in 1..=2 {
        let issue = IssueMeta {
            author: "alice".to_string(),
            ..bare(number, None, "")
        };
        put_bare(&state, &target, issue).await;
    }
    let edit = |is_moderator, add, remove| RelatedEdit {
        actor: "alice",
        is_moderator,
        add,
        remove,
        dry_run: false,
    };
    let _ = issue::edit_related(&state, &target, &sees(), 1, edit(true, &[2], &[]), Locale::En)
        .await
        .unwrap();
    damage(&state, &target, 2).await;

    let (status, body) = get(&state, &target, "issues/1/relations").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["related_unreadable"], json!([2]), "{body}");

    let refused = issue::edit_related(&state, &target, &sees(), 1, edit(false, &[], &[2]), Locale::En).await;
    assert!(refused.is_err());
    let left = issue::edit_related(&state, &target, &sees(), 1, edit(true, &[], &[2]), Locale::En)
        .await
        .unwrap();
    assert_eq!((left.issues.len(), left.unreadable), (0, 0));
}
