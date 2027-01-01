//! `no-store` for every page that shows what the tracker answers, the ones for
//! nobody signed in included: an issue anybody reads today may be made
//! confidential tomorrow, and a proxy must not go on serving it from before.
//!
//! [`super::tracker_client::viewer`], which a page has to call to ask the tracker
//! anything, marks the request, so a page that comes to show an issue can't be
//! forgotten. Same request-scoped shape as [`super::robots`], and as there a mark
//! set inside a spawned task is lost.

use std::cell::Cell;

tokio::task_local! {
    static MARKED: Cell<bool>;
}

/// Keeps the answer to the current request out of every cache. A no-op outside
/// [`watch`].
pub(crate) fn mark() {
    let _ = MARKED.try_with(|flag| flag.set(true));
}

/// What `respond` answers, and whether it called [`mark`].
pub(crate) async fn watch<T>(respond: impl Future<Output = T>) -> (T, bool) {
    MARKED
        .scope(Cell::new(false), async move {
            let answer = respond.await;
            (answer, MARKED.with(Cell::get))
        })
        .await
}
