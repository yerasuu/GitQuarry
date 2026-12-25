//! The board's filters share one line. `#content form select` widens every
//! control of a page, so the toolbar's own width has to outrank it.

use gitquarry_test_support::{Session, ctx};
use std::sync::Arc;

#[tokio::test]
async fn the_toolbar_selects_outrank_the_page_wide_control_width() {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(ctx(dir.path())));
    let css = Session::get_as(&app, "/_assets/style.css", None).await.body;

    assert!(css.contains("#content .board-toolbar select { width: auto;"));
}
