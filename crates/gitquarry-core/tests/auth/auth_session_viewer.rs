//! Which signed-in accounts tracker is told to show everything to.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access::{get_user, session_viewer};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_tracker::storage::issues::IssueMeta;
use gitquarry_wire::tracker::Viewer;

async fn viewer_of(ctx: &AppContext, username: &str, repo: &Uid) -> (Uid, Viewer) {
    let user = get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap()
        .0
        .unwrap();
    let viewer = session_viewer(ctx.backend().as_ref(), &ctx.cipher, &user, repo)
        .await
        .unwrap();
    (user.uid, viewer)
}

#[tokio::test]
async fn only_developer_or_above_on_the_repo_sees_what_is_confidential() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    for (name, is_admin) in [
        ("alice", false),
        ("dave", false),
        ("bob", false),
        ("eve", false),
        ("root", true),
    ] {
        gitquarry_test_support::user(&ctx, name, is_admin).await;
    }
    let proj = repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    for (name, permission) in [("dave", Permission::Developer), ("bob", Permission::Reporter)] {
        let _ = repo::set_permission(&ctx, &proj.uid, name, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    for (name, sees) in [
        ("alice", true),
        ("dave", true),
        ("bob", false),
        ("eve", false),
        ("root", false),
    ] {
        let (uid, viewer) = viewer_of(&ctx, name, &proj.uid).await;
        assert_eq!(viewer, Viewer::account(uid, sees), "{name}");
    }
}

#[tokio::test]
async fn nobody_sees_more_than_what_is_public_in_a_repo_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let (_, viewer) = viewer_of(&ctx, "alice", &Uid::new()).await;
    assert_eq!(viewer, Viewer::public());
}

#[tokio::test]
async fn whoever_signs_up_with_the_name_of_a_deleted_author_does_not_see_their_confidential_issue() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    for name in ["owner", "alice"] {
        gitquarry_test_support::user(&ctx, name, false).await;
    }
    let proj = repo::create(&ctx, "owner/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let (first, viewer) = viewer_of(&ctx, "alice", &proj.uid).await;
    let issue = IssueMeta {
        number: 1,
        author: "alice".to_string(),
        confidential: true,
        readers: vec![first.clone()],
        ..IssueMeta::default()
    };
    assert!(issue.visible_to(&viewer));

    user::delete(&ctx, "alice").await.unwrap();
    gitquarry_test_support::user(&ctx, "alice", false).await;

    let (second, viewer) = viewer_of(&ctx, "alice", &proj.uid).await;
    assert_ne!(second, first);
    assert!(!issue.visible_to(&viewer));
}
