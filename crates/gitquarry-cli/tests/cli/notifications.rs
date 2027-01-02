use crate::server::{REPO, Server};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use serde_json::{Value, json};
use std::time::Duration;

/// Waits for `token`'s owner to have `wanted` unread: the tracker tells people after
/// it answered the write.
async fn unread(server: &Server, token: &str, wanted: u64) -> Value {
    let mut listed = Value::Null;
    for _ in 0..200 {
        listed = server
            .gq_as(token, &["notifications", "list", "--json"])
            .await
            .ok()
            .json();
        if listed["unread"] == wanted {
            return listed;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never {wanted} unread: {listed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_mentions_somebody_is_listed_and_marked_as_read() {
    let server = Server::start_tracker().await;
    let bob = server.reporter_token("bob").await;
    let list = server.gq_as(&bob, &["notifications", "list"]).await;
    assert!(list.ok().stdout.starts_with("Unread: 0\n"), "{}", list.stdout);
    for title in ["Crash", "Typo"] {
        let create = ["issue", "create", "-R", REPO, "--title", title, "--body", "@bob"];
        server.gq(&create).await.ok();
    }
    let listed = unread(&server, &bob, 2).await;
    assert_eq!(listed["items"][0]["reason"], "mentioned", "{listed}");
    let list = server.gq_as(&bob, &["notifications", "list", "--limit", "1"]).await;
    let first = &list.ok().stdout;
    assert!(first.starts_with("Unread: 2\n"), "{first}");
    assert!(first.contains(&format!("{REPO}#")), "{first}");

    let one = format!("{REPO}#1");
    let dry = server.gq_as(&bob, &["notifications", "read", &one, "--dry-run"]).await;
    assert_eq!(dry.ok().stdout, "Dry run, nothing changed. Would mark 1 as read\n");
    let missing = format!("{REPO}#9");
    let read = server.gq_as(&bob, &["notifications", "read", &one, &missing]).await;
    assert_eq!(read.ok().stdout, "Marked 1 as read\n");
    let left = server
        .gq_as(&bob, &["notifications", "list", "--unread", "--json"])
        .await;
    let left = left.ok().json();
    assert_eq!(left["items"].as_array().unwrap().len(), 1, "{left}");
    assert_eq!(left["items"][0]["issue"], 2, "{left}");
    let read = server.gq_as(&bob, &["notifications", "read", "--all", "--json"]).await;
    assert_eq!(read.ok().json(), json!({ "marked": 1 }));
    unread(&server, &bob, 0).await;

    for wrong in [&["notifications", "read"][..], &["notifications", "read", "12"]] {
        server.gq_as(&bob, wrong).await.exits(2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_issue_is_subscribed_to_muted_and_left() {
    let server = Server::start_tracker().await;
    let bob = server.reporter_token("bob").await;
    server
        .gq(&["issue", "create", "-R", REPO, "--title", "Crash"])
        .await
        .ok();
    let state = async || {
        let shown = server
            .gq_as(&bob, &["issue", "subscription", "-R", REPO, "1", "--json"])
            .await;
        shown.ok().json()["state"].as_str().unwrap().to_string()
    };
    assert_eq!(state().await, "default");
    let dry = server
        .gq_as(&bob, &["issue", "mute", "-R", REPO, "1", "--dry-run"])
        .await;
    assert!(
        dry.ok().stdout.starts_with("Dry run, nothing changed."),
        "{}",
        dry.stdout
    );
    assert_eq!(state().await, "default");
    for (command, expected) in [
        ("subscribe", "subscribed"),
        ("mute", "muted"),
        ("unsubscribe", "default"),
    ] {
        server.gq_as(&bob, &["issue", command, "-R", REPO, "1"]).await.ok();
        assert_eq!(state().await, expected);
        if command == "subscribe" {
            server
                .gq(&["issue", "comment", "add", "-R", REPO, "1", "--body", "news"])
                .await
                .ok();
            unread(&server, &bob, 1).await;
        }
    }
}

/// A token that isn't shown confidential issues isn't told that one mentioned its
/// owner.
#[tokio::test(flavor = "multi_thread")]
async fn a_confidential_issue_is_only_listed_with_the_permission() {
    let server = Server::start_tracker().await;
    let bob = server.reporter_token("bob").await;
    let writer = server.confidential_token(Level::Write).await;
    let levels = [
        (Subject::Contents, Level::Write),
        (Subject::Issues, Level::Write),
        (Subject::ConfidentialIssues, Level::Write),
    ];
    server.regrant(&writer, &levels).await;
    let create = [
        "issue",
        "create",
        "-R",
        REPO,
        "--title",
        "Leak",
        "--body",
        "@bob",
        "--confidential",
    ];
    server.gq_as(&writer, &create).await.ok();
    let edit = ["issue", "edit", "-R", REPO, "1", "--assignee", "bob"];
    server.gq_as(&writer, &edit).await.ok();
    server
        .gq(&["issue", "create", "-R", REPO, "--title", "Open", "--body", "@bob"])
        .await
        .ok();
    let listed = unread(&server, &bob, 1).await;
    assert_eq!(listed["items"][0]["title"], "Open", "{listed}");
    assert!(!listed.to_string().contains("Leak"), "{listed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_and_its_answer_are_listed_with_their_reason() {
    let server = Server::start_tracker().await;
    let (alice, bob) = (server.token.clone(), server.reporter_token("bob").await);
    server
        .gq(&["issue", "create", "-R", REPO, "--title", "Crash"])
        .await
        .ok();
    let ask = ["issue", "ask", "-R", REPO, "1", "--to", "bob", "Which?", "--json"];
    let asked = server.gq(&ask).await;
    let id = asked.ok().json()["id"].as_str().unwrap().to_string();
    let told = unread(&server, &bob, 1).await;
    assert_eq!(told["items"][0]["reason"], "asked", "{told}");
    let answer = ["issue", "answer", "-R", REPO, "1", &id, "This"];
    server.gq_as(&bob, &answer).await.ok();
    let told = unread(&server, &alice, 1).await;
    assert_eq!(told["items"][0]["reason"], "answered", "{told}");
}
