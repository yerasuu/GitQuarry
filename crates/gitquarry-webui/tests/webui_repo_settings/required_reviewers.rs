use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;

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
const NOTICE: &str = r#"id="reviewers-without-grant""#;

#[tokio::test]
async fn a_required_reviewer_who_lost_the_grant_is_pointed_out_until_removed() {
    let gq = Instance::new().await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    gq.user_with_perm("carol", Permission::Reporter).await;
    let maint = gq.login("maint").await;
    let require = |names: &'static str| [("conf_action", "set_required_reviewers"), ("required_reviewers", names)];

    let page = gq.save(&maint, &require("alice, carol")).await;
    assert!(page.body.contains(r#"value="alice, carol""#), "{}", page.body);
    assert!(!page.body.contains(NOTICE), "{}", page.body);

    let uid = gq.resolved().await.uid;
    let _ = gitquarry_core::domain::repo::set_permission(&gq.ctx, &uid, "carol", None, Locale::En)
        .await
        .unwrap();

    let page = gq.get(&settings_url(REVIEWERS), Some(&maint)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let notice = page.body.split_once(NOTICE).expect("no notice").1;
    let notice = notice.split_once("</p>").unwrap().0;
    assert!(notice.contains("carol") && !notice.contains("alice"), "{notice}");

    let page = gq.save(&maint, &require("alice")).await;
    assert!(page.body.contains(r#"value="alice""#), "{}", page.body);
    assert!(!page.body.contains(NOTICE), "{}", page.body);
}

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
