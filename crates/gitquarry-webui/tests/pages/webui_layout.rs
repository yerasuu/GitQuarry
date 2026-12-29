//! Layout rules that only the served stylesheet can break.

use gitquarry_test_support::{Session, ctx};
use std::sync::Arc;

async fn stylesheet() -> String {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(ctx(dir.path())));
    Session::get_as(&app, "/_assets/style.css", None).await.body
}

#[tokio::test]
async fn whatever_is_scrolled_to_stays_clear_of_the_sticky_top_bar() {
    assert!(stylesheet().await.contains(":root { scroll-padding-top: 4rem; }"));
}
