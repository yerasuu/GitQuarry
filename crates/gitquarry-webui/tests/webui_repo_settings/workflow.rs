use crate::support::*;
use gitquarry_wire::tracker::Viewer;

#[tokio::test]
async fn workflow_form_shows_the_default_pair_until_saved() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_workflow"), Some(&root)).await.body;
    assert!(html.contains(r#"value="set_workflow_states""#), "{html}");
    assert!(html.contains("open | Open\nclosed | Closed | terminal"), "{html}");
}

#[tokio::test]
async fn a_maintainer_saves_a_workflow_and_the_form_shows_it() {
    let gq = Instance::new().await;
    gq.user_with_perm("mia", gitquarry_core::auth::entities::Permission::Maintainer)
        .await;
    let mia = gq.login("mia").await;
    let page = gq
        .save(
            &mia,
            &[
                ("conf_action", "set_workflow_states"),
                (
                    "workflow_states",
                    "open | To do\ndoing | In progress\nclosed | Done | terminal",
                ),
            ],
        )
        .await;
    assert!(page.body.contains("task workflow updated."), "{}", page.body);
    let ids: Vec<_> = gq.config().await.workflow_states.into_iter().map(|s| s.id).collect();
    assert_eq!(ids, ["open", "doing", "closed"]);

    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_workflow"), Some(&root)).await.body;
    assert!(html.contains("doing | In progress"), "{html}");
}

#[tokio::test]
async fn a_developer_cannot_save_the_workflow() {
    let gq = Instance::new().await;
    gq.user_with_perm("dev", gitquarry_core::auth::entities::Permission::Developer)
        .await;
    let dev = gq.login("dev").await;
    gq.save(
        &dev,
        &[
            ("conf_action", "set_workflow_states"),
            ("workflow_states", "todo | To do\ndone | Done | terminal"),
        ],
    )
    .await;
    assert!(gq.config().await.workflow_states.is_empty());
}

#[tokio::test]
async fn a_rejected_workflow_keeps_what_was_typed_and_says_why() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "set_workflow_states"),
                ("workflow_states", "open | Open\ndoing | Doing"),
            ],
        )
        .await;
    assert!(
        page.body
            .contains("needs at least one open state and one terminal state"),
        "{}",
        page.body
    );
    assert!(page.body.contains("doing | Doing"), "{}", page.body);
    assert!(gq.config().await.workflow_states.is_empty());
}

/// With no tracker to ask which states issues are in, every existing state
/// counts as used: new ones can be added, none removed.
#[tokio::test]
async fn without_a_tracker_an_existing_state_cannot_be_removed() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "set_workflow_states"),
                ("workflow_states", "todo | To do\nclosed | Closed | terminal"),
            ],
        )
        .await;
    assert!(page.body.contains("state &quot;open&quot;"), "{}", page.body);
    assert!(gq.config().await.workflow_states.is_empty());

    gq.save(
        &root,
        &[
            ("conf_action", "set_workflow_states"),
            (
                "workflow_states",
                "open | Open\ntodo | To do\nclosed | Closed | terminal",
            ),
        ],
    )
    .await;
    assert_eq!(gq.config().await.workflow_states.len(), 3);
}

/// Through a real tracker: deleting a state is refused while an issue is in
/// it, and allowed once the issue has moved on.
#[cfg(feature = "tracker")]
#[tokio::test]
async fn a_state_an_issue_is_in_cannot_be_deleted_until_the_issue_moves() {
    use gitquarry_i18n::Locale;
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
    let issue = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Bug", "b", "root")
        .await
        .unwrap();
    let save = |raw: &'static str| {
        let (app, root) = (app.clone(), &root);
        async move {
            root.post(
                &app,
                "/team/proj",
                &[("conf_action", "set_workflow_states"), ("workflow_states", raw)],
            )
            .await
        }
    };

    let page = save("todo | To do\nclosed | Closed | terminal").await;
    assert!(page.body.contains("state &quot;open&quot;"), "{}", page.body);

    let _ = gitquarry_tracker::domain::issue::close(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        issue.number,
        "tester",
        Locale::En,
    )
    .await
    .unwrap();
    let page = save("todo | To do\nclosed | Closed | terminal").await;
    assert!(page.body.contains("task workflow updated."), "{}", page.body);
    let (config, _) = f.repo.remote.get_repo_config().await.unwrap();
    assert_eq!(config.workflow_states[0].id, "todo");

    let page = save("todo | To do\nclosed | Closed\nwont-fix | Won't fix | terminal").await;
    assert!(page.body.contains("state &quot;closed&quot;"), "{}", page.body);
}
