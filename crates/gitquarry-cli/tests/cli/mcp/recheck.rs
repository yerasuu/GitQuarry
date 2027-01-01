//! A token given more than an agent's may have while `gq mcp` runs.

use super::write::{Proxy, Turn, comments_total, writer};
use super::*;
use gitquarry_core::auth::token_permissions::Subject;
use std::sync::Arc;
use tokio::sync::Notify;

const HELD: [(Subject, Level); 2] = [
    (Subject::Contents, Level::Write),
    (Subject::MergeRequests, Level::Write),
];

#[track_caller]
fn is_refused(error: &Value) {
    assert_eq!(error["code"], "config", "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("confidential_issues:read"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_given_more_later_is_used_no_longer() {
    let server = Server::start().await;
    open_merge_request(&server, "").await;
    let token = server.token_with(&[REPO], &[ApiScope::RepoWrite], &[]).await;
    let mut session = Session::spawn(&server, &token, &["--allow-write"]);
    let readme = json!({"repo": REPO, "path": "README.md"});
    let comment = json!({"repo": REPO, "number": 1, "body": "late"});
    session.ok("get_blob", readme.clone()).await;

    let widened = [&HELD[..], &[(Subject::ConfidentialIssues, Level::Read)]].concat();
    server.regrant(&token, &widened).await;
    // What fails is refused alike: an error can tell what exists.
    let missing = json!({"repo": REPO, "path": "missing"});
    for (tool, arguments) in [
        ("comment_merge_request", &comment),
        ("get_blob", &missing),
        ("get_blob", &readme),
        ("whoami", &json!({})),
    ] {
        is_refused(&session.fails(tool, arguments.clone()).await);
    }

    // Taking it off again doesn't bring the session back.
    server.regrant(&token, &HELD).await;
    is_refused(&session.fails("get_blob", readme.clone()).await);
    session.close().await;

    let mut session = Session::spawn(&server, &token, &[]);
    session.ok("get_blob", readme).await;
    assert_eq!(comments_total(&mut session).await, 0, "the refused write was made");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_answer_to_a_call_during_which_the_token_was_given_more_is_dropped() {
    let server = Server::start().await;
    open_merge_request(&server, "").await;
    let (proxy, url) = Proxy::start(&server, Vec::new(), None).await;
    let mut session = writer(&server, &url).await;
    proxy.turn_after("/blob", Turn::Widens);
    let read = session
        .fails("get_blob", json!({"repo": REPO, "path": "README.md"}))
        .await;
    is_refused(&read);

    let (proxy, url) = Proxy::start(&server, Vec::new(), None).await;
    let mut session = writer(&server, &url).await;
    proxy.turn_after("/comments", Turn::Widens);
    let written = session
        .fails("comment_merge_request", json!({"repo": REPO, "number": 1, "body": "x"}))
        .await;
    is_refused(&written);
    assert!(
        written["hint"].as_str().unwrap().contains("may have been made"),
        "{written}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_whose_token_could_not_be_checked_is_not_made_twice() {
    let server = Server::start().await;
    open_merge_request(&server, "").await;
    let (proxy, url) = Proxy::start(&server, Vec::new(), None).await;
    let mut session = writer(&server, &url).await;
    let comment = json!({"repo": REPO, "number": 1, "body": "once"});

    proxy.turn_after("/comments", Turn::WhoamiFails);
    let unchecked = session.fails("comment_merge_request", comment.clone()).await;
    assert_eq!(unchecked["status"], 504, "{unchecked}");
    assert!(
        unchecked["hint"].as_str().unwrap().contains("repeat this call"),
        "{unchecked}"
    );
    session.ok("comment_merge_request", comment.clone()).await;
    assert_eq!(comments_total(&mut session).await, 1);

    let asked = Arc::new(Notify::new());
    proxy.turn_after("/comments", Turn::WhoamiHangs(Arc::clone(&asked)));
    let second = json!({"repo": REPO, "number": 1, "body": "twice"});
    session
        .write(&json!({
            "jsonrpc": "2.0", "id": "slow", "method": "tools/call",
            "params": {"name": "comment_merge_request", "arguments": second, "_meta": meta(MODERN)},
        }))
        .await;
    asked.notified().await;
    session
        .write(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "slow", "_meta": meta(MODERN)},
        }))
        .await;
    session.ok("comment_merge_request", second).await;
    assert_eq!(comments_total(&mut session).await, 2);
    let keys = proxy.keys();
    assert!(
        keys[0] == keys[1] && keys[2] == keys[3] && keys[0] != keys[2],
        "{keys:?}"
    );
    session.close().await;
}

/// A session behind a proxy that passes the server's token versions on, with a
/// token that has [`HELD`] and one comment-free merge request to act on.
async fn versioned(server: &Server) -> (Arc<Proxy>, Session, String) {
    open_merge_request(server, "").await;
    let token = server.token_with(&[REPO], &[ApiScope::RepoWrite], &[]).await;
    server.regrant(&token, &HELD).await;
    let (proxy, url) = Proxy::start(server, Vec::new(), None).await;
    proxy.pass_versions();
    let session = Session::spawn_at(server, &url, &token, &["--allow-write"]);
    (proxy, session, token)
}

async fn send_call(session: &mut Session, tool: &str, arguments: &Value) {
    session
        .write(&json!({
            "jsonrpc": "2.0", "id": "paused", "method": "tools/call",
            "params": {"name": tool, "arguments": arguments, "_meta": meta(MODERN)},
        }))
        .await;
}

/// The error of the call [`send_call`] made.
async fn error_of_call(session: &mut Session) -> Value {
    let response = session.read().await;
    let result = &response["result"];
    assert_eq!(result["isError"], true, "{response}");
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    body["error"].clone()
}

fn widened() -> Vec<(Subject, Level)> {
    [&HELD[..], &[(Subject::ConfidentialIssues, Level::Read)]].concat()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_permission_given_and_taken_back_during_a_read_drops_its_answer() {
    let server = Server::start().await;
    let (proxy, mut session, token) = versioned(&server).await;
    let readme = json!({"repo": REPO, "path": "README.md"});
    session.ok("get_blob", readme.clone()).await;

    server.regrant(&token, &widened()).await;
    let (answered, go) = proxy.pause_after("/blob");
    send_call(&mut session, "get_blob", &readme).await;
    answered.notified().await;
    server.regrant(&token, &HELD).await;
    go.notify_one();

    let error = error_of_call(&mut session).await;
    assert_eq!(error["code"], "config", "{error}");
    session.ok("get_blob", readme).await;
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_permission_given_and_taken_back_during_a_write_drops_its_answer() {
    let server = Server::start().await;
    let (proxy, mut session, token) = versioned(&server).await;
    let comment = json!({"repo": REPO, "number": 1, "body": "once"});
    assert_eq!(comments_total(&mut session).await, 0);

    let (checked, check_go) = proxy.pause_after("/whoami");
    send_call(&mut session, "comment_merge_request", &comment).await;
    checked.notified().await;
    server.regrant(&token, &widened()).await;
    let (written, write_go) = proxy.pause_after("/comments");
    check_go.notify_one();
    written.notified().await;
    server.regrant(&token, &HELD).await;
    write_go.notify_one();

    let error = error_of_call(&mut session).await;
    assert!(error["hint"].as_str().unwrap().contains("repeat this call"), "{error}");
    session.ok("comment_merge_request", comment).await;
    assert_eq!(comments_total(&mut session).await, 1);
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_version_spares_the_check_after_a_call() {
    let server = Server::start().await;
    let (proxy, mut session, _) = versioned(&server).await;
    let readme = json!({"repo": REPO, "path": "README.md"});
    let comment = json!({"repo": REPO, "number": 1, "body": "x"});
    session.ok("get_blob", readme.clone()).await;
    proxy.take_whoamis();

    session.ok("get_blob", readme).await;
    assert_eq!(proxy.take_whoamis(), 0, "a read");
    session.ok("comment_merge_request", comment).await;
    assert_eq!(proxy.take_whoamis(), 1, "a write is still checked before it is made");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_token_version_each_call_is_checked_after_it() {
    let server = Server::start().await;
    open_merge_request(&server, "").await;
    let (proxy, url) = Proxy::start(&server, Vec::new(), None).await;
    let mut session = writer(&server, &url).await;
    let readme = json!({"repo": REPO, "path": "README.md"});
    session.ok("get_blob", readme.clone()).await;
    proxy.take_whoamis();

    session.ok("get_blob", readme).await;
    assert_eq!(proxy.take_whoamis(), 1, "a read");
    session
        .ok("comment_merge_request", json!({"repo": REPO, "number": 1, "body": "x"}))
        .await;
    assert_eq!(proxy.take_whoamis(), 2, "a write");
    session.close().await;
}
