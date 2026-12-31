#![cfg(feature = "tracker")]
//! Whom the web UI tells the tracker its answers are for.

use axum::Router;
use axum::http::Uri;
use gitquarry_core::app::{AppContext, TrackerLink};
use gitquarry_core::auth::access::get_user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, Work};
use gitquarry_wire::tracker::{VIEWER_PARAM, Viewer};
use std::sync::{Arc, Mutex};

type Seen = Arc<Mutex<Vec<Uri>>>;

/// The public `team/proj`, where `dave` is a developer and `bob` a reporter,
/// on an instance whose tracker only records what it is asked.
async fn fixture(root: &std::path::Path) -> (Arc<AppContext>, Router, Seen) {
    let seen = Seen::default();
    let record = Arc::clone(&seen);
    let stub = Router::new().fallback(move |uri: Uri| async move {
        record.lock().unwrap().push(uri);
        ([("content-type", "application/json")], "[]")
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, stub).await });
    let ctx = Arc::new(AppContext {
        tracker: Some(TrackerLink {
            base_url: format!("http://{addr}"),
            internal_token: "unused".to_string(),
            http: reqwest::Client::new(),
        }),
        ..gitquarry_test_support::ctx(root)
    });
    let proj = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    // A repo with no commits has none of the tracker's pages.
    let work = Work::new().await;
    work.commit(&[], "initial").await;
    work.push(&proj, "refs/heads/main").await;
    for (name, permission) in [("dave", Permission::Developer), ("bob", Permission::Reporter)] {
        gitquarry_test_support::user(&ctx, name, false).await;
        let _ = repo::set_permission(&ctx, &proj.uid, name, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    (ctx, app, seen)
}

/// The viewer of each call since the last time, all of which carry one.
fn viewers(seen: &Seen) -> Vec<Viewer> {
    let calls = std::mem::take(&mut *seen.lock().unwrap());
    assert!(!calls.is_empty());
    calls
        .iter()
        .map(|uri| {
            let url = reqwest::Url::parse(&format!("http://tracker{uri}")).unwrap();
            let json = url.query_pairs().find(|(key, _)| key == VIEWER_PARAM);
            serde_json::from_str(&json.unwrap_or_else(|| panic!("{uri} has no viewer")).1).unwrap()
        })
        .collect()
}

const PAGES: [&str; 4] = [
    "/team/proj?view=issues",
    "/team/proj?view=issue&number=1",
    "/team/proj?view=board",
    "/team/proj?view=milestones",
];

#[tokio::test]
async fn a_page_is_asked_for_in_the_name_of_who_is_signed_in() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, seen) = fixture(dir.path()).await;
    for (name, sees) in [("dave", true), ("bob", false)] {
        let session = Session::login(&app, name).await;
        let user = get_user(ctx.backend().as_ref(), &ctx.cipher, name).await.unwrap().0;
        let expected = Viewer::account(user.unwrap().uid, sees);
        for path in PAGES {
            session.get(&app, path).await;
            for viewer in viewers(&seen) {
                assert_eq!(viewer, expected, "{name} on {path}");
            }
        }
    }
}

#[tokio::test]
async fn a_page_without_a_session_is_asked_for_as_public() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, seen) = fixture(dir.path()).await;
    for path in PAGES {
        let request = axum::http::Request::get(path).body(axum::body::Body::empty()).unwrap();
        gitquarry_test_support::send(&app, request).await;
        for viewer in viewers(&seen) {
            assert_eq!(viewer, Viewer::public(), "{path}");
        }
    }
}
