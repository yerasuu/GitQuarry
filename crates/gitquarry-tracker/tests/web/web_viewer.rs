//! `?viewer=` on the loopback routes: leaving it out asks for what is public,
//! and one that can't be read is refused instead of taken for something else.

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{VIEWER_PARAM, Viewer};
use http_body_util::BodyExt;
use std::sync::Arc;
use tower::ServiceExt;

const READS: [&str; 8] = [
    "issues",
    "issues/1",
    "issues/1/comments",
    "issues/1/events",
    "issues/1/relations",
    "issues/1/related",
    "milestones",
    "board",
];

async fn seeded(root: &std::path::Path) -> (Arc<TrackerState>, TrackerTarget) {
    let (state, _fake) = test_state(root).await;
    let target = test_target();
    for title in ["One", "Two"] {
        issue::create(&state, &target, title, "about #1", "alice")
            .await
            .unwrap();
    }
    issue::add_comment(&state, &target, &Viewer::public(), 1, "alice", "hi", Locale::En)
        .await
        .unwrap();
    (state, target)
}

async fn read(
    (state, target): &(Arc<TrackerState>, TrackerTarget),
    route: &str,
    viewer: Option<&str>,
) -> (StatusCode, String) {
    let mut url = reqwest::Url::parse("http://tracker/_internal/")
        .unwrap()
        .join(route)
        .unwrap();
    url.query_pairs_mut().append_pair("uid", target.uid.as_str());
    if let Some(viewer) = viewer {
        url.query_pairs_mut().append_pair(VIEWER_PARAM, viewer);
    }
    let uri = format!("{}?{}", url.path(), url.query().unwrap());
    let resp = gitquarry_tracker::web::router(Arc::clone(state))
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn a_read_that_names_no_viewer_answers_what_is_public() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seeded(dir.path()).await;
    let public = serde_json::to_string(&Viewer::public()).unwrap();
    let developer = serde_json::to_string(&Viewer::account(Uid::new(), true)).unwrap();
    assert!(read(&repo, "issues", None).await.1.contains("Two"));
    for route in READS {
        let (status, unnamed) = read(&repo, route, None).await;
        assert_eq!(status, StatusCode::OK, "{route}: {unnamed}");
        assert_eq!(read(&repo, route, Some(&public)).await.1, unnamed, "{route}");
        // Every issue is public, so whoever may see more sees the same.
        assert_eq!(read(&repo, route, Some(&developer)).await.1, unnamed, "{route}");
    }
}

#[tokio::test]
async fn a_viewer_that_cannot_be_read_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seeded(dir.path()).await;
    for route in READS.into_iter().filter(|route| route.starts_with("issues")) {
        for viewer in [
            "",
            "dev1",
            "null",
            r#"{"uid":7}"#,
            r#"{"uid":"../x","sees_confidential":true}"#,
            r#"{"uid":"0123456789abcdef0123456789abcdef","sees_confidential":"yes"}"#,
        ] {
            let (status, body) = read(&repo, route, Some(viewer)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{route} {viewer:?}: {body}");
        }
    }
}
