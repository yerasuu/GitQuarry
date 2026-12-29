use crate::server::{REPO, Server};

fn number(created: &serde_json::Value) -> String {
    created["number"].as_u64().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn issue_lifecycle_through_the_cli() {
    let server = Server::start_tracker().await;
    let resolved = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let _ = gitquarry_core::domain::repo::set_labels(&server.ctx, &resolved, "bug:#d73a4a,auth:#0075ca")
        .await
        .unwrap();

    let dry = server
        .gq(&["issue", "create", "-R", REPO, "--title", "Dry", "--dry-run", "--json"])
        .await;
    assert!(dry.ok().json()["number"].is_null());
    let none = server.gq(&["issue", "list", "-R", REPO, "--json"]).await;
    assert!(none.ok().json()["items"].as_array().unwrap().is_empty());

    let created = server
        .gq(&[
            "issue",
            "create",
            "-R",
            REPO,
            "--title",
            "Login fails",
            "--body",
            "steps",
            "--idempotency-key",
            "k-1",
            "--json",
        ])
        .await;
    let created = created.ok().json();
    assert_eq!(created["title"], "Login fails");
    assert_eq!(created["author"], "alice");
    let n = number(&created);
    let again = server
        .gq(&[
            "issue",
            "create",
            "-R",
            REPO,
            "--title",
            "Login fails",
            "--body",
            "steps",
            "--idempotency-key",
            "k-1",
            "--json",
        ])
        .await;
    assert_eq!(number(&again.ok().json()), n, "the same key replays the same answer");

    let listed = server
        .gq(&["issue", "list", "-R", REPO, "--q", "login", "--json"])
        .await;
    assert_eq!(listed.ok().json()["items"].as_array().unwrap().len(), 1);
    let human = server.gq(&["issue", "list", "-R", REPO]).await;
    assert!(human.ok().stdout.contains("Login fails"), "{}", human.stdout);

    let view = server.gq(&["issue", "view", "-R", REPO, &n, "--json"]).await;
    let etag = view.ok().json()["etag"].as_str().unwrap().to_string();

    let edit = server
        .gq(&[
            "issue",
            "edit",
            "-R",
            REPO,
            &n,
            "--label",
            "bug,auth",
            "--assignee",
            "alice",
            "--if-match",
            &etag,
            "--json",
        ])
        .await;
    assert_eq!(edit.ok().json()["labels"], serde_json::json!(["bug", "auth"]));

    let stale = server
        .gq(&[
            "issue",
            "edit",
            "-R",
            REPO,
            &n,
            "--title",
            "Stale",
            "--if-match",
            &etag,
            "--json",
        ])
        .await;
    stale.exits(5);
    assert_eq!(stale.json()["error"]["code"], "edit_conflict");
    let bare = server.gq(&["issue", "edit", "-R", REPO, &n]).await;
    bare.exits(2);

    let comment = server
        .gq(&[
            "issue",
            "comment",
            "add",
            "-R",
            REPO,
            &n,
            "--body",
            "Fixed in !40",
            "--json",
        ])
        .await;
    comment.ok();
    let comments = server.gq(&["issue", "comment", "list", "-R", REPO, &n, "--json"]).await;
    let comments = comments.ok().json();
    let id = comments["items"][0]["id"].as_str().unwrap().to_string();
    server
        .gq(&[
            "issue",
            "comment",
            "edit",
            "-R",
            REPO,
            &n,
            &id,
            "--body",
            "Fixed in !41",
        ])
        .await
        .ok();
    let timeline = server
        .gq(&["issue", "view", "-R", REPO, &n, "--timeline", "--json"])
        .await;
    let timeline = timeline.ok().json();
    let entries = timeline["timeline"]["items"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["kind"] == "comment" && e["body"] == "Fixed in !41")
    );
    server
        .gq(&["issue", "comment", "delete", "-R", REPO, &n, &id])
        .await
        .exits(2);
    server
        .gq(&["issue", "comment", "delete", "-R", REPO, &n, &id, "--yes"])
        .await
        .ok();

    let closed = server.gq(&["issue", "close", "-R", REPO, &n, "--json"]).await;
    assert_eq!(closed.ok().json()["status"], "closed");
    let open = server.gq(&["issue", "list", "-R", REPO, "--json"]).await;
    assert!(open.ok().json()["items"].as_array().unwrap().is_empty());
    let all = server
        .gq(&["issue", "list", "-R", REPO, "--status", "all", "--all", "--json"])
        .await;
    assert_eq!(all.ok().json()["items"].as_array().unwrap().len(), 1);
    let reopened = server.gq(&["issue", "reopen", "-R", REPO, &n, "--json"]).await;
    assert_eq!(reopened.ok().json()["status"], "open");

    server.gq(&["issue", "view", "-R", REPO, "999"]).await.exits(4);
}

#[tokio::test(flavor = "multi_thread")]
async fn issue_batch_reads_a_file_or_stdin() {
    let server = Server::start_tracker().await;
    let created = server
        .gq(&["issue", "create", "-R", REPO, "--title", "One", "--json"])
        .await;
    let n = number(&created.ok().json());

    let ops = format!(
        r#"[{{"op": "create", "title": "Two"}}, {{"op": "comment", "number": {n}, "body": "hi"}},
            {{"op": "close", "number": 999}}]"#
    );
    let run = server
        .gq_with(
            &["issue", "batch", "-R", REPO, "--input", "-", "--json"],
            &[("GQ_HOST", &server.url), ("GQ_TOKEN", &server.token)],
            Some(ops.as_bytes()),
        )
        .await;
    let answer = run.ok().json();
    let statuses: Vec<u64> = answer["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["status"].as_u64().unwrap())
        .collect();
    assert_eq!(statuses, [201, 201, 404]);

    let file = server.home.path().join("ops.json");
    std::fs::write(&file, r#"{"operations": [{"op": "close", "number": 1}]}"#).unwrap();
    let dry = server
        .gq(&[
            "issue",
            "batch",
            "-R",
            REPO,
            "--input",
            file.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .await;
    assert_eq!(dry.ok().json()["results"][0]["status"], 200);
    let open = server.gq(&["issue", "view", "-R", REPO, &n, "--json"]).await;
    assert_eq!(open.ok().json()["status"], "open", "a dry run closes nothing");

    let many = format!("[{}]", vec![r#"{"op": "close", "number": 1}"#; 101].join(","));
    std::fs::write(&file, many).unwrap();
    let too_many = server
        .gq(&[
            "issue",
            "batch",
            "-R",
            REPO,
            "--input",
            file.to_str().unwrap(),
            "--json",
        ])
        .await;
    too_many.exits(2);
    assert_eq!(too_many.json()["error"]["code"], "usage");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_without_the_tracker_scope_exits_3() {
    let server = Server::start().await;
    let run = server.gq(&["issue", "list", "-R", REPO, "--json"]).await;
    run.exits(3);
    assert_eq!(run.json()["error"]["code"], "forbidden");
}

/// A comment lost to a damaged record is announced where a person reads the
/// thread (#929).
#[tokio::test(flavor = "multi_thread")]
async fn an_issue_says_when_the_server_left_a_damaged_comment_out() {
    let server = Server::start_tracker().await;
    let resolved = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    server
        .gq(&["issue", "create", "-R", REPO, "--title", "Login fails"])
        .await
        .ok();
    server
        .gq(&["issue", "comment", "add", "-R", REPO, "1", "--body", "why"])
        .await
        .ok();
    let comments = s3db::Collection::new_owned(format!("repos/{}/issues/1/comments", resolved.uid));
    let backend = server.ctx.backend();
    let name = comments.list_names(backend.as_ref()).await.unwrap().remove(0);
    let (_, etag) = comments
        .get::<serde_json::Value>(backend.as_ref(), &server.ctx.cipher, &name)
        .await
        .unwrap();
    let record = serde_json::json!({ "created_at": 5 });
    let _ = comments
        .put(backend.as_ref(), &server.ctx.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();

    let list = server.gq(&["issue", "comment", "list", "-R", REPO, "1"]).await;
    assert!(list.ok().stderr.contains("left out 1"), "{}", list.stderr);
    let view = server.gq(&["issue", "view", "-R", REPO, "1", "--timeline"]).await;
    assert!(view.ok().stdout.contains("left out 1"), "{}", view.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parent_is_set_and_cleared_and_the_kinds_are_listed() {
    let server = Server::start_tracker().await;
    let kinds = server.gq(&["issue", "kinds", "-R", REPO, "--json"]).await;
    assert_eq!(kinds.ok().json()["kinds"][0]["level"], 1);
    let table = server.gq(&["issue", "kinds", "-R", REPO]).await;
    assert!(table.ok().stdout.contains("subtask"), "{}", table.stdout);

    let mut numbers = Vec::new();
    for kind in ["feature", "task"] {
        let created = server
            .gq(&["issue", "create", "-R", REPO, "--title", kind, "--kind", kind, "--json"])
            .await;
        numbers.push(number(&created.ok().json()));
    }
    let (feature, task) = (&numbers[0], &numbers[1]);
    let set = server
        .gq(&["issue", "edit", "-R", REPO, task, "--parent", feature, "--json"])
        .await;
    assert_eq!(
        number(&serde_json::json!({ "number": set.ok().json()["parent"] })),
        *feature
    );
    let view = server.gq(&["issue", "view", "-R", REPO, task]).await;
    assert!(
        view.ok().stdout.contains(&format!("Parent: {feature}")),
        "{}",
        view.stdout
    );
    let refused = server
        .gq(&["issue", "edit", "-R", REPO, feature, "--parent", task, "--json"])
        .await;
    assert_eq!(refused.json()["error"]["code"], "invalid_parameter");
    server
        .gq(&["issue", "edit", "-R", REPO, task, "--parent", "top"])
        .await
        .exits(2);
    let cleared = server
        .gq(&["issue", "edit", "-R", REPO, task, "--parent", "none", "--json"])
        .await;
    assert!(cleared.ok().json()["parent"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_issue_is_created_under_a_parent() {
    let server = Server::start_tracker().await;
    let top = server
        .gq(&[
            "issue", "create", "-R", REPO, "--title", "top", "--kind", "feature", "--json",
        ])
        .await;
    let top = number(&top.ok().json());
    let create = |kind, parent| {
        let args = ["issue", "create", "-R", REPO, "--title", "below", "--kind", kind];
        [&args[..], &["--parent", parent, "--json"]].concat()
    };

    let dry = server.gq(&[&create("task", &top)[..], &["--dry-run"]].concat()).await;
    assert_eq!(dry.ok().json()["parent"].to_string(), top);
    for (kind, parent) in [("epic", top.as_str()), ("task", "99"), ("task", "0")] {
        let refused = server.gq(&create(kind, parent)).await;
        assert_eq!(refused.json()["error"]["code"], "invalid_parameter", "{kind} {parent}");
    }
    server.gq(&create("task", "none")).await.exits(2);
    let list = server.gq(&["issue", "list", "-R", REPO, "--json"]).await;
    assert_eq!(list.ok().json()["items"].as_array().unwrap().len(), 1);

    let filed = server.gq(&create("task", &top)).await;
    let filed = filed.ok().json();
    assert_eq!((filed["parent"].to_string(), &filed["kind"]), (top, &"task".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn related_issues_through_the_cli() {
    let server = Server::start_tracker().await;
    for title in ["Login fails", "Audit keys"] {
        server.gq(&["issue", "create", "-R", REPO, "--title", title]).await.ok();
    }
    let dry = server
        .gq(&["issue", "related", "add", "-R", REPO, "1", "2", "--dry-run"])
        .await;
    assert!(dry.ok().stdout.contains("Would update"), "{}", dry.stdout);
    let none = server
        .gq(&["issue", "related", "list", "-R", REPO, "1", "--json"])
        .await;
    assert_eq!(none.ok().json()["items"], serde_json::json!([]));

    server.gq(&["issue", "related", "add", "-R", REPO, "1", "2"]).await.ok();
    let list = server.gq(&["issue", "related", "list", "-R", REPO, "2"]).await;
    assert!(list.ok().stdout.contains("Login fails"), "{}", list.stdout);
    let removed = server
        .gq(&["issue", "related", "remove", "-R", REPO, "2", "1", "--json"])
        .await;
    assert_eq!(removed.ok().json()["items"], serde_json::json!([]));
}
