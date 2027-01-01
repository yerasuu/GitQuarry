use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_wire::tracker::Viewer;

#[tokio::test]
async fn issue_fields_form_shows_the_defaults_until_saved() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_issue_fields"), Some(&root)).await.body;
    assert!(html.contains(r#"value="set_issue_priorities""#), "{html}");
    assert!(html.contains(r#"value="set_issue_kinds""#), "{html}");
    assert!(
        html.contains("urgent | Urgent\nhigh | High\nmedium | Medium\nlow | Low"),
        "{html}"
    );
    assert!(html.contains(
            "epic | Epic | 1\nfeature | Feature | 2\ntask | Task | 3\nissue | Issue | 3\nbug | Bug | 3\nsubtask | Subtask | 4"
        ), "{html}");
    assert!(
        html.contains(r#"href="/alice/proj?view=settings_issue_fields">priorities and kinds</a>"#),
        "{html}"
    );
}

#[tokio::test]
async fn a_maintainer_saves_priorities_and_kinds_and_each_is_audited() {
    let gq = Instance::new().await;
    gq.user_with_perm("mia", Permission::Maintainer).await;
    let mia = gq.login("mia").await;
    let page = gq
        .save(
            &mia,
            &[
                ("conf_action", "set_issue_priorities"),
                (
                    "issue_priorities",
                    "urgent | Urgent\nhigh | High\nmedium | Medium\nlow | Low\np4 | Someday",
                ),
            ],
        )
        .await;
    assert!(page.body.contains("task priorities updated."), "{}", page.body);
    let page = gq
        .save(
            &mia,
            &[
                ("conf_action", "set_issue_kinds"),
                (
                    "issue_kinds",
                    "epic | Epic | 1\nfeature | Feature | 2\ntask | Task | 3\nissue | Issue | 3\nbug | Defect |\nsubtask | Subtask | 4\nchore | Chore",
                ),
            ],
        )
        .await;
    assert!(page.body.contains("task kinds updated."), "{}", page.body);

    let config = gq.config().await;
    let ids = |c: &[gitquarry_core::storage::entities::IssueChoice]| c.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&config.issue_priorities), ["urgent", "high", "medium", "low", "p4"]);
    assert_eq!(
        ids(&config.issue_kinds),
        ["epic", "feature", "task", "issue", "bug", "subtask", "chore"]
    );
    assert_eq!(config.issue_kinds[4].name, "Defect");
    let levels: Vec<_> = config.issue_kinds.iter().map(|c| c.level).collect();
    assert_eq!(levels, [Some(1), Some(2), Some(3), Some(3), None, Some(4), None]);

    let audit = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap();
    for action in ["repo.set_issue_priorities", "repo.set_issue_kinds"] {
        assert!(
            audit
                .iter()
                .any(|e| e.action == action && e.actor == "mia" && e.target == REPO),
            "no {action} entry"
        );
    }

    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_issue_fields"), Some(&root)).await.body;
    assert!(html.contains("p4 | Someday"), "{html}");
    assert!(html.contains("bug | Defect"), "{html}");
}

#[tokio::test]
async fn a_developer_cannot_save_priorities_or_kinds() {
    let gq = Instance::new().await;
    gq.user_with_perm("dev", Permission::Developer).await;
    let dev = gq.login("dev").await;
    for (action, field) in [
        ("set_issue_priorities", "issue_priorities"),
        ("set_issue_kinds", "issue_kinds"),
    ] {
        let page = gq.save(&dev, &[("conf_action", action), (field, "a | A\nb | B")]).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{action}");
    }
    let config = gq.config().await;
    assert!(config.issue_priorities.is_empty());
    assert!(config.issue_kinds.is_empty());
}

#[tokio::test]
async fn a_rejected_list_keeps_what_was_typed_and_says_why() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "set_issue_kinds"),
                (
                    "issue_kinds",
                    "bug | Bug\nfeature | Feature\ntask | Task\nNot An Id | X",
                ),
            ],
        )
        .await;
    assert!(page.body.contains("invalid id"), "{}", page.body);
    assert!(page.body.contains("Not An Id | X"), "{}", page.body);
    assert!(gq.config().await.issue_kinds.is_empty());

    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "set_issue_priorities"),
                (
                    "issue_priorities",
                    "urgent | Urgent\nhigh | High\nmedium | Medium\nlow | Low\nnone | None",
                ),
            ],
        )
        .await;
    assert!(page.body.contains("invalid id"), "{}", page.body);
}

#[tokio::test]
async fn a_level_is_a_kinds_alone_and_within_range() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    for (field, line, refusal) in [
        ("issue_kinds", "epic | Epic | 0", "invalid level"),
        ("issue_kinds", "epic | Epic | 17", "invalid level"),
        ("issue_kinds", "epic | Epic | 300", "invalid level"),
        ("issue_kinds", "epic | Epic | top", "invalid level"),
        ("issue_kinds", "epic | Epic | 1 | x", "id | name | level): epic"),
        ("issue_priorities", "p0 | P0 | 1", "(expected id | name): p0"),
    ] {
        let action = format!("set_{field}");
        let page = gq.save(&root, &[("conf_action", action.as_str()), (field, line)]).await;
        assert!(page.body.contains(refusal), "{line}: {}", page.body);
    }
    let config = gq.config().await;
    assert!(config.issue_kinds.is_empty() && config.issue_priorities.is_empty());
}

/// With no tracker to ask, every current entry counts as used: entries can
/// be added and renamed, none removed.
#[tokio::test]
async fn without_a_tracker_an_existing_entry_cannot_be_removed() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "set_issue_priorities"),
                ("issue_priorities", "urgent | Urgent\nhigh | High\nmedium | Medium"),
            ],
        )
        .await;
    assert!(page.body.contains("priority &quot;low&quot;"), "{}", page.body);
    assert!(gq.config().await.issue_priorities.is_empty());
}

/// Through a real tracker: an entry an issue holds can't be removed, not
/// even by emptying the list back to defaults that lack it, until the issue
/// lets go of it.
#[cfg(feature = "tracker")]
#[tokio::test]
async fn an_entry_an_issue_holds_cannot_be_removed_until_the_issue_drops_it() {
    use gitquarry_i18n::Locale;
    use gitquarry_tracker::domain::issue::{self, IssueEdit, IssueFields};
    use std::sync::Arc;
    let f = gitquarry_test_support::tracker_fixture(&[]).await;
    gitquarry_test_support::user(&f.ctx, "root", true).await;
    // What an issue has is only told to whoever is shown them all.
    let maintainer = Some(gitquarry_core::auth::entities::Permission::Maintainer);
    let _ = gitquarry_core::domain::repo::set_permission(&f.ctx, &f.repo.uid, "root", maintainer, Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let root = Session::login(&app, "root").await;
    let save = |raw: &'static str| {
        let (app, root) = (app.clone(), &root);
        async move {
            root.post(
                &app,
                "/team/proj",
                &[("conf_action", "set_issue_kinds"), ("issue_kinds", raw)],
            )
            .await
        }
    };
    let page = save("bug | Bug\nfeature | Feature\ntask | Task\nchore | Chore").await;
    assert!(page.body.contains("task kinds updated."), "{}", page.body);
    let created = issue::create_with_fields(
        &f.tracker,
        &f.target,
        "Tidy",
        "b",
        "root",
        IssueFields {
            priority: None,
            kind: Some("chore"),
        },
        Locale::En,
    )
    .await
    .unwrap();

    let page = save("bug | Bug\nfeature | Feature").await;
    assert!(page.body.contains("kind &quot;chore&quot;"), "{}", page.body);
    let page = save("").await;
    assert!(page.body.contains("kind &quot;chore&quot;"), "{}", page.body);
    let page = save("bug | Bug\nchore | Chore").await;
    assert!(page.body.contains("task kinds updated."), "{}", page.body);

    let _ = issue::edit(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        created.number,
        IssueEdit {
            actor: "alice",
            title: "Tidy",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: None,
            fields: IssueFields::default(),
        },
        Locale::En,
    )
    .await
    .unwrap();
    let page = save("").await;
    assert!(page.body.contains("task kinds updated."), "{}", page.body);
    let (config, _) = f.repo.remote.get_repo_config().await.unwrap();
    assert!(config.issue_kinds.is_empty());
}
