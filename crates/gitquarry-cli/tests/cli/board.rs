use crate::server::{REPO, Server};
use gitquarry_core::auth::entities::ApiScope;
use gitquarry_core::tracker_client;
use gitquarry_test_support::blank_board;
use gitquarry_wire::tracker::Viewer;

#[tokio::test(flavor = "multi_thread")]
async fn board_cards_through_the_cli() {
    let server = Server::start_tracker().await;
    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let link = server.ctx.tracker.as_ref().unwrap();
    blank_board(&server.ctx, &uid).await;
    for name in ["Todo", "Doing"] {
        assert!(
            tracker_client::add_board_column(link, &uid, &Viewer::public(), name)
                .await
                .unwrap()
        );
    }
    let issue = server
        .gq(&["issue", "create", "-R", REPO, "--title", "Card me", "--json"])
        .await;
    let n = issue.ok().json()["number"].as_u64().unwrap().to_string();

    let empty = server.gq(&["board", "show", "-R", REPO, "--json"]).await;
    assert_eq!(empty.ok().json()["columns"].as_array().unwrap().len(), 2);

    server
        .gq(&[
            "board",
            "add-card",
            "-R",
            REPO,
            "--column",
            "0",
            "--issue",
            &n,
            "--dry-run",
        ])
        .await
        .ok();
    let added = server
        .gq(&[
            "board", "add-card", "-R", REPO, "--column", "0", "--issue", &n, "--json",
        ])
        .await;
    let card = added.ok().json()["columns"][0]["cards"][0]["id"]
        .as_u64()
        .unwrap()
        .to_string();
    server
        .gq(&["board", "add-card", "-R", REPO, "--column", "0", "--note", "remember"])
        .await
        .ok();
    server
        .gq(&["board", "add-card", "-R", REPO, "--column", "0"])
        .await
        .exits(2);

    let moved = server
        .gq(&[
            "board",
            "move-card",
            "-R",
            REPO,
            &card,
            "--column",
            "1",
            "--position",
            "0",
            "--json",
        ])
        .await;
    assert_eq!(
        moved.ok().json()["columns"][1]["cards"][0]["number"],
        n.parse::<u64>().unwrap()
    );
    let shown = server.gq(&["board", "show", "-R", REPO]).await;
    assert!(shown.ok().stdout.contains("issue #"), "{}", shown.stdout);

    server.gq(&["board", "remove-card", "-R", REPO, &card]).await.exits(2);
    let removed = server
        .gq(&["board", "remove-card", "-R", REPO, &card, "--yes", "--json"])
        .await;
    assert!(
        removed.ok().json()["columns"][1]["cards"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    server
        .gq(&["board", "move-card", "-R", REPO, "9999", "--column", "0"])
        .await
        .exits(4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_request_card_without_a_number_shows_as_one() {
    let server = Server::start_tracker().await;
    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let link = server.ctx.tracker.as_ref().unwrap();
    blank_board(&server.ctx, &uid).await;
    assert!(
        tracker_client::add_board_column(link, &uid, &Viewer::public(), "Todo")
            .await
            .unwrap()
    );
    let opened = server
        .gq(&[
            "mr", "create", "-R", REPO, "--source", "feature", "--target", "main", "--title", "t", "--json",
        ])
        .await;
    let mr = opened.ok().json()["number"].as_u64().unwrap().to_string();
    let added = server
        .gq(&["board", "add-card", "-R", REPO, "--column", "0", "--mr", &mr])
        .await;
    assert!(
        added.ok().stdout.contains(&format!("merge request !{mr}")),
        "{}",
        added.stdout
    );

    let scopes = [ApiScope::TrackerRead, ApiScope::RepoRead];
    let confined = server.token_with(&[REPO], &scopes, &["src"]).await;
    let shown = server.gq_as(&confined, &["board", "show", "-R", REPO]).await;
    let shown = &shown.ok().stdout;
    assert!(shown.contains(": merge request") && !shown.contains('!'), "{shown}");
}
