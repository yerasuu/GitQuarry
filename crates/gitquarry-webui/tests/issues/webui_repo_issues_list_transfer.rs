#![cfg(feature = "tracker")]
//! What one view of the issue list makes the tracker send over loopback:
//! the rows on the page, not the repo's whole listing.

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use gitquarry_core::app::{AppContext, TrackerLink};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{Session, Work, serve_core_tracker_api, spawn_tracker};
use gitquarry_tracker::storage::issues::{IssueMeta, put_issue};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct Proxy {
    base: String,
    /// Every answer the tracker has sent through, concatenated.
    sent: Arc<Mutex<String>>,
}

async fn forward(State(proxy): State<Proxy>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let answer = reqwest::Client::new()
        .request(parts.method, format!("{}{}", proxy.base, parts.uri))
        .headers(parts.headers)
        .body(body)
        .send()
        .await
        .unwrap();
    let status = answer.status();
    let body = answer.bytes().await.unwrap();
    proxy.sent.lock().unwrap().push_str(&String::from_utf8_lossy(&body));
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

/// Ends each marker so that `body-of-3.` doesn't also match `body-of-30.`.
fn marked(what: &str, number: u64) -> String {
    format!("{what}-of-{number}.")
}

#[tokio::test]
async fn a_view_of_the_list_transfers_only_the_rows_it_shows() {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
    let (tracker, link, core_port) = spawn_tracker(&base).await;
    let proxy = Proxy {
        base: link.base_url.clone(),
        sent: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(forward).with_state(proxy.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let ctx = Arc::new(AppContext {
        tracker: Some(TrackerLink {
            base_url: format!("http://{addr}"),
            ..link
        }),
        ..base
    });
    serve_core_tracker_api(Arc::clone(&ctx), core_port).await;
    let repo = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    // An empty repo shows "about" whatever view is asked for.
    let work = Work::new().await;
    work.commit(&[("README.md", "proj")], "initial").await;
    work.push(&repo, "refs/heads/main").await;
    for number in 1..=60 {
        let issue = IssueMeta {
            number,
            title: marked("title", number),
            body: format!("- [x] {}", marked("body", number)),
            author: "alice".to_string(),
            ..IssueMeta::default()
        };
        let _ = put_issue(tracker.backend.as_ref(), &tracker.cipher, &repo.uid, &issue, None)
            .await
            .unwrap();
    }
    let web = gitquarry_webui::webui::router(ctx);

    // Query, shown issues and the count line.
    for (query, shown, count) in [
        ("", 36..=60, "60 issues"),
        ("&page=3", 1..=10, "60 issues"),
        ("&q=body-of-7.", 7..=7, "1 issue"),
    ] {
        proxy.sent.lock().unwrap().clear();
        let page = Session::get_as(&web, &format!("/team/proj?view=issues{query}"), None).await;
        assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
        assert!(page.body.contains(count), "{query}: {}", page.body);
        let sent = proxy.sent.lock().unwrap().clone();
        for number in 1..=60 {
            let on_page = shown.contains(&number);
            assert_eq!(
                page.body.contains(&marked("title", number)),
                on_page,
                "{query} #{number}"
            );
            for what in ["title", "body"] {
                assert_eq!(
                    sent.contains(&marked(what, number)),
                    on_page,
                    "{query}: the tracker's answers and the {what} of #{number}"
                );
            }
        }
    }
}
