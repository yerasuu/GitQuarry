use crate::server::{REPO, Server, comment_past_the_response_cap, review_past_the_response_cap};
use gitquarry_core::storage::merge_requests::{self, MergeRequestMeta};

#[tokio::test(flavor = "multi_thread")]
async fn open_discuss_and_merge_a_merge_request() {
    let server = Server::start().await;

    let created = server
        .gq(&[
            "mr",
            "create",
            "-R",
            REPO,
            "--source",
            "feature",
            "--target",
            "main",
            "--title",
            "Add extra",
            "--body",
            "Adds src/extra.rs",
            "--json",
        ])
        .await;
    created.ok();
    assert_eq!(created.json()["number"], 1);
    assert_eq!(created.json()["uid"], 1);
    assert_eq!(created.json()["status"], "open");

    let list = server.gq(&["mr", "list", "-R", REPO]).await;
    list.ok();
    assert!(
        list.stdout.contains("!1") && list.stdout.contains("Add extra"),
        "{}",
        list.stdout
    );
    let list = server
        .gq(&["mr", "list", "-R", REPO, "--status", "closed", "--json"])
        .await;
    assert!(list.ok().json()["items"].as_array().unwrap().is_empty());

    server
        .gq(&["mr", "comment", "-R", REPO, "1", "--body", "Looks right", "--json"])
        .await
        .ok();
    // An author can't approve their own merge request; that is a 403.
    let own = server
        .gq(&["mr", "review", "-R", REPO, "1", "--approve", "--json"])
        .await;
    own.exits(3);
    assert_eq!(own.json()["error"]["code"], "forbidden");
    let review = server
        .gq(&[
            "mr",
            "review",
            "-R",
            REPO,
            "1",
            "--comment",
            "--body",
            "Self-check done",
            "--json",
        ])
        .await;
    review.ok();
    assert_eq!(review.json()["verdict"], "commented");
    assert_eq!(review.json()["current"], true);

    let view = server.gq(&["mr", "view", "-R", REPO, "1", "--json"]).await;
    view.ok();
    let body = view.json();
    assert_eq!(body["comments"][0]["body"], "Looks right");
    assert_eq!(body["reviews"]["items"][0]["body"], "Self-check done");
    assert_eq!(body["can_merge"], true);

    // No terminal and no --yes: refused before anything is sent.
    let refused = server.gq(&["mr", "merge", "-R", REPO, "1", "--json"]).await;
    refused.exits(2);
    assert!(refused.stderr.contains("--yes"), "{}", refused.stderr);

    let dry = server
        .gq(&["mr", "merge", "-R", REPO, "1", "--dry-run", "--json"])
        .await;
    dry.ok();
    assert!(dry.json()["merge_commit_sha"].is_null());
    let still = server.gq(&["mr", "view", "-R", REPO, "1", "--json"]).await;
    assert_eq!(still.ok().json()["status"], "open");

    let merged = server.gq(&["mr", "merge", "-R", REPO, "1", "--yes", "--json"]).await;
    merged.ok();
    assert!(merged.json()["merge_commit_sha"].is_string());
    assert_eq!(merged.json()["merge_request"]["status"], "merged");

    let again = server.gq(&["mr", "merge", "-R", REPO, "1", "--yes", "--json"]).await;
    again.exits(5);
    assert_eq!(again.json()["error"]["code"], "invalid_state");

    let tree = server.gq(&["code", "cat", "-R", REPO, "src/extra.rs"]).await;
    assert_eq!(tree.ok().stdout, "pub fn extra() {}\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_and_state_changes() {
    let server = Server::start().await;
    server
        .gq(&["mr", "create", "-R", REPO, "--source", "feature", "--target", "main"])
        .await
        .ok();
    let edited = server
        .gq(&["mr", "edit", "-R", REPO, "1", "--title", "Better title", "--json"])
        .await;
    assert_eq!(edited.ok().json()["title"], "Better title");
    let draft = server.gq(&["mr", "draft", "-R", REPO, "1", "--json"]).await;
    assert_eq!(draft.ok().json()["draft"], true);
    let ready = server.gq(&["mr", "ready", "-R", REPO, "1", "--json"]).await;
    assert_eq!(ready.ok().json()["draft"], false);
    let closed = server.gq(&["mr", "close", "-R", REPO, "1"]).await;
    closed.ok();
    assert!(closed.stdout.contains("Closed"), "{}", closed.stdout);
    let reopened = server.gq(&["mr", "reopen", "-R", REPO, "1", "--json"]).await;
    assert_eq!(reopened.ok().json()["status"], "open");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_merge_request_or_repo_is_exit_4() {
    let server = Server::start().await;
    for args in [
        ["mr", "view", "-R", REPO, "7", "--json"],
        ["mr", "view", "-R", "alice/missing", "1", "--json"],
    ] {
        let run = server.gq(&args).await;
        run.exits(4);
        assert_eq!(run.json()["error"]["code"], "not_found", "{args:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_source_repo_is_sent_as_its_uid() {
    let server = Server::start().await;
    let opened = server
        .gq(&[
            "mr",
            "create",
            "-R",
            REPO,
            "--source-repo",
            REPO,
            "--source",
            "feature",
            "--target",
            "main",
            "--json",
        ])
        .await;
    let uid = server.gq(&["repo", "view", REPO, "--json"]).await.ok().json()["uid"].clone();
    assert_eq!(opened.ok().json()["source_repo_uid"], uid);
    let missing = server
        .gq(&[
            "mr",
            "create",
            "-R",
            REPO,
            "--source-repo",
            "alice/missing",
            "--source",
            "feature",
            "--target",
            "main",
            "--json",
        ])
        .await;
    missing.exits(4);
    assert_eq!(missing.json()["error"]["code"], "not_found");
}

#[tokio::test(flavor = "multi_thread")]
async fn control_sequences_in_a_title_never_reach_the_terminal() {
    let server = Server::start().await;
    let title = "pwn\x1b[2J\x1b]52;c;aGk=\x07 \u{9b}31m";
    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let mr = MergeRequestMeta {
        number: 1,
        title: title.to_string(),
        ..MergeRequestMeta::default()
    };
    let _ = merge_requests::put_merge_request(server.ctx.backend().as_ref(), &server.ctx.cipher, &uid, &mr, None)
        .await
        .unwrap();

    let list = server.gq(&["mr", "list", "-R", REPO]).await;
    list.ok();
    assert!(
        list.stdout.contains(r"pwn\x1b[2J\x1b]52;c;aGk=\x07 \u{9b}31m"),
        "{}",
        list.stdout
    );
    assert!(!list.stdout.chars().any(|c| c.is_control() && c != '\n' && c != '\t'));

    let json = server.gq(&["mr", "list", "-R", REPO, "--json"]).await;
    assert_eq!(json.json()["items"][0]["title"], title);
}

/// A person sees that the list is incomplete on stderr; a program in the
/// answer (#918).
#[tokio::test(flavor = "multi_thread")]
async fn a_list_says_when_the_server_left_a_damaged_merge_request_out() {
    let server = Server::start().await;
    let resolved = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let merges = gitquarry_core::storage::merge_requests::merges_collection(&resolved.uid);
    for (name, status) in [("1", "Open"), ("2", "Archived"), ("3", "Open")] {
        let record = serde_json::json!({ "number": name.parse::<u64>().unwrap(), "title": "t", "status": status });
        let _ = merges
            .put(server.ctx.backend().as_ref(), &server.ctx.cipher, name, &record, None)
            .await
            .unwrap();
    }

    let run = server.gq(&["mr", "list", "-R", REPO]).await;
    assert!(run.ok().stderr.contains("left out 1"), "{}", run.stderr);
    let run = server
        .gq(&["mr", "list", "-R", REPO, "--limit", "1", "--all", "--json"])
        .await;
    let body = run.ok().json();
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    assert_eq!(body["unreadable"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_says_when_the_server_left_a_damaged_comment_out() {
    let server = Server::start().await;
    server
        .gq(&[
            "mr", "create", "-R", REPO, "--source", "feature", "--target", "main", "--title", "t", "--json",
        ])
        .await
        .ok();
    server
        .gq(&["mr", "comment", "-R", REPO, "1", "--body", "hi", "--json"])
        .await
        .ok();
    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let comments = s3db::Collection::new_owned(format!("repos/{uid}/merges/1/comments"));
    let backend = server.ctx.backend();
    let name = comments.list_names(backend.as_ref()).await.unwrap().remove(0);
    let (record, etag) = comments
        .get::<serde_json::Value>(backend.as_ref(), &server.ctx.cipher, &name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record["created_at"] = serde_json::json!(5);
    let _ = comments
        .put(backend.as_ref(), &server.ctx.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();

    let run = server.gq(&["mr", "view", "-R", REPO, "1"]).await;

    assert!(run.ok().stderr.contains("left out 1"), "{}", run.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn diff_and_a_view_past_the_response_cap() {
    let server = Server::start().await;
    server
        .gq(&[
            "mr", "create", "-R", REPO, "--source", "feature", "--target", "main", "--title", "t",
        ])
        .await
        .ok();

    let run = server.gq(&["mr", "diff", "-R", REPO, "1"]).await;
    assert!(run.ok().stdout.starts_with("diff --git "), "{}", run.stdout);
    assert!(run.stdout.contains("+pub fn extra()"), "{}", run.stdout);
    let run = server.gq(&["mr", "diff", "-R", REPO, "1", "docs", "--json"]).await;
    assert_eq!(run.ok().json()["files"], serde_json::json!([]));

    comment_past_the_response_cap(&server).await;
    let run = server.gq(&["mr", "view", "-R", REPO, "1", "--json"]).await;
    let view = run.ok().json();
    assert_eq!(view["comments_total"], 25);
    let comments = view["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 25);
    assert!(comments[24]["body"].as_str().unwrap().starts_with("comment 25 "));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_holds_every_review_past_the_response_cap() {
    let server = Server::start().await;
    server
        .gq(&[
            "mr", "create", "-R", REPO, "--source", "feature", "--target", "main", "--title", "t",
        ])
        .await
        .ok();
    review_past_the_response_cap(&server).await;

    let run = server.gq(&["mr", "view", "-R", REPO, "1", "--json"]).await;

    let view = run.ok().json();
    assert_eq!(view["reviews_total"], 25);
    let reviews = view["reviews"]["items"].as_array().unwrap();
    assert_eq!(reviews.len(), 25);
    assert!(reviews[24]["body"].as_str().unwrap().starts_with("review 25 "));
}

#[tokio::test(flavor = "multi_thread")]
async fn linked_issues_through_the_cli() {
    let server = Server::start_tracker().await;
    for title in ["Login fails", "Audit keys"] {
        server.gq(&["issue", "create", "-R", REPO, "--title", title]).await.ok();
    }
    let create = [
        "mr",
        "create",
        "-R",
        REPO,
        "--source",
        "feature",
        "--target",
        "main",
        "--title",
        "Add extra",
        "--body",
        "closes #2",
    ];
    server.gq(&create).await.ok();

    let add = ["mr", "issue", "add", "-R", REPO, "1", "1"];
    let dry = server.gq(&[&add[..], &["--dry-run"]].concat()).await;
    assert!(dry.ok().stdout.contains("Would update"), "{}", dry.stdout);
    let list = ["mr", "issue", "list", "-R", REPO, "1", "--json"];
    let before = server.gq(&list).await;
    assert_eq!(before.ok().json()["will_close"], serde_json::json!([2]));

    server.gq(&add).await.ok();
    let vetoed = ["mr", "issue", "add", "-R", REPO, "1", "2", "--no-close", "--json"];
    let vetoed = server.gq(&vetoed).await;
    assert_eq!(vetoed.ok().json()["will_close"], serde_json::json!([1]));
    server
        .gq(&[&add[..], &["--close", "--no-close"]].concat())
        .await
        .exits(2);

    let human = server.gq(&["mr", "issue", "list", "-R", REPO, "1"]).await;
    assert!(human.ok().stdout.contains("link, text"), "{}", human.stdout);
    let merges = server.gq(&["issue", "merges", "-R", REPO, "1"]).await;
    assert!(merges.ok().stdout.contains("Add extra"), "{}", merges.stdout);

    let removed = server
        .gq(&["mr", "issue", "remove", "-R", REPO, "1", "1", "2", "--json"])
        .await;
    assert_eq!(removed.ok().json()["will_close"], serde_json::json!([2]));
}
