use crate::server::{REPO, Server};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn the_tracker_settings_are_viewed_and_changed() {
    let server = Server::start_tracker().await;
    let token = server.tracker_lists_token().await;
    let edit = [
        "tracker-settings",
        "edit",
        "-R",
        REPO,
        "--label",
        "area: ui:#00ff00",
        "--label",
        "bug:#ff0000",
        "--state",
        "open | Open",
        "--state",
        "qa | In QA",
        "--state",
        "closed | Closed | terminal",
        "--kind",
        "epic | Epic | 1",
        "--kind",
        "task | Task",
    ];
    let dry = server.gq_as(&token, &[&edit[..], &["--dry-run"]].concat()).await;
    let shown = &dry.ok().stdout;
    assert!(
        shown.starts_with("Dry run, nothing changed. Would update the tracker settings of"),
        "{shown}"
    );
    for line in [
        "area: ui:#00ff00",
        "qa | In QA",
        "closed | Closed | terminal",
        "epic | Epic | 1",
    ] {
        assert!(shown.contains(&format!("  {line}\n")), "{line}: {shown}");
    }
    let view = ["tracker-settings", "view", "-R", REPO, "--json"];
    let before = server.gq_as(&token, &view).await.ok().json();
    assert_eq!(before["labels"], json!([]));

    server.gq_as(&token, &edit).await.ok();
    let after = server.gq_as(&token, &view).await.ok().json();
    assert_eq!(after["labels"][0], json!({ "name": "area: ui", "color": "#00ff00" }));
    assert_eq!(
        after["states"][1],
        json!({ "id": "qa", "name": "In QA", "terminal": false })
    );
    assert_eq!(
        after["kinds"][1],
        json!({ "id": "task", "name": "Task", "level": null })
    );
    assert_eq!(after["priorities"], before["priorities"]);

    let only_settings = server.tracker_settings_token().await;
    let refused = server.gq_as(&only_settings, &[&edit[..], &["--json"]].concat()).await;
    let error = refused.exits(3).json()["error"]["message"].to_string();
    assert!(error.contains("confidential_issues:write"), "{error}");

    let clear = ["tracker-settings", "edit", "-R", REPO, "--label", "", "--if-match"];
    let stale = [&clear[..], &[before["etag"].as_str().unwrap()]].concat();
    server.gq_as(&token, &stale).await.exits(5);
    let current = [&clear[..], &[after["etag"].as_str().unwrap()]].concat();
    server.gq_as(&token, &current).await.ok();
    assert_eq!(server.gq_as(&token, &view).await.ok().json()["labels"], json!([]));

    for wrong in [
        &[][..],
        &["--label", "bug"],
        &["--state", "open"],
        &["--state", "open | Open | closed"],
        &["--priority", "a | A | 1"],
        &["--kind", "a | A | first"],
    ] {
        let args = [&["tracker-settings", "edit", "-R", REPO][..], wrong].concat();
        server.gq_as(&token, &args).await.exits(2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_board_columns_are_managed() {
    let server = Server::start_tracker().await;
    let token = server.tracker_settings_token().await;
    let run = async |args: &[&str]| {
        let args = [&["board"][..], args, &["-R", REPO, "--json"]].concat();
        server.gq_as(&token, &args).await
    };
    let add = ["add-column", "--name", "Blocked", "--state", "open", "--wip-limit", "3"];
    let added = run(&add).await.ok().json();
    let blocked = json!({ "index": 4, "name": "Blocked", "bound_state": "open", "wip_limit": 3 });
    assert_eq!(added["columns"][4], blocked);
    let seen = run(&["columns"]).await.ok().json();
    let version = seen["etag"].as_str().unwrap();

    let edit = [
        "edit-column",
        "4",
        "--state",
        "",
        "--wip-limit",
        "",
        "--position",
        "0",
        "--if-match",
        version,
    ];
    let edited = run(&edit).await.ok().json();
    let first = json!({ "index": 0, "name": "Blocked", "bound_state": null, "wip_limit": null });
    assert_eq!(edited["columns"][0], first);
    run(&edit).await.exits(5);
    run(&["edit-column", "0"]).await.exits(2);
    run(&["edit-column", "0", "--wip-limit", "many"]).await.exits(2);

    run(&["remove-column", "0"]).await.exits(2);
    run(&["remove-column", "0", "--dry-run"]).await.ok();
    let left = run(&["remove-column", "0", "--yes"]).await.ok().json();
    assert_eq!(left["columns"][0]["name"], "To do");
    assert_eq!(left["columns"].as_array().unwrap().len(), 4);
    let shown = server.gq_as(&token, &["board", "columns", "-R", REPO]).await;
    assert!(shown.ok().stdout.contains("To do"), "{}", shown.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_without_tracker_settings_write_is_told_what_it_lacks() {
    let server = Server::start_tracker().await;
    for args in [["tracker-settings", "view"], ["board", "columns"]] {
        let refused = server.gq(&[&args[..], &["-R", REPO, "--json"]].concat()).await;
        refused.exits(3);
        let error = &refused.json()["error"];
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("tracker_settings:write"), "{error}");
    }
}
