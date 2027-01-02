use crate::server::{REPO, Server};
use s3db::{Cas, Collection};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread")]
async fn time_is_logged_listed_edited_and_deleted() {
    let server = Server::start_tracker().await;
    server
        .gq(&["issue", "create", "-R", REPO, "--title", "Crash"])
        .await
        .ok();
    let add = ["issue", "time", "add", "-R", REPO, "1"];

    for (written, minutes) in [("1h30m", 90), ("2h", 120), ("1.5h", 90), ("1,25h", 75), ("90m", 90)] {
        let dry = server.gq(&[&add[..], &[written, "--dry-run", "--json"]].concat()).await;
        assert_eq!(dry.ok().json()["minutes"], minutes, "{written}");
    }

    let logged = server
        .gq(&[&add[..], &["1h30m", "--note", "first\nlook", "--json"]].concat())
        .await;
    let logged = logged.ok().json();
    // Without --date it is today in UTC, as the server's own stamp says.
    let today = &logged["created_at"].as_str().unwrap()[..10];
    assert_eq!(logged["day"], today, "{logged}");
    let id = logged["id"].as_str().unwrap();
    let dated = server.gq(&[&add[..], &["45m", "--date", "2026-01-31"]].concat()).await;
    assert!(
        dated.ok().stdout.contains("Logged 45m on #1 for 2026-01-31"),
        "{}",
        dated.stdout
    );

    let edit = ["issue", "time", "edit", "-R", REPO, "1", id];
    server.gq(&edit).await.exits(2);
    let edited = server.gq(&[&edit[..], &["--time", "2h"]].concat()).await;
    assert!(edited.ok().stdout.contains("Updated 2h on #1"), "{}", edited.stdout);

    server
        .gq(&["issue", "edit", "-R", REPO, "1", "--time-estimate", "8h"])
        .await
        .ok();
    let listed = server.gq(&["issue", "time", "list", "-R", REPO, "1"]).await;
    let listed = &listed.ok().stdout;
    assert!(listed.starts_with("Spent: 2h45m   Estimated: 8h\n"), "{listed}");
    assert!(listed.contains("first look"), "{listed}");
    let all = server
        .gq(&[
            "issue", "time", "list", "-R", REPO, "1", "--limit", "1", "--all", "--json",
        ])
        .await;
    assert_eq!(all.ok().json()["items"].as_array().unwrap().len(), 2);

    let view = server.gq(&["issue", "view", "-R", REPO, "1"]).await;
    assert!(
        view.ok().stdout.contains("Time spent: 2h45m   Estimated: 8h"),
        "{}",
        view.stdout
    );
    let view = server.gq(&["issue", "view", "-R", REPO, "1", "--json"]).await;
    let view = view.ok().json();
    assert_eq!(
        (&view["time_spent"], &view["time_estimate"]),
        (&json!(165), &json!(480))
    );

    let delete = ["issue", "time", "delete", "-R", REPO, "1", id];
    server.gq(&delete).await.exits(2);
    server.gq(&[&delete[..], &["--yes"]].concat()).await.ok();
    server
        .gq(&["issue", "edit", "-R", REPO, "1", "--time-estimate", "none"])
        .await
        .ok();
    let left = server.gq(&["issue", "time", "list", "-R", REPO, "1", "--json"]).await;
    let left = left.ok().json();
    assert_eq!(
        (&left["time_spent"], &left["time_estimate"]),
        (&json!(45), &Value::Null)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_entry_is_deleted_by_its_id_and_called_so() {
    let server = Server::start_tracker().await;
    server
        .gq(&["issue", "create", "-R", REPO, "--title", "Crash"])
        .await
        .ok();
    let resolved = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let entries = Collection::new_owned(format!("repos/{}/issue-time", resolved.uid)).without_history();
    let id = format!("{:032}-0123abcd", 5);
    let (backend, name) = (server.ctx.backend(), format!("1-{id}"));
    let put = entries.put(backend.as_ref(), &server.ctx.cipher, &name, &"not an entry", None);
    assert_eq!(put.await.unwrap(), Cas::Ok);

    let deleted = server
        .gq(&["issue", "time", "delete", "-R", REPO, "1", &id, "--yes"])
        .await;
    let told = format!("Deleted a damaged entry on #1 (entry {id})");
    assert!(deleted.ok().stdout.contains(&told), "{}", deleted.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_milestone_is_shown_with_the_time_of_its_issues() {
    let server = Server::start_tracker().await;
    server
        .gq(&["milestone", "create", "-R", REPO, "--title", "v1"])
        .await
        .ok();
    for title in ["estimated", "not estimated"] {
        server.gq(&["issue", "create", "-R", REPO, "--title", title]).await.ok();
    }
    for number in ["1", "2"] {
        server
            .gq(&["issue", "edit", "-R", REPO, number, "--milestone", "1"])
            .await
            .ok();
        server
            .gq(&["issue", "time", "add", "-R", REPO, number, "30m"])
            .await
            .ok();
    }
    server
        .gq(&["issue", "edit", "-R", REPO, "1", "--time-estimate", "2h"])
        .await
        .ok();

    let view = server.gq(&["milestone", "view", "-R", REPO, "1"]).await;
    let line = "Time spent: 1h   Estimated: 2h   Issues without an estimate: 1";
    assert!(view.ok().stdout.contains(line), "{}", view.stdout);
}
