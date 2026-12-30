use crate::server::{REPO, Server};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn the_rules_are_viewed_and_changed() {
    let server = Server::start().await;
    let token = server.rules_token().await;
    let edit = [
        "rules",
        "edit",
        "-R",
        REPO,
        "--protected-branches",
        "main",
        "--reviewers",
        "alice",
        "--lfs-max-blob-size",
        "50M",
        "--topics",
        "cli, rust",
        "--template",
        "true",
    ];
    let dry = server.gq_as(&token, &[&edit[..], &["--dry-run"]].concat()).await;
    let shown = &dry.ok().stdout;
    assert!(
        shown.starts_with("Dry run, nothing changed. Would update the rules of"),
        "{shown}"
    );
    assert!(shown.contains("Topics:             cli, rust"), "{shown}");
    let view = ["rules", "view", "-R", REPO, "--json"];
    assert_eq!(
        server.gq_as(&token, &view).await.ok().json()["protected_branches"],
        json!([])
    );

    server.gq_as(&token, &edit).await.ok();
    let rules = server.gq_as(&token, &view).await.ok().json();
    assert_eq!(rules["protected_branches"], json!(["main"]));
    assert_eq!(rules["required_reviewers"], json!(["alice"]));
    assert_eq!(rules["topics"], json!(["cli", "rust"]));
    assert_eq!(
        (&rules["lfs_max_blob_size"], &rules["is_template"]),
        (&json!("50M"), &json!(true))
    );

    let clear = ["rules", "edit", "-R", REPO, "--topics", "", "--lfs-max-blob-size", ""];
    server.gq_as(&token, &clear).await.ok();
    let rules = server.gq_as(&token, &view).await.ok().json();
    assert_eq!(
        (&rules["topics"], &rules["lfs_max_blob_size"]),
        (&json!([]), &json!(null))
    );
    assert_eq!(rules["protected_branches"], json!(["main"]));

    server.gq_as(&token, &["rules", "edit", "-R", REPO]).await.exits(2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_default_branch_is_changed_to_one_the_repo_has() {
    let server = Server::start().await;
    let token = server.rules_token().await;
    let set = async |branch: &str| {
        server
            .gq_as(&token, &["rules", "default-branch", "-R", REPO, branch, "--json"])
            .await
    };
    let none = set("nowhere").await;
    assert_ne!(none.code, 0, "{}", none.stdout);
    assert_eq!(none.json()["error"]["code"], "invalid_parameter");
    assert_eq!(set("feature").await.ok().json()["default_branch"], "feature");
    let repo = server.gq(&["repo", "view", REPO, "--json"]).await;
    assert_eq!(repo.ok().json()["default_branch"], "feature");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_without_rules_write_is_told_what_it_lacks() {
    let server = Server::start().await;
    let refused = server.gq(&["rules", "view", "-R", REPO, "--json"]).await;
    refused.exits(3);
    let error = &refused.json()["error"];
    assert!(error["message"].as_str().unwrap().contains("rules:write"), "{error}");
}
