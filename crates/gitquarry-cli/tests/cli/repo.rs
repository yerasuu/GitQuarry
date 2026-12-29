use crate::server::{REPO, Server};

#[tokio::test(flavor = "multi_thread")]
async fn create_list_view_and_edit_a_repo() {
    let mut server = Server::start().await;

    let dry = server
        .gq(&[
            "repo",
            "create",
            "tools",
            "--description",
            "Shared tools",
            "--dry-run",
            "--json",
        ])
        .await;
    dry.ok();
    assert_eq!(dry.json()["full_name"], "alice/tools");
    assert!(dry.json()["uid"].is_null());
    assert!(server.ctx.resolve_repo("alice/tools").await.unwrap().is_none());

    let created = server
        .gq(&["repo", "create", "tools", "--description", "Shared tools", "--json"])
        .await;
    created.ok();
    assert_eq!(created.json()["full_name"], "alice/tools");
    assert_eq!(created.json()["visibility"], "private");

    let again = server.gq(&["repo", "create", "tools", "--json"]).await;
    again.exits(5);
    assert_eq!(again.json()["error"]["code"], "already_exists");
    assert_eq!(again.json()["error"]["status"], 409);

    // A created repo isn't added to the token that made it.
    server.token = server.token_for(&[REPO, "alice/tools"]).await;

    let list = server.gq(&["repo", "list", "--json"]).await;
    list.ok();
    let names: Vec<String> = list.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["full_name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"alice/tools".to_string()), "{names:?}");
    assert!(list.json()["next_cursor"].is_null());

    let paged = server.gq(&["repo", "list", "--limit", "1", "--json"]).await;
    paged.ok();
    assert_eq!(paged.json()["items"].as_array().unwrap().len(), 1);
    assert!(paged.json()["next_cursor"].is_string());
    let all = server.gq(&["repo", "list", "--limit", "1", "--all", "--json"]).await;
    all.ok();
    assert_eq!(all.json()["items"].as_array().unwrap().len(), 2);
    assert!(all.json()["next_cursor"].is_null());

    let edited = server
        .gq(&[
            "repo",
            "edit",
            "alice/tools",
            "--description",
            "Renamed tools",
            "--json",
        ])
        .await;
    edited.ok();
    assert_eq!(edited.json()["description"], "Renamed tools");

    let view = server.gq(&["repo", "view", "alice/tools"]).await;
    view.ok();
    assert!(view.stdout.contains("Renamed tools"), "{}", view.stdout);

    let by_env = server
        .gq_with(
            &["repo", "view", "--json"],
            &[("GQ_HOST", &server.url), ("GQ_TOKEN", &server.token), ("GQ_REPO", REPO)],
            None,
        )
        .await;
    by_env.ok();
    assert_eq!(by_env.json()["default_branch"], "main");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_edit_changes_nothing() {
    let server = Server::start().await;
    let dry = server
        .gq(&["repo", "edit", REPO, "--description", "changed", "--dry-run", "--json"])
        .await;
    dry.ok();
    assert_eq!(dry.json()["description"], "changed");
    let view = server.gq(&["repo", "view", REPO, "--json"]).await;
    assert_eq!(view.ok().json()["description"], "the project");
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_commands_find_the_uid_by_name_and_fork_through_it() {
    let server = Server::start().await;
    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;

    let view = server.gq(&["repo", "view", REPO, "--json"]).await;
    view.ok();
    assert_eq!(view.json()["uid"], uid.as_str());
    assert_eq!(view.json()["url"], format!("{}/_api/v1/repos/{uid}", server.url));
    assert_eq!(view.json()["can"], serde_json::json!(["read", "write", "admin"]));

    let fork = server
        .gq(&["repo", "fork", REPO, "--name", "proj-copy", "--json"])
        .await;
    fork.ok();
    assert_eq!(fork.json()["full_name"], "alice/proj-copy");
    let copy = server.ctx.resolve_repo("alice/proj-copy").await.unwrap().unwrap();
    assert_eq!(fork.json()["uid"], copy.uid.as_str());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repo_is_found_by_the_name_it_had_before_a_move() {
    let server = Server::start().await;
    let resolved = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let alice = gitquarry_core::domain::repo::resolve_owner_ref(&server.ctx, "alice")
        .await
        .unwrap()
        .unwrap();
    gitquarry_core::domain::repo::rename(
        &server.ctx,
        &resolved,
        REPO,
        "alice/renamed",
        alice,
        None,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap()
    .unwrap();

    let view = server.gq(&["repo", "view", REPO, "--json"]).await;

    view.ok();
    assert_eq!(view.json()["full_name"], "alice/renamed");
}

#[tokio::test(flavor = "multi_thread")]
async fn view_edit_and_fork_take_the_repo_with_the_flag_too() {
    let server = Server::start().await;

    let view = server.gq(&["repo", "view", "-R", REPO, "--json"]).await;
    assert_eq!(view.ok().json()["full_name"], REPO);
    let over_env = server
        .gq_with(
            &["repo", "view", "--repo", REPO, "--json"],
            &[
                ("GQ_HOST", &server.url),
                ("GQ_TOKEN", &server.token),
                ("GQ_REPO", "alice/nope"),
            ],
            None,
        )
        .await;
    assert_eq!(over_env.ok().json()["full_name"], REPO);

    let edited = server
        .gq(&["repo", "edit", "-R", REPO, "--description", "by flag", "--json"])
        .await;
    assert_eq!(edited.ok().json()["description"], "by flag");
    let fork = server
        .gq(&["repo", "fork", "-R", REPO, "--name", "flagged", "--json"])
        .await;
    assert_eq!(fork.ok().json()["full_name"], "alice/flagged");

    server.gq(&["repo", "view", REPO, "-R", REPO]).await.exits(2);
    server.gq(&["repo", "view"]).await.exits(2);
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_closes_a_repo_and_says_where_to_open_it() {
    let server = Server::start().await;
    server
        .gq(&["repo", "edit", REPO, "--visibility", "private", "--archived", "true"])
        .await
        .ok();
    for opening in [["--visibility", "public"], ["--archived", "false"]] {
        let run = server.gq(&["repo", "edit", REPO, opening[0], opening[1]]).await;
        run.exits(3);
        assert!(run.stderr.contains("on the web"), "{opening:?}: {}", run.stderr);
    }
    let repo = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let (config, _) = repo.remote.get_repo_config().await.unwrap();
    assert!(config.archived);
    assert_eq!(
        config.visibility,
        gitquarry_core::storage::entities::Visibility::Private
    );
}
