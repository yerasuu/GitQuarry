#![cfg(feature = "tracker")]
//! How many tracker writes one account can send through the web. Each one
//! makes the tracker drop what it kept of the repo's issues, so a write
//! between two listings would make every listing a full scan again.

use axum::http::{StatusCode, header};
use gitquarry_test_support::{Session, tracker_fixture};
use gitquarry_tracker::domain::issue;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn tracker_writes_are_rate_limited_per_account_across_routes() {
    let f = tracker_fixture(&[]).await;
    let number = issue::create(&f.tracker, &f.target, "Add widget", "b", "alice")
        .await
        .unwrap()
        .number
        .to_string();
    for name in ["alice", "bob"] {
        gitquarry_test_support::user(&f.ctx, name, false).await;
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = Session::login(&app, "alice").await;
    let bob = Session::login(&app, "bob").await;
    let fields = [("repo", "team/proj"), ("number", number.as_str())];
    let routes = ["/_issues/close", "/_issues/reopen"];

    let mut allowed = 0;
    let refused = loop {
        let page = alice.post(&app, routes[allowed % 2], &fields).await;
        if page.status != StatusCode::SEE_OTHER {
            break page;
        }
        allowed += 1;
        assert!(allowed <= 200, "{allowed} writes in a row and no limit");
        let list = alice.get(&app, "/team/proj?view=issues").await;
        assert_eq!(list.status, StatusCode::OK, "reading between two writes");
    };
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS, "{}", refused.body);
    assert_eq!(refused.headers[header::RETRY_AFTER], "60");
    assert!(allowed >= 60, "{allowed} writes is less than working a board needs");

    let before = f.tracker_calls.load(Ordering::SeqCst);
    for route in ["/_issues", "/_issues/comment", "/_milestones", "/_board/move_card"] {
        let page = alice.post(&app, route, &fields).await;
        assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "{route}");
    }
    assert_eq!(
        f.tracker_calls.load(Ordering::SeqCst),
        before,
        "a refused write reached the tracker"
    );

    let comment = [fields[0], fields[1], ("body", "hi")];
    let page = bob.post(&app, "/_issues/comment", &comment).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let preview = alice
        .post(&app, "/_markdown/preview", &[("repo", "team/proj"), ("body", "hi")])
        .await;
    assert_ne!(
        preview.status,
        StatusCode::TOO_MANY_REQUESTS,
        "a preview writes nothing"
    );
}
