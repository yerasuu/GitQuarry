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
