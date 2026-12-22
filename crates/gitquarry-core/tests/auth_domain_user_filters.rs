//! `auth::domain::user::save_filter`/`delete_filter`: the per-user saved
//! issue-list filters kept on the account.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::{self, MAX_SAVED_FILTERS};
use gitquarry_core::auth::entities::{SavedFilter, User};
use gitquarry_i18n::Locale;
use gitquarry_test_support::account;
use gitquarry_wire::Uid;

async fn filters_of(ctx: &AppContext, username: &str) -> Vec<SavedFilter> {
    access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap()
        .0
        .unwrap()
        .saved_filters
}

async fn setup() -> (tempfile::TempDir, AppContext) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    account(&ctx, "alice", None).await;
    account(&ctx, "bob", None).await;
    (dir, ctx)
}

#[tokio::test]
async fn a_filter_is_saved_replaced_by_name_and_deleted() {
    let (_dir, ctx) = setup().await;
    let repo = Uid::new();
    user::save_filter(&ctx, "alice", &repo, "mine", "is:open assignee:me", Locale::En)
        .await
        .unwrap();
    user::save_filter(&ctx, "alice", &repo, "mine", "label:bug", Locale::En)
        .await
        .unwrap();
    let saved = filters_of(&ctx, "alice").await;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].query, "label:bug");

    user::delete_filter(&ctx, "alice", &repo, "mine", Locale::En)
        .await
        .unwrap();
    assert!(filters_of(&ctx, "alice").await.is_empty());
    user::delete_filter(&ctx, "alice", &repo, "mine", Locale::En)
        .await
        .unwrap();
}

#[tokio::test]
async fn filters_are_per_user_and_per_repo() {
    let (_dir, ctx) = setup().await;
    let (one, two) = (Uid::new(), Uid::new());
    user::save_filter(&ctx, "alice", &one, "bugs", "label:bug", Locale::En)
        .await
        .unwrap();
    user::save_filter(&ctx, "alice", &two, "bugs", "label:crash", Locale::En)
        .await
        .unwrap();
    assert_eq!(filters_of(&ctx, "alice").await.len(), 2);
    assert!(filters_of(&ctx, "bob").await.is_empty());
}

#[tokio::test]
async fn invalid_names_and_queries_are_refused() {
    let (_dir, ctx) = setup().await;
    let repo = Uid::new();
    for (name, query) in [
        ("", "label:bug"),
        ("   ", "label:bug"),
        ("tab\there", "label:bug"),
        (&"x".repeat(41), "label:bug"),
        ("ok", ""),
        ("ok", "is:nonsense"),
        ("ok", &"a ".repeat(300)),
    ] {
        let result = user::save_filter(&ctx, "alice", &repo, name, query, Locale::En).await;
        assert!(result.is_err(), "{name:?} / {query:?}");
    }
    assert!(filters_of(&ctx, "alice").await.is_empty());
}

#[tokio::test]
async fn the_twenty_first_filter_is_refused_but_a_replacement_still_works() {
    let (_dir, ctx) = setup().await;
    let (one, two) = (Uid::new(), Uid::new());
    for n in 0..MAX_SAVED_FILTERS {
        let repo = if n % 2 == 0 { &one } else { &two };
        user::save_filter(&ctx, "alice", repo, &format!("f{n}"), "label:bug", Locale::En)
            .await
            .unwrap();
    }
    let err = user::save_filter(&ctx, "alice", &one, "extra", "label:bug", Locale::En)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("20"), "{err}");
    user::save_filter(&ctx, "alice", &one, "f0", "label:docs", Locale::En)
        .await
        .unwrap();
    assert_eq!(filters_of(&ctx, "alice").await.len(), MAX_SAVED_FILTERS);
}

#[tokio::test]
async fn a_record_stored_before_saved_filters_existed_loads_empty() {
    let (_dir, ctx) = setup().await;
    let (user, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let mut json = serde_json::to_value(user.unwrap()).unwrap();
    json.as_object_mut().unwrap().remove("saved_filters");
    let old: User = serde_json::from_value(json).unwrap();
    assert!(old.saved_filters.is_empty());
}
