use crate::server::{REPO, Server};

#[tokio::test(flavor = "multi_thread")]
async fn milestone_lifecycle_through_the_cli() {
    let server = Server::start_tracker().await;

    let created = server
        .gq(&[
            "milestone",
            "create",
            "-R",
            REPO,
            "--title",
            "v1.0",
            "--due-date",
            "2027-03-01",
            "--body",
            "First",
            "--json",
        ])
        .await;
    let created = created.ok().json();
    let n = created["number"].as_u64().unwrap().to_string();
    assert_eq!(created["due_date"], "2027-03-01");

    let dry = server
        .gq(&[
            "milestone",
            "create",
            "-R",
            REPO,
            "--title",
            "v2",
            "--dry-run",
            "--json",
        ])
        .await;
    dry.ok();
    let listed = server.gq(&["milestone", "list", "-R", REPO, "--json"]).await;
    assert_eq!(listed.ok().json()["items"].as_array().unwrap().len(), 1);
    assert!(
        server
            .gq(&["milestone", "list", "-R", REPO])
            .await
            .ok()
            .stdout
            .contains("v1.0")
    );

    let view = server.gq(&["milestone", "view", "-R", REPO, &n, "--json"]).await;
    let etag = view.ok().json()["etag"].as_str().unwrap().to_string();
    let edit = server
        .gq(&[
            "milestone",
            "edit",
            "-R",
            REPO,
            &n,
            "--due-date",
            "none",
            "--if-match",
            &etag,
            "--json",
        ])
        .await;
    assert!(edit.ok().json()["due_date"].is_null());
    let stale = server
        .gq(&[
            "milestone",
            "edit",
            "-R",
            REPO,
            &n,
            "--title",
            "x",
            "--if-match",
            &etag,
            "--json",
        ])
        .await;
    stale.exits(5);
    assert_eq!(stale.json()["error"]["code"], "edit_conflict");

    let closed = server.gq(&["milestone", "close", "-R", REPO, &n, "--json"]).await;
    assert_eq!(closed.ok().json()["status"], "closed");
    let open = server.gq(&["milestone", "list", "-R", REPO, "--json"]).await;
    assert!(open.ok().json()["items"].as_array().unwrap().is_empty());
    let reopened = server.gq(&["milestone", "reopen", "-R", REPO, &n, "--json"]).await;
    assert_eq!(reopened.ok().json()["status"], "open");
    server.gq(&["milestone", "view", "-R", REPO, "99"]).await.exits(4);
}
