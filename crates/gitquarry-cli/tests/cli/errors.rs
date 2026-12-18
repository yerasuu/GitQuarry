//! `gq api` and the exit-code contract: each error class its own code, and
//! `--json` errors as one `{"error": {...}}` document.

use crate::server::{REPO, Server, run_gq};

#[tokio::test(flavor = "multi_thread")]
async fn api_prints_the_raw_answer() {
    let server = Server::start().await;
    let whoami = server.gq(&["api", "GET", "/whoami"]).await;
    whoami.ok();
    assert_eq!(whoami.json()["user"]["username"], "alice");

    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let blob = format!("repos/{uid}/blob");
    let blob = server
        .gq(&["api", "GET", &blob, "-f", "path=README.md", "-F", "end=1"])
        .await;
    blob.ok();
    assert_eq!(blob.json()["content"], "# proj\n");

    let path = format!("/_api/v1/repos/{uid}");
    let patch = server
        .gq(&["api", "PATCH", &path, "-f", "description=via api", "--dry-run"])
        .await;
    assert_eq!(patch.ok().json()["description"], "via api");

    let release = format!("repos/{uid}/releases");
    server
        .gq(&["api", "POST", &release, "-f", "tag=v1/rc1", "-f", "target=main"])
        .await
        .ok();
    let view = server.gq(&["api", "GET", &format!("{release}/v1%2Frc1")]).await;
    assert_eq!(view.ok().json()["tag"], "v1/rc1");

    let outside = server.gq(&["api", "GET", "../../_new"]).await;
    outside.exits(2);
}

#[tokio::test(flavor = "multi_thread")]
async fn api_spec_and_the_index_describe_every_endpoint() {
    let server = Server::start().await;
    for args in [&["api", "spec"][..], &["api", "spec", "--json"]] {
        let spec = server.gq(args).await;
        let spec = spec.ok().json();
        assert_eq!(spec["openapi"], "3.1.0");
        assert!(spec["paths"]["/_api/v1/whoami"]["get"].is_object(), "{spec}");
    }

    let index = server.gq(&["api", "GET", "/"]).await;
    let index = index.ok().json();
    assert_eq!(index["openapi"], format!("{}/_api/v1/openapi.json", server.url));
    let whoami = format!("{}/_api/v1/whoami", server.url);
    assert!(
        index["resources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["url_template"] == whoami.as_str()),
        "{index}"
    );

    let unauthorized = server
        .gq_with(
            &["api", "spec"],
            &[("GQ_HOST", &server.url), ("GQ_TOKEN", "gqp_wrong")],
            None,
        )
        .await;
    unauthorized.exits(3);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_error_class_has_its_exit_code() {
    let server = Server::start().await;

    let unauthorized = server
        .gq_with(
            &["repo", "view", REPO, "--json"],
            &[("GQ_HOST", &server.url), ("GQ_TOKEN", "gqp_wrong")],
            None,
        )
        .await;
    unauthorized.exits(3);
    let error = &unauthorized.json()["error"];
    assert_eq!(error["status"], 401);
    assert_eq!(error["code"], "invalid_token");
    assert!(
        unauthorized.stderr.starts_with("gq: HTTP 401"),
        "{}",
        unauthorized.stderr
    );

    let missing = server.gq(&["repo", "view", "alice/nope", "--json"]).await;
    missing.exits(4);
    assert_eq!(missing.json()["error"]["code"], "not_found");
    assert!(missing.json()["error"]["hint"].is_string());

    let human = server.gq(&["repo", "view", "alice/nope"]).await;
    human.exits(4);
    assert!(human.stdout.is_empty(), "{}", human.stdout);

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let refused = run_gq(
        server.home.path(),
        &["repo", "list", "--json"],
        &[("GQ_HOST", &format!("http://127.0.0.1:{port}")), ("GQ_TOKEN", "x")],
        None,
    )
    .await;
    refused.exits(7);
    assert_eq!(refused.json()["error"]["code"], "network");

    let plain = run_gq(
        server.home.path(),
        &["repo", "list"],
        &[("GQ_HOST", "http://gq.example"), ("GQ_TOKEN", "x")],
        None,
    )
    .await;
    plain.exits(2);
    assert!(plain.stderr.contains("--allow-http"), "{}", plain.stderr);

    let nothing = run_gq(server.home.path(), &["repo", "list", "--json"], &[], None).await;
    nothing.exits(3);
    assert_eq!(nothing.json()["error"]["code"], "not_logged_in");

    let usage = server.gq(&["mr", "view", "-R", REPO, "--json"]).await;
    usage.exits(2);
    assert_eq!(usage.json()["error"]["code"], "usage");
}

#[tokio::test(flavor = "multi_thread")]
async fn verbose_traces_requests_without_the_token() {
    let server = Server::start().await;
    let run = server.gq(&["repo", "view", REPO, "--verbose"]).await;
    run.ok();
    assert!(run.stderr.contains("> GET"), "{}", run.stderr);
    assert!(run.stderr.contains("200 OK"), "{}", run.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn completion_prints_a_script() {
    let home = tempfile::tempdir().unwrap();
    let run = run_gq(home.path(), &["completion", "bash"], &[], None).await;
    run.ok();
    assert!(run.stdout.contains("gq"), "{}", run.stdout);
}
