#![cfg(feature = "tracker")]
//! Pages around a stored record that still decrypts but can't be parsed:
//! they show the rest and say that something is missing.

use axum::http::StatusCode;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue;
use s3db::Collection;
use serde_json::{Value, json};
use std::sync::Arc;

async fn view(f: &TrackerFixture, query: &str, cookie: Option<&str>) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?{query}"), cookie).await;
    assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
    page.body
}

/// Under the repo's prefix, `issues` or `issues/1/comments`.
fn records(f: &TrackerFixture, kind: &str) -> Collection {
    Collection::new_owned(format!("repos/{}/{kind}", f.repo.uid))
}

/// Sets `field` of a stored record to `value`.
async fn rewrite(f: &TrackerFixture, collection: &Collection, name: &str, field: &str, value: Value) {
    let backend = f.ctx.backend();
    let (record, etag) = collection
        .get::<Value>(backend.as_ref(), &f.ctx.cipher, name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record[field] = value;
    collection
        .put(backend.as_ref(), &f.ctx.cipher, name, &record, etag.as_deref())
        .await
        .unwrap();
}

async fn file(f: &TrackerFixture, title: &str, body: &str) -> u64 {
    issue::create(&f.tracker, &f.target, title, body, "alice")
        .await
        .unwrap()
        .number
}

/// The issue page showed the thread without the damaged comment and said
/// nothing, or that there were no comments (#929).
#[tokio::test]
async fn an_issue_page_warns_of_a_damaged_comment() {
    let f = tracker_fixture(&[]).await;
    let number = file(&f, "Bug", "b").await;
    issue::add_comment(&f.tracker, &f.target, number, "alice", "only one", Locale::En)
        .await
        .unwrap();
    let comments = records(&f, &format!("issues/{number}/comments"));
    let name = comments.list_names(f.ctx.backend().as_ref()).await.unwrap().remove(0);
    let query = format!("view=issue&number={number}");
    let whole = view(&f, &query, None).await;
    assert!(!whole.contains("changes of this issue are missing"), "{whole}");
    rewrite(&f, &comments, &name, "created_at", json!(5)).await;

    for (cookie, warning) in [
        (
            "locale=en",
            "some comments or changes of this issue are missing: 1 can't be read",
        ),
        (
            "locale=es",
            "faltan comentarios o cambios de este issue: 1 no se pueden leer",
        ),
    ] {
        let html = view(&f, &query, Some(cookie)).await;
        assert!(html.contains(warning), "{cookie}: {html}");
        assert!(!html.contains("(no comments yet)"), "{html}");
    }
}
