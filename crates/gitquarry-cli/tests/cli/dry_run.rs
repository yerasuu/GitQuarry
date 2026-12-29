//! The human report of a `--dry-run` says what would be done, never that it
//! was.

use crate::server::{REPO, Server};
use gitquarry_core::auth::entities::ApiScope;

async fn says(server: &Server, token: &str, args: &[&str], start: &str) {
    let mut args = args.to_vec();
    args.push("--dry-run");
    let run = server.gq_as(token, &args).await;
    let expected = format!("Dry run, nothing changed. {start}");
    assert!(run.ok().stdout.starts_with(&expected), "{args:?}: {}", run.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_merge_request_release_and_token_writes_say_what_they_would_do() {
    let server = Server::start().await;
    let token = server.token.as_str();

    says(&server, token, &["repo", "create", "tools"], "Would create alice/tools").await;
    says(
        &server,
        token,
        &["repo", "fork", REPO, "--name", "copy"],
        "Would fork into alice/copy",
    )
    .await;
    says(
        &server,
        token,
        &["repo", "edit", REPO, "--description", "x"],
        "Would update alice/proj",
    )
    .await;

    let mr = ["mr", "create", "-R", REPO, "--source", "feature", "--target", "main"];
    says(&server, token, &mr, "Would open:").await;
    server.gq(&mr).await.ok();
    says(
        &server,
        token,
        &["mr", "edit", "-R", REPO, "1", "--title", "x"],
        "Would update:",
    )
    .await;
    says(&server, token, &["mr", "draft", "-R", REPO, "1"], "Would mark draft:").await;
    says(&server, token, &["mr", "close", "-R", REPO, "1"], "Would close:").await;

    let release = ["release", "create", "-R", REPO, "v1.0", "--target", "main"];
    says(&server, token, &release, "Would create (with its tag)").await;
    server.gq(&release).await.ok();
    says(
        &server,
        token,
        &["release", "edit", "-R", REPO, "v1.0", "--title", "x"],
        "Would update",
    )
    .await;
    says(
        &server,
        token,
        &["release", "delete", "-R", REPO, "v1.0"],
        "Would delete release v1.0",
    )
    .await;

    says(
        &server,
        token,
        &["token", "add-repo", REPO],
        "Would leave the token naming 1 of ",
    )
    .await;
    says(&server, token, &["token", "renew", "--days", "7"], "Would set token ").await;
    says(&server, token, &["token", "revoke"], "Would revoke token ").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn user_and_group_writes_say_what_they_would_do() {
    let server = Server::start().await;
    gitquarry_test_support::user(&server.ctx, "bob", false).await;
    let admin = server
        .account_token("alice", &[ApiScope::AccountWrite, ApiScope::AdminWrite])
        .await;

    let listed = server.gq_as(&admin, &["token", "list", "--json"]).await;
    let items = listed.ok().json()["items"].as_array().unwrap().clone();
    let itself = items.iter().find(|token| token["current"] == true).unwrap();
    let uid = itself["uid"].as_str().unwrap().to_string();
    says(
        &server,
        &admin,
        &["token", "edit", &uid, "--label", "ci"],
        "Would leave token ",
    )
    .await;
    says(&server, &admin, &["user", "create", "carol"], "Would create user carol").await;
    says(
        &server,
        &admin,
        &["user", "edit", "bob", "--storage-quota", "1000"],
        "Would update user bob",
    )
    .await;
    says(&server, &admin, &["user", "delete", "bob"], "Would delete user bob").await;

    says(&server, &admin, &["group", "create", "team"], "Would create group team").await;
    server.gq_as(&admin, &["group", "create", "team"]).await.ok();
    says(
        &server,
        &admin,
        &["group", "edit", "team", "--description", "x"],
        "Would update group team",
    )
    .await;
    let owner = server.groups_token("alice").await;
    let add = ["group", "member", "add", "team", "bob", "--role", "developer"];
    says(&server, &owner, &add, "Would update group team").await;
    says(&server, &admin, &["group", "delete", "team"], "Would delete group team").await;
}
