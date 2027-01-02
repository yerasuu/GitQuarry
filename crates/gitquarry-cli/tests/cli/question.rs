use crate::server::{REPO, Server};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_asked_listed_and_answered_by_who_was_asked() {
    let server = Server::start_tracker().await;
    server
        .gq(&["issue", "create", "-R", REPO, "--title", "Crash"])
        .await
        .ok();
    let bob = server.reporter_token("bob").await;
    let ask = ["issue", "ask", "-R", REPO, "1", "--to", "bob", "Which version?"];
    let escaped = ["issue", "ask", "-R", REPO, "1", "--to", "bob", "\u{1b}[2J"];
    server.gq(&escaped).await.exits(1);

    let dry = server.gq(&[&ask[..], &["--dry-run"]].concat()).await;
    assert!(dry.ok().stdout.contains("Would ask"), "{}", dry.stdout);
    let asked = server.gq(&[&ask[..], &["--json"]].concat()).await;
    let id = asked.ok().json()["id"].as_str().unwrap().to_string();

    let listed = server.gq_as(&bob, &["issue", "questions", "-R", REPO, "--mine"]).await;
    let listed = &listed.ok().stdout;
    assert!(listed.contains(&id) && listed.contains("alice asked bob"), "{listed}");
    assert!(listed.contains("[open]"), "{listed}");
    let mine = server.gq(&["issue", "questions", "-R", REPO, "--mine", "--json"]).await;
    assert_eq!(mine.ok().json()["items"], json!([]));

    let not_asked = server.gq(&["issue", "answer", "-R", REPO, "1", &id, "me"]).await;
    not_asked.exits(3);
    let env = [("GQ_HOST", server.url.as_str()), ("GQ_TOKEN", bob.as_str())];
    let answered = server
        .gq_with(
            &["issue", "answer", "-R", REPO, "1", &id, "-"],
            &env,
            Some(b"17.1\non arm64"),
        )
        .await;
    assert!(answered.ok().stdout.contains("Answered"), "{}", answered.stdout);

    let shown = server.gq(&["issue", "questions", "-R", REPO, "1"]).await;
    assert!(shown.ok().stdout.contains("    17.1\n    on arm64"), "{}", shown.stdout);
    let open = server
        .gq(&["issue", "questions", "-R", REPO, "--state", "open", "--json"])
        .await;
    assert_eq!(open.ok().json()["items"], json!([]));
}
