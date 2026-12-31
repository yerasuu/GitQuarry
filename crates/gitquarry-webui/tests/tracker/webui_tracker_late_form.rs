#![cfg(feature = "tracker")]
//! A tracker form slow to arrive, from an account deleted meanwhile.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_test_support::{Session, send, tracker_fixture, user};
use gitquarry_tracker::domain::issue;
use std::convert::Infallible;
use std::sync::Arc;

#[tokio::test]
async fn a_tracker_form_is_judged_when_all_of_it_is_in() {
    for deleted in [false, true] {
        let f = tracker_fixture(&[]).await;
        user(&f.ctx, "alice", false).await;
        let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
        let alice = Session::login(&app, "alice").await;
        let form = format!("csrf={}&repo=team/proj&title=Late&body=b", alice.csrf);
        let ctx = Arc::clone(&f.ctx);
        // In a task of its own, or it would go through the request's caches.
        let body = Body::from_stream(futures::stream::once(async move {
            if deleted {
                tokio::spawn(async move { accounts::delete(&ctx, "alice").await.unwrap() })
                    .await
                    .unwrap();
            }
            Ok::<_, Infallible>(form)
        }));
        let request = Request::post("/_issues")
            .header(header::COOKIE, &alice.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .unwrap();

        let page = send(&app, request).await;

        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        assert_eq!(page.location().starts_with("/_login"), deleted, "{}", page.location());
        let filed = issue::get_unfiltered(&f.tracker, &f.target, 1).await.unwrap().is_some();
        assert_eq!(filed, !deleted);
    }
}
