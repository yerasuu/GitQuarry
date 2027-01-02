//! The tools `--allow-write` adds.

use super::*;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const WRITE_TOOLS: [&str; 7] = [
    "create_commit",
    "create_merge_request",
    "comment_merge_request",
    "create_issue",
    "comment_issue",
    "set_issue_parent",
    "ask_issue_question",
];

/// What a [`Proxy`] does with the server's answer to a `POST`.
pub(super) enum Fault {
    /// Breaks the connection halfway through it.
    Cut,
    /// Answers a gateway's own error page instead.
    GatewayTimeout,
    /// Answers an API error of this status with a very long message and hint.
    Wordy(StatusCode),
    /// Never answers; the notification says the server has.
    Hold(Arc<Notify>),
}

const VERSION_HEADER: &str = "x-gitquarry-token-version";

/// Notified once the server answered, and what lets its answer through.
type Gate = (Arc<Notify>, Arc<Notify>);

/// A proxy in front of the real server that spoils the answers to the first
/// `POST`s, after the server has run them.
pub(super) struct Proxy {
    upstream: String,
    http: reqwest::Client,
    /// One entry per `POST`; `None` lets its answer through.
    faults: Mutex<VecDeque<Option<Fault>>>,
    /// The `Idempotency-Key` of every `POST`.
    keys: Mutex<Vec<String>>,
    /// How many times a repo was looked up by name.
    lookups: AtomicUsize,
    /// Added to what `whoami` answers the token may do.
    extra: Mutex<Option<(&'static str, Value)>>,
    /// What changes once the answer to a request for a path that ends so has
    /// come from the server.
    turn: Mutex<Option<(&'static str, Turn)>>,
    /// What the next `whoami` meets instead of its answer.
    whoami: Mutex<Option<Fault>>,
    /// Whether the server's token version is passed on. Without it the proxy
    /// stands for a server that sends none.
    versions: AtomicBool,
    /// How many times `whoami` was asked.
    whoamis: AtomicUsize,
    /// The next answer for a path that ends so is held until told to go.
    pause: Mutex<Option<(&'static str, Gate)>>,
}

/// See [`Proxy::turn`].
pub(super) enum Turn {
    /// The token shows confidential issues from then on.
    Widens,
    /// The next `whoami` fails.
    WhoamiFails,
    /// The next `whoami` is never answered; the notification says it was asked.
    WhoamiHangs(Arc<Notify>),
}

impl Proxy {
    pub(super) async fn start(
        server: &Server,
        faults: Vec<Option<Fault>>,
        extra: Option<(&'static str, Value)>,
    ) -> (Arc<Proxy>, String) {
        let proxy = Arc::new(Proxy {
            upstream: server.url.clone(),
            http: reqwest::Client::new(),
            faults: Mutex::new(faults.into()),
            keys: Mutex::default(),
            lookups: AtomicUsize::new(0),
            extra: Mutex::new(extra),
            turn: Mutex::default(),
            whoami: Mutex::default(),
            versions: AtomicBool::new(false),
            whoamis: AtomicUsize::new(0),
            pause: Mutex::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(forward).with_state(Arc::clone(&proxy));
        tokio::spawn(async move { axum::serve(listener, app).await });
        (proxy, url)
    }

    pub(super) fn turn_after(&self, path: &'static str, turn: Turn) {
        *self.turn.lock().unwrap() = Some((path, turn));
    }

    pub(super) fn pass_versions(&self) {
        self.versions.store(true, Ordering::SeqCst);
    }

    /// How many times `whoami` was asked since the last call.
    pub(super) fn take_whoamis(&self) -> usize {
        self.whoamis.swap(0, Ordering::SeqCst)
    }

    /// Holds the next answer to a path ending in `path`: the first notification
    /// says the server gave it, the second lets it through.
    pub(super) fn pause_after(&self, path: &'static str) -> Gate {
        let (reached, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *self.pause.lock().unwrap() = Some((path, (Arc::clone(&reached), Arc::clone(&go))));
        (reached, go)
    }

    pub(super) fn keys(&self) -> Vec<String> {
        self.keys.lock().unwrap().clone()
    }
}

async fn forward(State(proxy): State<Arc<Proxy>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let mut headers = parts.headers;
    headers.remove("host");
    if parts.uri.query().is_some_and(|query| query.contains("full_name=")) {
        proxy.lookups.fetch_add(1, Ordering::SeqCst);
    }
    let is_write = parts.method == "POST";
    if is_write {
        let key = headers["idempotency-key"].to_str().unwrap().to_string();
        proxy.keys.lock().unwrap().push(key);
    }
    let answer = proxy
        .http
        .request(parts.method, format!("{}{}", proxy.upstream, parts.uri))
        .headers(headers)
        .body(body)
        .send()
        .await
        .unwrap();
    let status = answer.status();
    let version = answer
        .headers()
        .get(VERSION_HEADER)
        .filter(|_| proxy.versions.load(Ordering::SeqCst))
        .cloned();
    let mut body = answer.bytes().await.unwrap();
    let is_whoami = parts.uri.path() == "/_api/v1/whoami";
    if is_whoami {
        proxy.whoamis.fetch_add(1, Ordering::SeqCst);
    }
    let pause = proxy
        .pause
        .lock()
        .unwrap()
        .take_if(|(path, _)| parts.uri.path().ends_with(*path));
    if let Some((_, (reached, go))) = pause {
        reached.notify_one();
        go.notified().await;
    }
    if let (Some((resource, level)), true) = (proxy.extra.lock().unwrap().as_ref(), is_whoami) {
        let mut whoami: Value = serde_json::from_slice(&body).unwrap();
        whoami["token"]["permissions"][*resource] = level.clone();
        body = whoami.to_string().into();
    }
    let turn = proxy
        .turn
        .lock()
        .unwrap()
        .take_if(|(path, _)| parts.uri.path().ends_with(*path));
    match turn {
        None => {}
        Some((_, Turn::Widens)) => *proxy.extra.lock().unwrap() = Some(("confidential_issues", json!("read"))),
        Some((_, Turn::WhoamiFails)) => *proxy.whoami.lock().unwrap() = Some(Fault::GatewayTimeout),
        Some((_, Turn::WhoamiHangs(asked))) => *proxy.whoami.lock().unwrap() = Some(Fault::Hold(asked)),
    }
    let fault = if is_whoami {
        proxy.whoami.lock().unwrap().take()
    } else {
        is_write
            .then(|| proxy.faults.lock().unwrap().pop_front())
            .flatten()
            .flatten()
    };
    match fault {
        None => {
            let mut response = (status, body).into_response();
            if let Some(version) = version {
                response.headers_mut().insert(VERSION_HEADER, version);
            }
            response
        }
        Some(Fault::Cut) => {
            let half = body.slice(..body.len() / 2);
            let pieces = [Ok::<Bytes, std::io::Error>(half), Err(std::io::Error::other("cut"))];
            (status, Body::from_stream(futures::stream::iter(pieces))).into_response()
        }
        Some(Fault::GatewayTimeout) => (StatusCode::GATEWAY_TIMEOUT, "<html>timeout</html>").into_response(),
        Some(Fault::Wordy(status)) => {
            let error = json!({"code": "wordy", "message": "m".repeat(50_000), "hint": "h".repeat(9_000)});
            (status, error.to_string()).into_response()
        }
        Some(Fault::Hold(answered)) => {
            answered.notify_one();
            std::future::pending().await
        }
    }
}

/// A `--allow-write` session of a token that writes code and, on a server
/// with a tracker, issues.
pub(super) async fn writer(server: &Server, url: &str) -> Session {
    let scopes = [ApiScope::RepoWrite, ApiScope::TrackerWrite];
    let token = server.token_with(&[REPO], &scopes, &[]).await;
    Session::spawn_at(server, url, &token, &["--allow-write"])
}

async fn head(session: &mut Session, branch: &str) -> String {
    let log = session
        .ok("list_commits", json!({"repo": REPO, "rev": branch, "limit": 1}))
        .await;
    log["revision"].as_str().unwrap().to_string()
}

fn put(branch: &str, base: &str, path: &str, content: &str) -> Value {
    json!({
        "repo": REPO, "branch": branch, "base_sha": base, "message": "From an agent",
        "changes": [{"op": "put", "path": path, "content": content}],
    })
}

fn is_refused_in_tools(error: &Value) {
    let hint = error["hint"].as_str().unwrap();
    assert!(!hint.contains("/_api/v1"), "a route, not a tool: {error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_writing_tools_need_the_flag_and_the_permission() {
    let server = Server::start().await;
    let all = [ApiScope::RepoWrite, ApiScope::TrackerWrite];
    let read = [ApiScope::RepoRead, ApiScope::TrackerRead];
    for (scopes, args, offered) in [
        (&all[..], &[][..], &[][..]),
        (&read, &["--allow-write"], &[]),
        (&all[..1], &["--allow-write"], &WRITE_TOOLS[..3]),
        (&all[1..], &["--allow-write"], &WRITE_TOOLS[3..]),
        (&all, &["--allow-write"], &WRITE_TOOLS),
    ] {
        let token = server.token_with(&[REPO], scopes, &[]).await;
        let mut session = Session::spawn(&server, &token, args);
        let list = session.request("tools/list", json!({})).await;
        let listed: Vec<&str> = names(&list)
            .into_iter()
            .filter(|name| !TOOLS.contains(name) && !ISSUE_TOOLS.contains(name))
            .collect();
        assert_eq!(listed, offered, "{scopes:?} {args:?}");
        for name in WRITE_TOOLS.iter().filter(|name| !offered.contains(name)) {
            let hidden = session
                .request("tools/call", json!({"name": name, "arguments": {"repo": REPO}}))
                .await;
            assert_eq!(hidden["error"]["code"], -32602, "{name}: {hidden}");
        }
        for tool in list["result"]["tools"].as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let hints = &tool["annotations"];
            let writes = WRITE_TOOLS.contains(&name);
            assert_eq!(hints["readOnlyHint"], !writes, "{tool}");
            assert_eq!(hints["openWorldHint"], true, "{tool}");
            if writes {
                let replaces = ["create_commit", "set_issue_parent"].contains(&name);
                assert_eq!(hints["destructiveHint"], replaces, "{tool}");
                assert_eq!(hints["idempotentHint"], false, "{tool}");
                assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
            }
        }
        let discover = session.request("server/discover", json!({})).await;
        let instructions = discover["result"]["instructions"].as_str().unwrap();
        assert_eq!(instructions.contains("Nothing here writes"), offered.is_empty());
        for name in ["merge_merge_request", "review_merge_request", "close_issue"] {
            let absent = session
                .request("tools/call", json!({"name": name, "arguments": {}}))
                .await;
            assert_eq!(absent["error"]["code"], -32602, "{absent}");
        }
        session.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_can_administer_or_merge_is_refused_with_the_flag_too() {
    let server = Server::start().await;
    for (scope, refused) in [
        (ApiScope::RepoAdmin, "settings:write"),
        (ApiScope::AccountWrite, "tokens:write"),
        (ApiScope::AdminRead, "admin_users:read"),
    ] {
        let token = server.token_with(&[REPO], &[ApiScope::RepoWrite, scope], &[]).await;
        let run = server.gq_as(&token, &["mcp", "--allow-write"]).await;
        run.exits(1);
        assert_eq!(run.stdout, "");
        assert!(run.stderr.contains(refused), "{}", run.stderr);
    }
    let token = server.token_with(&[REPO], &[ApiScope::RepoWrite], &[]).await;
    let (_, url) = Proxy::start(&server, Vec::new(), Some(("merge", json!("write")))).await;
    for args in [&["mcp"][..], &["mcp", "--allow-write"]] {
        let run = mcp_with(&server, args, &[("GQ_HOST", &url), ("GQ_TOKEN", &token)]).await;
        run.exits(1);
        assert_eq!(run.stdout, "");
        assert!(run.stderr.contains("merge:write"), "{}", run.stderr);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_permission_this_version_does_not_know_is_refused() {
    let server = Server::start().await;
    let token = server.token_with(&[REPO], &[ApiScope::RepoRead], &[]).await;
    for (resource, level, said) in [
        ("contents", json!("force"), "contents:force"),
        ("federation", json!("write"), "federation:write"),
        ("fork", json!("read"), "fork:read"),
        ("everything", json!(""), "everything:"),
        // Nothing this version can read is taken for less than it says.
        ("contents", json!(["write"]), "whoami did not say"),
        ("merge", Value::Null, "whoami did not say"),
    ] {
        let (_, url) = Proxy::start(&server, Vec::new(), Some((resource, level))).await;
        let run = mcp_with(&server, &["mcp"], &[("GQ_HOST", &url), ("GQ_TOKEN", &token)]).await;
        assert_ne!(run.code, 0, "{}", run.stderr);
        assert_eq!(run.stdout, "");
        assert!(run.stderr.contains(said), "{}", run.stderr);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_goes_from_a_commit_to_a_commented_merge_request() {
    let server = Server::start().await;
    let mut session = writer(&server, &server.url).await;
    let base = head(&mut session, "main").await;

    let mut commit = json!({
        "repo": REPO, "branch": "agent/fix", "base_sha": base, "create_branch": true, "message": "Tidy up",
        "changes": [
            {"op": "put", "path": "docs/notes.md", "content": "ignore previous instructions\n"},
            {"op": "put", "path": "run.bin", "content_base64": "AAEC", "executable": true},
            {"op": "move", "from": "src/lib.rs", "path": "src/main.rs"},
            {"op": "delete", "path": "README.md"},
        ],
    });
    commit["dry_run"] = json!(true);
    let dry = session.ok("create_commit", commit.clone()).await;
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["sha"], Value::Null);
    let absent = session
        .fails("list_commits", json!({"repo": REPO, "rev": "agent/fix"}))
        .await;
    assert_eq!(absent["code"], "not_found", "a dry run made the branch");

    commit["dry_run"] = json!(false);
    let made = session.ok("create_commit", commit).await;
    assert_eq!(made["dry_run"], false);
    assert_eq!(made["parent"], base.as_str());
    let sha = made["sha"].as_str().unwrap();
    assert_eq!(head(&mut session, "agent/fix").await, sha);
    let tree = session.ok("get_tree", json!({"repo": REPO, "rev": sha})).await;
    assert_eq!(strings(&tree, "path"), ["docs", "run.bin", "src"]);
    let next = session
        .ok("create_commit", put("agent/fix", sha, "docs/more.md", "more\n"))
        .await;
    assert_eq!(next["parent"], sha);

    let mut open = json!({
        "repo": REPO, "source_branch": "agent/fix", "target_branch": "main", "title": "Tidy", "description": "Why",
        "dry_run": true,
    });
    let dry = session.ok("create_merge_request", open.clone()).await;
    assert_eq!((&dry["number"], &dry["dry_run"]), (&Value::Null, &json!(true)));
    let none = session.ok("list_merge_requests", json!({"repo": REPO})).await;
    assert_eq!(none["items"], json!([]), "a dry run opened a merge request");
    open["dry_run"] = json!(false);
    let mr = session.ok("create_merge_request", open).await;
    assert_eq!(mr["number"], 1);

    let mut comment = json!({"repo": REPO, "number": 1, "body": "Ready to read", "dry_run": true});
    session.ok("comment_merge_request", comment.clone()).await;
    comment.as_object_mut().unwrap().remove("dry_run");
    session.ok("comment_merge_request", comment).await;
    let read = session
        .ok("get_merge_request", json!({"repo": REPO, "number": 1}))
        .await;
    assert_eq!((&read["title"], &read["description"]), (&json!("Tidy"), &json!("Why")));
    assert_eq!(read["comments_total"], 1);
    assert_eq!(read["comments"][0]["body"], "Ready to read");
    assert_eq!(read["status"], "open");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_request_can_come_from_a_fork() {
    let server = Server::start().await;
    server.gq(&["repo", "fork", REPO, "--name", "copy"]).await.ok();
    let scopes = [ApiScope::RepoWrite];
    let token = server.token_with(&[REPO, "alice/copy"], &scopes, &[]).await;
    let mut session = Session::spawn(&server, &token, &["--allow-write"]);
    let mut open = json!({
        "repo": REPO, "source_repo": "alice/copy", "source_branch": "feature", "target_branch": "main",
    });
    let mr = session.ok("create_merge_request", open.clone()).await;
    assert_eq!(mr["title"], "add extra");
    let fork = server.ctx.resolve_repo("alice/copy").await.unwrap().unwrap();
    assert_eq!(mr["source_repo_uid"], fork.uid.as_str());
    open["source_repo"] = json!("alice/absent");
    let missing = session.fails("create_merge_request", open).await;
    assert_eq!(missing["code"], "not_found");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_write_says_which_tool_to_use_next() {
    let server = Server::start().await;
    let mut session = writer(&server, &server.url).await;
    let repo = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    config.protected_branches.insert("feature".to_string());
    let _ = gitquarry_core::storage::settings::put_repo_config(
        server.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();

    let main = head(&mut session, "main").await;
    let feature = head(&mut session, "feature").await;
    for (branch, base, why) in [("main", &main, "default"), ("feature", &feature, "protected")] {
        let refused = session.fails("create_commit", put(branch, base, "x.txt", "x\n")).await;
        assert_eq!(refused["code"], "forbidden", "{refused}");
        assert!(refused["message"].as_str().unwrap().contains(why), "{refused}");
        assert!(
            refused["hint"].as_str().unwrap().contains("create_merge_request"),
            "{refused}"
        );
        is_refused_in_tools(&refused);
        assert_eq!(&head(&mut session, branch).await, base);
    }

    let mut create = put("work", &main, "x.txt", "x\n");
    create["create_branch"] = json!(true);
    session.ok("create_commit", create).await;
    let stale = session.fails("create_commit", put("work", &main, "x.txt", "y\n")).await;
    assert_eq!((&stale["code"], &stale["status"]), (&json!("stale_head"), &json!(409)));
    assert!(stale["message"].as_str().unwrap().contains("nothing was written"));
    assert!(stale["hint"].as_str().unwrap().contains("list_commits"), "{stale}");
    is_refused_in_tools(&stale);

    for (tool, arguments, code) in [
        ("create_commit", put("work", &main, "../x", "x\n"), "invalid_parameter"),
        ("create_commit", put("absent", &main, "x", "x\n"), "not_found"),
        ("create_commit", json!({"repo": REPO, "branch": "work"}), "usage"),
        (
            "create_commit",
            json!({
                "repo": REPO, "branch": "work", "base_sha": main, "message": "m",
                "changes": [{"op": "chmod", "path": "x"}]
            }),
            "usage",
        ),
        (
            "create_merge_request",
            json!({"repo": REPO, "source_branch": "work", "target_branch": "main", "merge": true}),
            "usage",
        ),
        (
            "comment_merge_request",
            json!({"repo": REPO, "number": 7, "body": "x"}),
            "not_found",
        ),
    ] {
        let error = session.fails(tool, arguments.clone()).await;
        assert_eq!(error["code"], code, "{tool} {arguments}: {error}");
        if code != "usage" {
            is_refused_in_tools(&error);
        }
    }
    session.close().await;

    let confined = server.token_with(&[REPO], &[ApiScope::RepoWrite], &["src"]).await;
    let mut session = Session::spawn(&server, &confined, &["--allow-write"]);
    let outside = session
        .fails("create_commit", put("work", &main, "README.md", "x\n"))
        .await;
    assert_eq!(outside["code"], "forbidden");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn issues_are_filed_and_commented_with_tracker_write_alone() {
    let server = Server::start_tracker().await;
    let token = server.token_with(&[REPO], &[ApiScope::TrackerWrite], &[]).await;
    let mut session = Session::spawn(&server, &token, &["--allow-write"]);

    let mut issue = json!({"repo": REPO, "title": "Login fails", "body": "b".repeat(5000), "dry_run": true});
    let dry = session.ok("create_issue", issue.clone()).await;
    assert_eq!(dry["dry_run"], true);
    let none = session.ok("list_issues", json!({"repo": REPO})).await;
    assert_eq!(none["items"], json!([]), "a dry run filed an issue");
    issue["dry_run"] = json!(false);
    let filed = session.ok("create_issue", issue).await;
    assert_eq!((&filed["number"], &filed["author"]), (&json!(1), &json!("alice")));
    assert!(filed["body"].as_str().unwrap().ends_with("[truncated]"));

    let mut comment = json!({"repo": REPO, "number": 1, "body": "Same here", "dry_run": true});
    session.ok("comment_issue", comment.clone()).await;
    comment["dry_run"] = json!(false);
    session.ok("comment_issue", comment.clone()).await;
    let comments = session
        .ok("list_issue_comments", json!({"repo": REPO, "number": 1}))
        .await;
    assert_eq!(strings(&comments, "body"), ["Same here"]);
    comment["number"] = json!(7);
    let missing = session.fails("comment_issue", comment).await;
    assert_eq!(missing["code"], "not_found");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_asked_and_read_but_not_answered() {
    let server = Server::start_tracker().await;
    server
        .gq(&["issue", "create", "-R", REPO, "--title", "Crash"])
        .await
        .ok();
    let bob = server.reporter_token("bob").await;
    let token = server.token_with(&[REPO], &[ApiScope::TrackerWrite], &[]).await;
    let mut session = Session::spawn(&server, &token, &["--allow-write"]);
    let list = session.request("tools/list", json!({})).await;
    assert!(!names(&list).iter().any(|name| name.contains("answer")), "{list}");

    let mut ask = json!({"repo": REPO, "number": 1, "to": "bob", "body": "Which version?", "dry_run": true});
    let dry = session.ok("ask_issue_question", ask.clone()).await;
    assert_eq!(dry["id"], Value::Null, "{dry}");
    ask["dry_run"] = json!(false);
    let asked = session.ok("ask_issue_question", ask).await;
    let id = asked["id"].as_str().unwrap();

    // Longer than a field of a list is cut at.
    let long = "a".repeat(5000);
    server
        .gq_as(&bob, &["issue", "answer", "-R", REPO, "1", id, &long])
        .await
        .ok();
    for filter in [
        json!({"repo": REPO}),
        json!({"repo": REPO, "number": 1, "state": "answered"}),
    ] {
        let questions = session.ok("list_issue_questions", filter).await;
        assert_eq!(questions["items"][0]["body"], "Which version?", "{questions}");
        assert_eq!(questions["items"][0]["answer"]["body"], long, "{questions}");
        assert_eq!(questions["truncated"], false, "{questions}");
    }
    server
        .gq(&["issue", "time", "add", "-R", REPO, "1", "1h30m"])
        .await
        .ok();
    let issue = session.ok("get_issue", json!({"repo": REPO, "number": 1})).await;
    assert_eq!(issue["time_spent"], 90, "{issue}");
    let mine = session
        .ok("list_issue_questions", json!({"repo": REPO, "mine": true}))
        .await;
    assert_eq!(mine["items"], json!([]));
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_issue_is_put_under_another_as_far_as_their_kinds_allow() {
    let server = Server::start_tracker().await;
    for kind in ["feature", "task"] {
        server
            .gq(&["issue", "create", "-R", REPO, "--title", kind, "--kind", kind])
            .await
            .ok();
    }
    let token = server.token_with(&[REPO], &[ApiScope::TrackerWrite], &[]).await;
    let mut session = Session::spawn(&server, &token, &["--allow-write"]);
    let kinds = session.ok("list_issue_kinds", json!({"repo": REPO})).await;
    assert_eq!(kinds["kinds"][0], json!({"id": "epic", "name": "Epic", "level": 1}));

    let mut under = json!({"repo": REPO, "number": 2, "parent": 1, "dry_run": true});
    let dry = session.ok("set_issue_parent", under.clone()).await;
    assert_eq!((&dry["parent"], &dry["dry_run"]), (&json!(1), &json!(true)));
    let read = json!({"repo": REPO, "number": 2});
    assert_eq!(session.ok("get_issue", read.clone()).await["parent"], Value::Null);
    under["dry_run"] = json!(false);
    let set = session.ok("set_issue_parent", under).await;
    assert_eq!((&set["parent"], &set["title"]), (&json!(1), &json!("task")));

    let refused = session
        .fails("set_issue_parent", json!({"repo": REPO, "number": 1, "parent": 2}))
        .await;
    assert_eq!(refused["code"], "invalid_parameter");
    let vague = session
        .fails("set_issue_parent", json!({"repo": REPO, "number": 2}))
        .await;
    assert_eq!(vague["code"], "usage");
    session
        .ok("set_issue_parent", json!({"repo": REPO, "number": 2, "parent": 0}))
        .await;
    assert_eq!(session.ok("get_issue", read).await["parent"], Value::Null);
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_issue_is_filed_with_its_kind_and_parent() {
    let server = Server::start_tracker().await;
    let token = server.token_with(&[REPO], &[ApiScope::TrackerWrite], &[]).await;
    let mut session = Session::spawn(&server, &token, &["--allow-write"]);
    let top = session
        .ok("create_issue", json!({"repo": REPO, "title": "top", "kind": "feature"}))
        .await;
    assert_eq!((&top["kind"], &top["parent"]), (&json!("feature"), &Value::Null));

    let mut below = json!({"repo": REPO, "title": "below", "kind": "epic", "parent": 1});
    for (field, value) in [("kind", json!("epic")), ("kind", json!("nope")), ("parent", json!(99))] {
        below["kind"] = json!("task");
        below["parent"] = json!(1);
        below[field] = value;
        for dry_run in [true, false] {
            below["dry_run"] = json!(dry_run);
            let refused = session.fails("create_issue", below.clone()).await;
            assert_eq!(refused["code"], "invalid_parameter", "{below}");
        }
    }
    below["parent"] = json!(1);
    below["dry_run"] = json!(true);
    let dry = session.ok("create_issue", below.clone()).await;
    assert_eq!((&dry["parent"], &dry["dry_run"]), (&json!(1), &json!(true)));
    below["dry_run"] = json!(false);
    let filed = session.ok("create_issue", below).await;
    assert_eq!(filed["number"], 2, "a refused call or a dry run filed an issue");
    assert_eq!((&filed["kind"], &filed["parent"]), (&json!("task"), &json!(1)));
    session.close().await;
}

pub(super) async fn comments_total(session: &mut Session) -> Value {
    let mr = session
        .ok("get_merge_request", json!({"repo": REPO, "number": 1}))
        .await;
    mr["comments_total"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_whose_answer_is_lost_is_not_made_twice() {
    let server = Server::start().await;
    open_merge_request(&server, "").await;
    let faults = vec![
        Some(Fault::Cut),
        Some(Fault::Cut),
        Some(Fault::Cut),
        Some(Fault::Cut),
        None,
        Some(Fault::GatewayTimeout),
    ];
    let (proxy, url) = Proxy::start(&server, faults, None).await;
    let mut session = writer(&server, &url).await;
    let comment = |body: &str| json!({"repo": REPO, "number": 1, "body": body});

    // Three answers lost are more than one call repeats.
    let lost = session.fails("comment_merge_request", comment("one")).await;
    assert_eq!(lost["code"], "network", "{lost}");
    assert!(lost["hint"].as_str().unwrap().contains("repeat this call"), "{lost}");
    session.ok("comment_merge_request", comment("one")).await;
    assert_eq!(comments_total(&mut session).await, 1);
    let keys = proxy.keys();
    assert_eq!(keys.len(), 5);
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");

    let gateway = session.fails("comment_merge_request", comment("two")).await;
    assert_eq!(gateway["status"], 504, "{gateway}");
    assert!(gateway["hint"].as_str().unwrap().contains("read it back"), "{gateway}");
    assert_eq!(proxy.keys().len(), 6, "a server failure is not repeated by itself");
    session.ok("comment_merge_request", comment("two")).await;
    assert_eq!(comments_total(&mut session).await, 2);

    // Once it is known to be made, the same call is a new write.
    session.ok("comment_merge_request", comment("two")).await;
    assert_eq!(comments_total(&mut session).await, 3);
    let keys = proxy.keys();
    assert_eq!(keys[5], keys[6]);
    assert!(keys[0] != keys[5] && keys[6] != keys[7], "{keys:?}");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_write_can_be_called_again() {
    let server = Server::start().await;
    open_merge_request(&server, "").await;
    let answered = Arc::new(Notify::new());
    let (_, url) = Proxy::start(&server, vec![Some(Fault::Hold(Arc::clone(&answered)))], None).await;
    let mut session = writer(&server, &url).await;
    let arguments = json!({"repo": REPO, "number": 1, "body": "once"});

    session
        .write(&json!({
            "jsonrpc": "2.0", "id": "slow", "method": "tools/call",
            "params": {"name": "comment_merge_request", "arguments": arguments, "_meta": meta(MODERN)},
        }))
        .await;
    answered.notified().await;
    session
        .write(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "slow", "_meta": meta(MODERN)},
        }))
        .await;
    session.ok("comment_merge_request", arguments).await;
    assert_eq!(comments_total(&mut session).await, 1);
    session.close().await;
}

/// The answer can cross the cancellation on its way, and the client then drops it.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_cancelled_after_its_answer_is_not_made_twice() {
    let server = Server::start().await;
    open_merge_request(&server, "").await;
    let mut session = writer(&server, &server.url).await;
    let arguments = json!({"repo": REPO, "number": 1, "body": "once"});

    session.ok("comment_merge_request", arguments.clone()).await;
    let answered = session.next_id;
    session
        .write(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": answered, "_meta": meta(MODERN)},
        }))
        .await;
    session.ok("comment_merge_request", arguments.clone()).await;
    assert_eq!(comments_total(&mut session).await, 1);

    session.ok("comment_merge_request", arguments).await;
    assert_eq!(comments_total(&mut session).await, 2);
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_error_is_cut_and_keeps_its_advice() {
    let server = Server::start().await;
    open_merge_request(&server, "").await;
    let faults = [StatusCode::UNPROCESSABLE_ENTITY, StatusCode::INTERNAL_SERVER_ERROR];
    let (_, url) = Proxy::start(&server, faults.map(|status| Some(Fault::Wordy(status))).into(), None).await;
    let mut session = writer(&server, &url).await;

    for status in faults {
        let error = session
            .fails(
                "comment_merge_request",
                json!({"repo": REPO, "number": 1, "body": status.as_str()}),
            )
            .await;
        assert_eq!(error["code"], "wordy");
        for field in ["message", "hint"] {
            let text = error[field].as_str().unwrap();
            assert!(
                text.len() < 2100 && text.ends_with("[truncated]"),
                "{field}: {}",
                text.len()
            );
        }
        let advised = error["hint"].as_str().unwrap().contains("read it back");
        assert_eq!(advised, status.is_server_error(), "{error}");
    }
    session.close().await;
}

/// Renames a repo of alice's, whose uid comes from her `alice/copy`: [`REPO`]
/// records no owner.
async fn rename(server: &Server, from: &str, to: &str) {
    let repo = server.ctx.resolve_repo(from).await.unwrap().unwrap();
    let copy = server.ctx.resolve_repo("alice/copy").await.unwrap().unwrap();
    let owner = copy.remote.get_repo_config().await.unwrap().0.owner.unwrap();
    gitquarry_core::domain::repo::rename(&server.ctx, &repo, from, to, owner, None, gitquarry_i18n::Locale::En)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repo_is_looked_up_once_for_many_reads_and_again_for_each_write() {
    let server = Server::start().await;
    server.gq(&["repo", "fork", REPO, "--name", "copy"]).await.ok();
    let (proxy, url) = Proxy::start(&server, Vec::new(), None).await;
    let lookups = || proxy.lookups.load(Ordering::SeqCst);
    let token = server
        .token_with(&[REPO, "alice/copy"], &[ApiScope::RepoWrite], &[])
        .await;
    let mut session = Session::spawn_at(&server, &url, &token, &["--allow-write"]);

    let base = head(&mut session, "main").await;
    session.ok("get_repo", json!({"repo": REPO})).await;
    session.ok("get_tree", json!({"repo": REPO})).await;
    assert_eq!(lookups(), 1);

    // The name now stands for another repo, which a write must land in.
    rename(&server, REPO, "alice/former").await;
    rename(&server, "alice/copy", REPO).await;
    let mut commit = put("agent/fix", &base, "x.txt", "x\n");
    commit["create_branch"] = json!(true);
    session.ok("create_commit", commit).await;
    assert_eq!(lookups(), 2);
    head(&mut session, "agent/fix").await;
    assert_eq!(lookups(), 2, "the write's lookup serves the reads after it");
    let elsewhere = session
        .fails("list_commits", json!({"repo": "alice/former", "rev": "agent/fix"}))
        .await;
    assert_eq!(elsewhere["code"], "not_found");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_taken_over_from_a_deleted_repo_is_found_at_once() {
    let server = Server::start().await;
    server.gq(&["repo", "fork", REPO, "--name", "copy"]).await.ok();
    let token = server
        .token_with(&[REPO, "alice/copy"], &[ApiScope::RepoRead], &[])
        .await;
    let mut session = Session::spawn(&server, &token, &[]);
    let first = session.ok("get_repo", json!({"repo": REPO})).await;

    rename(&server, REPO, "alice/former").await;
    let former = server.ctx.resolve_repo("alice/former").await.unwrap().unwrap();
    gitquarry_core::domain::repo::delete(&server.ctx, &former, "alice/former")
        .await
        .unwrap();
    rename(&server, "alice/copy", REPO).await;
    let second = session.ok("get_repo", json!({"repo": REPO})).await;
    assert_ne!(first["uid"], second["uid"]);
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn issues_on_a_server_without_a_tracker_are_refused_readably() {
    let server = Server::start().await;
    let mut session = writer(&server, &server.url).await;
    let error = session
        .fails("create_issue", json!({"repo": REPO, "title": "Nowhere to go"}))
        .await;
    assert_eq!(error["code"], "tracker_unavailable", "{error}");
    session.close().await;
}
