use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;

#[tokio::test]
async fn required_reviewers_form_is_empty_until_reviewers_are_saved() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_reviewers"), Some(&root)).await.body;
    assert!(html.contains(r#"name="required_reviewers" value="""#), "{html}");

    gq.save(
        &root,
        &[
            ("conf_action", "set_required_reviewers"),
            ("required_reviewers", "alice"),
        ],
    )
    .await;
    let html = gq.get(&settings_url("settings_reviewers"), Some(&root)).await.body;
    assert!(html.contains(r#"value="alice""#), "{html}");
    assert!(html.contains(r#"value="set_required_reviewers""#), "{html}");
}

const REVIEWERS: &str = "settings_reviewers";

/// The section a `Maintainer` may post to has to open for them too, or they
/// are told to remove a reviewer on a page that refuses them.
#[tokio::test]
async fn owner_and_maintainer_open_the_required_reviewers_nobody_else() {
    let gq = Instance::new().await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    gq.user_with_perm("dev", Permission::Developer).await;

    for (user, status) in [
        ("alice", StatusCode::OK),
        ("maint", StatusCode::OK),
        ("root", StatusCode::OK),
        ("dev", StatusCode::FORBIDDEN),
    ] {
        let session = gq.login(user).await;
        let page = gq.get(&settings_url(REVIEWERS), Some(&session)).await;
        assert_eq!(page.status, status, "{user}");
    }
    assert_eq!(
        gq.get(&settings_url(REVIEWERS), None).await.status,
        StatusCode::SEE_OTHER
    );
    let maint = gq.login("maint").await;
    assert_eq!(
        gq.get(&settings_url("settings_permissions"), Some(&maint)).await.status,
        StatusCode::FORBIDDEN
    );
}
