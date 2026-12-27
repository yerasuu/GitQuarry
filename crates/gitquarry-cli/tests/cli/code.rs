use crate::server::{REPO, Server};

#[tokio::test(flavor = "multi_thread")]
async fn read_a_pushed_repo_without_cloning_it() {
    let server = Server::start().await;

    let tree = server.gq(&["code", "tree", "-R", REPO, "--json"]).await;
    tree.ok();
    let tree = tree.json();
    let paths: Vec<&str> = tree["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["README.md", "src"]);
    let human = server.gq(&["code", "tree", "-R", REPO, "src"]).await;
    human.ok();
    assert!(human.stdout.contains("src/lib.rs"), "{}", human.stdout);

    let cat = server
        .gq(&["code", "cat", "-R", REPO, "README.md", "--lines", "3:4"])
        .await;
    cat.ok();
    assert_eq!(cat.stdout, "line three\nline four\n");
    let old = server
        .gq(&["code", "cat", "-R", REPO, "src/lib.rs", "--rev", "v0.1", "--json"])
        .await;
    old.ok();
    assert!(old.json()["content"].as_str().unwrap().contains("42"));
    assert!(old.json()["revision"].is_string());

    let log = server.gq(&["code", "log", "-R", REPO, "--json"]).await;
    log.ok();
    let log = log.json();
    let subjects: Vec<&str> = log["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["subject"].as_str().unwrap())
        .collect();
    assert_eq!(subjects, ["second", "first"]);
    let feature = server
        .gq(&["code", "log", "-R", REPO, "--rev", "feature", "--since", "main"])
        .await;
    feature.ok();
    assert!(feature.stdout.contains("add extra"), "{}", feature.stdout);

    let diff = server
        .gq(&["code", "diff", "-R", REPO, "--base", "v0.1", "--rev", "main"])
        .await;
    diff.ok();
    assert!(diff.stdout.contains("+    43 // needle"), "{}", diff.stdout);
    let diff_json = server
        .gq(&[
            "code", "diff", "-R", REPO, "--base", "main", "--rev", "feature", "--json",
        ])
        .await;
    diff_json.ok();
    assert_eq!(diff_json.json()["files"][0]["path"], "src/extra.rs");

    let search = server.gq(&["code", "search", "-R", REPO, "NEEDLE", "-i"]).await;
    search.ok();
    assert_eq!(search.stdout, "src/lib.rs:2:    43 // needle\n");
    let none = server.gq(&["code", "search", "-R", REPO, "NEEDLE", "--json"]).await;
    none.ok();
    assert!(none.json()["items"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_file_is_exit_4() {
    let server = Server::start().await;
    let run = server.gq(&["code", "cat", "-R", REPO, "nope.txt", "--json"]).await;
    run.exits(4);
    assert_eq!(run.json()["error"]["code"], "not_found");
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_local_files_to_a_feature_branch() {
    let server = Server::start().await;
    let home = server.home.path();
    std::fs::write(home.join("notes.md"), "# notes\n").unwrap();
    std::fs::write(home.join("blob.bin"), [0u8, 159, 146, 150, 255]).unwrap();

    let dry = server
        .gq(&[
            "code",
            "commit",
            "-R",
            REPO,
            "--branch",
            "feature",
            "--put",
            "docs/notes.md=notes.md",
            "-m",
            "Notes",
            "--dry-run",
            "--json",
        ])
        .await;
    dry.ok();
    assert_eq!(dry.json()["sha"], serde_json::Value::Null);
    let before = server
        .gq(&["code", "log", "-R", REPO, "--rev", "feature", "--json"])
        .await;
    let head = before.json()["revision"].as_str().unwrap().to_string();

    let run = server
        .gq(&[
            "code",
            "commit",
            "-R",
            REPO,
            "--branch",
            "feature",
            "--put",
            "docs/notes.md=notes.md",
            "--put",
            "data/blob.bin=blob.bin",
            "--move",
            "src/extra.rs=src/more.rs",
            "--delete",
            "README.md",
            "-m",
            "Add notes",
            "--json",
        ])
        .await;
    run.ok();
    let commit = run.json();
    assert_eq!(commit["parent"], head.as_str());
    assert_eq!(commit["changes"].as_array().unwrap().len(), 4);
    let sha = commit["sha"].as_str().unwrap();

    let cat = server
        .gq(&["code", "cat", "-R", REPO, "docs/notes.md", "--rev", "feature"])
        .await;
    cat.ok();
    assert_eq!(cat.stdout, "# notes\n");
    let blob = server
        .gq(&["code", "cat", "-R", REPO, "data/blob.bin", "--rev", sha, "--json"])
        .await;
    blob.ok();
    assert_eq!(blob.json()["size"], 5);
    assert_eq!(blob.json()["binary"], true);

    let human = server
        .gq(&[
            "code",
            "commit",
            "-R",
            REPO,
            "--branch",
            "topic",
            "--create-branch",
            "--put",
            "t.md=notes.md",
            "-m",
            "Topic",
        ])
        .await;
    human.ok();
    assert!(human.stdout.starts_with("Committed "), "{}", human.stdout);
    let topic = server
        .gq(&["code", "log", "-R", REPO, "--rev", "topic", "--json"])
        .await;
    topic.ok();
    assert_eq!(topic.json()["items"][1]["subject"], "second");
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_refuses_the_default_branch_and_a_stale_base() {
    let server = Server::start().await;
    std::fs::write(server.home.path().join("a.txt"), "a\n").unwrap();

    let main = server
        .gq(&[
            "code",
            "commit",
            "-R",
            REPO,
            "--branch",
            "main",
            "--put",
            "a.txt=a.txt",
            "-m",
            "A",
            "--json",
        ])
        .await;
    main.exits(3);
    assert_eq!(main.json()["error"]["code"], "forbidden");
    assert!(main.json()["error"]["hint"].as_str().unwrap().contains("/merges"));

    let old = server.gq(&["code", "log", "-R", REPO, "--rev", "v0.1", "--json"]).await;
    let old = old.json()["revision"].as_str().unwrap().to_string();
    let stale = server
        .gq(&[
            "code",
            "commit",
            "-R",
            REPO,
            "--branch",
            "feature",
            "--base",
            &old,
            "--put",
            "a.txt=a.txt",
            "-m",
            "A",
            "--json",
        ])
        .await;
    stale.exits(5);
    assert_eq!(stale.json()["error"]["code"], "stale_head");

    let empty = server
        .gq(&["code", "commit", "-R", REPO, "--branch", "feature", "-m", "A"])
        .await;
    empty.exits(2);
}

/// The two ways `gq` makes a ref: a branch by a commit, a tag by a release.
#[tokio::test(flavor = "multi_thread")]
async fn an_archived_repo_gets_no_branch_and_no_tag() {
    let server = Server::start().await;
    let file = server.home.path().join("new.md");
    std::fs::write(&file, "new\n").unwrap();
    let put = format!("new.md={}", file.display());
    let commit = [
        "code",
        "commit",
        "-R",
        REPO,
        "--branch",
        "docs",
        "--create-branch",
        "--put",
        &put,
        "-m",
        "Add docs",
    ];
    let release = ["release", "create", "-R", REPO, "v1.0", "--target", "main"];
    let archived = |value| ["repo", "edit", REPO, "--archived", value];
    server.gq(&archived("true")).await.ok();

    for args in [&commit[..], &release] {
        let run = server.gq(args).await;
        run.exits(3);
        assert!(run.stderr.contains("the repo is archived"), "{args:?}: {}", run.stderr);
    }
    let repo = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let (manifest, _) = repo.remote.get_manifest().await.unwrap();
    assert!(!manifest.refs.contains_key("refs/heads/docs"), "{:?}", manifest.refs);
    assert!(!manifest.refs.contains_key("refs/tags/v1.0"), "{:?}", manifest.refs);

    server.gq(&archived("false")).await.ok();
    for args in [&commit[..], &release] {
        server.gq(args).await.ok();
    }
}
