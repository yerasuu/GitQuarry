use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::entities::CloseIssuesOn;

#[tokio::test]
async fn the_form_offers_both_rules_with_the_default_branch_selected() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_reviewers"), Some(&root)).await.body;
    assert!(html.contains(r#"value="set_close_issues_on""#), "{html}");
    assert!(html.contains(r#"<option value="default_branch" selected>"#), "{html}");
    assert!(html.contains(r#"<option value="any_branch">"#), "{html}");
}

#[tokio::test]
async fn a_maintainer_switches_to_any_branch_and_it_is_audited() {
    let gq = Instance::new().await;
    gq.user_with_perm("mia", Permission::Maintainer).await;
    let mia = gq.login("mia").await;
    let page = gq
        .save(
            &mia,
            &[
                ("conf_action", "set_close_issues_on"),
                ("close_issues_on", "any_branch"),
            ],
        )
        .await;
    assert!(page.body.contains("issue closing updated."), "{}", page.body);
    assert_eq!(gq.config().await.close_issues_on, CloseIssuesOn::AnyBranch);

    let audit = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert!(audit.iter().any(|e| e.action == "repo.set_close_issues_on"
        && e.actor == "mia"
        && e.target == REPO
        && e.detail.as_deref() == Some("any_branch")));

    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_reviewers"), Some(&root)).await.body;
    assert!(html.contains(r#"<option value="any_branch" selected>"#), "{html}");
}

#[tokio::test]
async fn a_developer_cannot_change_the_rule() {
    let gq = Instance::new().await;
    gq.user_with_perm("dev", Permission::Developer).await;
    let dev = gq.login("dev").await;
    gq.save(
        &dev,
        &[
            ("conf_action", "set_close_issues_on"),
            ("close_issues_on", "any_branch"),
        ],
    )
    .await;
    assert_eq!(gq.config().await.close_issues_on, CloseIssuesOn::DefaultBranch);
}

#[tokio::test]
async fn a_post_without_the_csrf_token_changes_nothing() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let forged = Session {
        cookie: root.cookie.clone(),
        csrf: String::new(),
    };
    let page = gq
        .save(
            &forged,
            &[
                ("conf_action", "set_close_issues_on"),
                ("close_issues_on", "any_branch"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    assert_eq!(gq.config().await.close_issues_on, CloseIssuesOn::DefaultBranch);
}

#[tokio::test]
async fn an_unknown_rule_is_refused() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[("conf_action", "set_close_issues_on"), ("close_issues_on", "never")],
        )
        .await;
    assert!(page.body.contains("unknown issue-closing rule: never"), "{}", page.body);
    assert_eq!(gq.config().await.close_issues_on, CloseIssuesOn::DefaultBranch);
}
