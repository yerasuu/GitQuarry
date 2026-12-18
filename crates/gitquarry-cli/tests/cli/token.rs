use crate::server::{REPO, Server};
use gitquarry_core::storage::entities::Visibility;

#[tokio::test(flavor = "multi_thread")]
async fn add_a_repo_the_token_created() {
    let server = Server::start().await;
    server.gq(&["repo", "create", "tools", "--json"]).await.ok();

    let dry = server
        .gq(&[
            "token",
            "add-repo",
            "alice/tools",
            "--ceiling",
            "developer",
            "--dry-run",
            "--json",
        ])
        .await;
    dry.ok();
    assert_eq!(dry.json()["repos"][0]["added"], true);
    assert_eq!(dry.json()["repos"][0]["ceiling"], "developer");
    server.gq(&["repo", "view", "alice/tools"]).await.exits(4);

    let added = server.gq(&["token", "add-repo", "alice/tools", "--json"]).await;
    added.ok();
    let body = added.json();
    assert_eq!(body["repos"][0]["repo"], "alice/tools");
    assert_eq!(body["repos"][0]["ceiling"], "owner");
    assert_eq!(body["repos"][0]["added"], true);
    assert_eq!(body["named"], 2);
    server.gq(&["repo", "view", "alice/tools"]).await.ok();

    let human = server.gq(&["token", "add-repo", "alice/tools"]).await;
    human.ok();
    assert!(human.stdout.contains("already named"), "{}", human.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn adding_a_named_repo_again_changes_nothing() {
    let server = Server::start().await;
    let again = server
        .gq(&["token", "add-repo", REPO, "--ceiling", "reporter", "--json"])
        .await;
    again.ok();
    assert_eq!(again.json()["repos"][0]["added"], false);
    assert_eq!(again.json()["repos"][0]["ceiling"], "owner");
    assert_eq!(again.json()["named"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repo_the_token_did_not_create_is_not_found() {
    let server = Server::start().await;
    gitquarry_core::domain::repo::create(&server.ctx, "alice/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();

    let foreign = server.gq(&["token", "add-repo", "alice/other", "--json"]).await;
    foreign.exits(4);
    assert_eq!(foreign.json()["error"]["status"], 404);
    let missing = server.gq(&["token", "add-repo", "alice/nothing", "--json"]).await;
    missing.exits(4);
    assert_eq!(missing.json()["error"], foreign.json()["error"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn more_than_the_per_request_cap_is_refused() {
    let server = Server::start().await;
    let names: Vec<String> = (0..33).map(|i| format!("alice/r{i}")).collect();
    let mut args = vec!["token", "add-repo", "--json"];
    args.extend(names.iter().map(String::as_str));
    let run = server.gq(&args).await;
    run.exits(1);
    assert_eq!(run.json()["error"]["code"], "invalid_parameter");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_audit_lists_what_the_token_did() {
    let server = Server::start().await;
    server.gq(&["repo", "create", "tools", "--json"]).await.ok();
    server.gq(&["token", "add-repo", "alice/tools", "--json"]).await.ok();

    let all = server.gq(&["token", "audit", "--limit", "1", "--all", "--json"]).await;
    all.ok();
    let body = all.json();
    let actions: Vec<_> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| (event["action"].as_str().unwrap(), event["repo"].as_str().unwrap()))
        .collect();
    assert_eq!(
        actions,
        [("pat.add_repo", "alice/tools"), ("repo.create", "alice/tools")]
    );
    assert_eq!(body["next_cursor"], serde_json::Value::Null);

    let filtered = server
        .gq(&[
            "token",
            "audit",
            "--action",
            "repo.create",
            "--since",
            "2000-01-01T00:00:00Z",
            "--json",
        ])
        .await;
    filtered.ok();
    assert_eq!(filtered.json()["items"].as_array().unwrap().len(), 1);

    let human = server.gq(&["token", "audit"]).await;
    human.ok();
    assert!(human.stdout.contains("ACTION"), "{}", human.stdout);
    assert!(human.stdout.contains("pat.add_repo"), "{}", human.stdout);

    server
        .gq(&["token", "audit", "--since", "yesterday", "--json"])
        .await
        .exits(1);
}
