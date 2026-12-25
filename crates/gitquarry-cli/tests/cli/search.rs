use crate::server::{REPO, Server};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::merge_requests::{self, MergeRequestMeta};
use serde_json::Value;

fn full_names(body: &Value) -> Vec<&str> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["full_name"].as_str().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn search_repos_and_merge_requests_across_the_token() {
    let mut server = Server::start().await;
    gitquarry_core::domain::repo::create(&server.ctx, "alice/proj-two", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    server.token = server.token_for(&[REPO, "alice/proj-two"]).await;
    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let mr = MergeRequestMeta {
        number: 1,
        title: "Fix the login form".to_string(),
        ..MergeRequestMeta::default()
    };
    let _ = merge_requests::put_merge_request(server.ctx.backend().as_ref(), &server.ctx.cipher, &uid, &mr, None)
        .await
        .unwrap();

    let repos = server.gq(&["search", "proj", "--json"]).await;
    repos.ok();
    let repos = repos.json();
    let mut names = full_names(&repos);
    names.sort_unstable();
    assert_eq!(names, ["alice/proj", "alice/proj-two"]);

    let human = server.gq(&["search", "the project"]).await;
    human.ok();
    assert_eq!(human.stdout, "alice/proj  the project\n");

    let paged = server.gq(&["search", "proj", "--limit", "1", "--all", "--json"]).await;
    paged.ok();
    assert_eq!(full_names(&paged.json()).len(), 2);
    assert!(paged.json()["next_cursor"].is_null());

    let merges = server.gq(&["search", "LOGIN", "--type", "merges"]).await;
    merges.ok();
    assert_eq!(merges.stdout, "alice/proj!1  open  Fix the login form\n");
    let narrowed = server
        .gq(&["search", "#1", "-t", "merges", "-R", "alice/proj-two", "--json"])
        .await;
    narrowed.ok();
    assert!(narrowed.json()["items"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn search_code_needs_a_repo() {
    let server = Server::start().await;

    let code = server.gq(&["search", "needle", "--type", "code", "--repo", REPO]).await;
    code.ok();
    assert_eq!(code.stdout, "src/lib.rs:2:    43 // needle\n");

    server.gq(&["search", "needle", "--type", "code"]).await.exits(2);

    let missing = server
        .gq(&["search", "needle", "--type", "code", "--repo", "alice/nope", "--json"])
        .await;
    missing.exits(4);
    assert_eq!(missing.json()["error"]["code"], "not_found");

    let malformed = server.gq(&["search", "--json", "--", "-x"]).await;
    malformed.exits(1);
    assert_eq!(malformed.json()["error"]["code"], "invalid_parameter");
}
