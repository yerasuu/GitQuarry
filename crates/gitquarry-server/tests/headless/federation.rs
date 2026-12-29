//! An instance with `[web] enabled = false` as a federation node. Node B is
//! the real server, run by commands alone; node A has its UI, and everything
//! its users do with B goes through A's own pages and B's public port.

use crate::instance::{Instance, PASSPHRASE, Server};
use axum::Router;
use axum::http::StatusCode;
use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::auth::domain::user::set_repo_perm;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::peer_guard::PeerTransport;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::GossipCandidateWire;
use gitquarry_federation::state::FederationState;
use gitquarry_i18n::Locale;
use gitquarry_test_support::module_process::free_port;
use gitquarry_test_support::private_file::write_private;
use gitquarry_test_support::{PASSWORD, Session, Work, federation_state, git, user};
use gitquarry_wire::ipc::AcceptedTokens;
use s3db::Entity;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// What [`federation_state`] sends to core and core has to accept.
const TOKEN: &str = "unused";
const REPO: &str = "root/demo";

async fn serve(app: Router, port: u16) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap()
    });
}

/// The federation process of the instance `name`, over core's own bucket.
async fn serve_federation(root: &Path, core: &AppContext, name: &str, url: &str, port: u16, core_port: u16) {
    let state = federation_state(
        &root.join("unused-federation-bucket"),
        &format!("http://127.0.0.1:{core_port}/_internal"),
    );
    let state = FederationState {
        backend: core.backend(),
        cipher: Arc::clone(&core.cipher),
        self_announce: Some(candidate(name, url)),
        rate_limit_public_max: 10_000,
        ..Arc::into_inner(state).unwrap()
    };
    serve(gitquarry_federation::web::router(Arc::new(state)), port).await;
}

fn candidate(name: &str, url: &str) -> GossipCandidateWire {
    GossipCandidateWire {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
    }
}

/// Node A, with its UI: its router, and `alice` (admin) logged in to it.
async fn node_a(root: &Path) -> (Router, Session, String) {
    let (web, internal, federation) = (free_port(), free_port(), free_port());
    let url = format!("http://127.0.0.1:{web}");
    let ctx = Arc::new(AppContext {
        federation: Some(FederationLink {
            base_url: format!("http://127.0.0.1:{federation}"),
            internal_token: TOKEN.to_string(),
            http: gitquarry_wire::ipc::loopback_client().unwrap(),
            peer_transport: PeerTransport::AllowInsecure,
        }),
        ..gitquarry_test_support::ctx(root)
    });
    user(&ctx, "alice", true).await;
    serve_federation(root, &ctx, "node-a", &url, federation, internal).await;
    let internal_ctx = Arc::clone(&ctx);
    tokio::spawn(async move {
        let accepted = AcceptedTokens::new(TOKEN.to_string(), None);
        gitquarry_core::internal_api::run_server(&format!("127.0.0.1:{internal}"), internal_ctx, accepted)
            .await
            .unwrap()
    });
    let app = gitquarry_webui::webui::router(ctx);
    serve(app.clone(), web).await;
    let alice = Session::login(&app, "alice").await;
    (app, alice, url)
}

/// Node B, set up and run without a browser. `root/demo` is public, with a
/// `topic` branch to propose; `bob` is the account A's users act with here.
async fn node_b(root: &Path) -> (Instance, Server) {
    let (web, internal, federation) = (free_port(), free_port(), free_port());
    let instance = Instance::new(
        root,
        &format!(
            "[web]\nenabled = false\n[federation]\ninternal_bind = \"127.0.0.1:{internal}\"\n\
             internal_token = {TOKEN:?}\nfederation_url = \"http://127.0.0.1:{federation}\"\n\
             allow_insecure_peers = true\n"
        ),
    );
    let url = format!("http://127.0.0.1:{web}");
    write_private(
        root.join("gitquarry-federation.toml"),
        format!(
            "driver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n\
             instance_name = \"node-b\"\nlisten = \"127.0.0.1:{federation}\"\n\
             core_internal_url = \"http://127.0.0.1:{internal}/_internal\"\ninternal_token = {TOKEN:?}\n\
             own_web_base_url = {url:?}\nown_git_base_url = {url:?}\nallow_insecure_peers = true\n",
            instance.bucket().to_string_lossy()
        ),
    )
    .unwrap();
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");

    let ctx = instance.ctx().await;
    user(&ctx, "bob", false).await;
    let owner = repo::resolve_owner_ref(&ctx, "root").await.unwrap();
    let resolved = repo::create(&ctx, REPO, None, owner, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("README.md", "made on node b\n")], "first").await;
    git(work.path(), &["checkout", "-q", "-b", "topic"]).await;
    work.commit(&[("feature.txt", "new\n")], "a feature").await;
    work.push(&resolved, "refs/heads/main").await;
    let _ = set_repo_perm(&ctx, "bob", REPO, Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    serve_federation(root, &ctx, "node-b", &url, federation, internal).await;
    let server = Server::start(&instance, web);
    let remote = format!("http://root:pw@127.0.0.1:{web}/{REPO}");
    git(work.path(), &["push", "-q", &remote, "topic:pushed"]).await;
    (instance, server)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_without_a_ui_is_linked_browsed_forked_and_proposed_to() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, alice, _) = node_a(dir_a.path()).await;
    let (b, b_server) = node_b(dir_b.path()).await;
    let b_url = b_server.url();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(http.get(format!("{b_url}/_readyz")).send().await.unwrap().status(), 200);
    assert_eq!(http.get(format!("{b_url}/{REPO}")).send().await.unwrap().status(), 404);

    // Link, from A's page.
    let link = [
        ("action", "add_peer"),
        ("name", "node-b"),
        ("web_base_url", b_url.as_str()),
        ("git_base_url", b_url.as_str()),
        ("reauth", PASSWORD),
    ];
    let page = alice.post(&a, "/_peers", &link).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(&b_url), "not linked: {}", page.body);

    // List, browse (which fetches over git) and search.
    let listed: serde_json::Value = http
        .get(format!("{b_url}/_api/repos"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(listed.to_string().contains(REPO), "{listed}");
    let page = alice
        .get(&a, &format!("/_remote/node-b/{REPO}?view=blob&ref=main&path=README.md"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("made on node b"), "{}", page.body);
    let page = alice.get(&a, "/_search?q=README").await;
    assert!(page.body.contains(&format!("/_remote/node-b/{REPO}")), "{}", page.body);

    // Fork.
    let fork = [
        ("source", REPO),
        ("peer", "node-b"),
        ("namespace", "alice"),
        ("name", "copy"),
    ];
    let page = alice.post(&a, &format!("/_fork/{REPO}"), &fork).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let page = alice.get(&a, "/alice/copy?view=blob&ref=main&path=README.md").await;
    assert!(page.body.contains("made on node b"), "{}", page.body);

    // A merge request and a comment, with a token B's operator gave out.
    let read = [
        "federation",
        "token",
        "create",
        "--user",
        "bob",
        "--label",
        "read",
        "--repo",
        REPO,
        "--show",
    ];
    let read_only = b.ok(&read, "");
    let token = b.ok(&[&read[..], &["--write"]].concat(), "");
    let propose = |token: &str| {
        http.post(format!("{b_url}/_api/pulls"))
            .bearer_auth(token.trim())
            .json(&serde_json::json!({
                "repo": REPO, "source_branch": "topic", "target_branch": "main", "title": "From afar",
            }))
            .send()
    };
    assert_eq!(propose(&read_only).await.unwrap().status(), 403);
    let opened = propose(&token).await.unwrap();
    assert!(opened.status().is_success(), "{}", opened.text().await.unwrap());

    let credential = [
        ("action", "link_peer"),
        ("peer", "node-b"),
        ("secret", token.trim()),
        ("label", "bob"),
    ];
    let page = alice.post(&a, "/_account/tokens", &credential).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let trail = alice.get(&a, "/_audit").await.body;
    for action in ["peer.add", "peer_credential.link"] {
        assert!(trail.contains(action), "no {action} entry: {trail}");
    }
    assert!(!trail.contains(token.trim()), "the credential is in the audit trail");
    let page = alice.get(&a, &format!("/_remote/node-b/{REPO}?view=merges")).await;
    assert!(page.body.contains("From afar"), "{}", page.body);
    let comment = [
        ("peer", "node-b"),
        ("repo", REPO),
        ("number", "1"),
        ("body", "    let a;\r\n\r\nLooks good from A\r\n"),
    ];
    let page = alice.post(&a, "/_remote_pulls/comment", &comment).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location(), format!("/_remote/node-b/{REPO}?view=merge&number=1"));
    let flashed = |(_, v): (_, &axum::http::HeaderValue)| v.as_bytes().starts_with(b"gq_flash=");
    assert!(!page.headers.iter().any(flashed), "{:?}", page.headers);
    let detail = http
        .get(format!("{b_url}/_api/pulls/detail?repo={REPO}&number=1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        detail.contains(r#""    let a;\n\nLooks good from A""#) && detail.contains("bob"),
        "{detail}"
    );

    // Opened from A's own form, by the account the token is for.
    let form = alice.get(&a, &format!("/_remote/node-b/{REPO}?view=new_merge")).await;
    assert!(form.body.contains("/_remote_pulls/create"), "{}", form.body);
    let create = |repo: &'static str, branch: &'static str| {
        let form = [
            ("peer", "node-b"),
            ("repo", repo),
            ("source_branch", branch),
            ("target_branch", "main"),
            ("title", "Opened on A"),
        ];
        let (a, alice) = (&a, &alice);
        async move { alice.post(a, "/_remote_pulls/create", &form).await }
    };
    let page = create(REPO, "topic").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location(), format!("/_remote/node-b/{REPO}?view=merge&number=2"));
    let page = alice.get(&a, page.location()).await;
    assert!(
        page.body.contains("Opened on A") && page.body.contains("bob"),
        "{}",
        page.body
    );
    let trail = alice.get(&a, "/_audit").await.body;
    for (action, number) in [("merge_request.comment", 1), ("merge_request.create", 2)] {
        assert!(trail.contains(action), "no {action} entry: {trail}");
        assert!(trail.contains(&format!("_remote/node-b/{REPO}!{number}")), "{trail}");
    }

    // B's own trail names the account there, and nothing A was refused.
    let ctx = b.ctx().await;
    let trail = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    let mut federated: Vec<_> = trail
        .iter()
        .filter(|e| e.detail.as_deref() == Some("via=federation"))
        .map(|e| format!("{} {} {}", e.actor, e.action, e.target))
        .collect();
    federated.sort();
    assert_eq!(
        federated,
        [
            format!("bob merge_request.comment {REPO}!1"),
            format!("bob merge_request.create {REPO}!1"),
            format!("bob merge_request.create {REPO}!2"),
        ]
    );

    let page = create(REPO, "nowhere").await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    assert!(page.body.contains("check that both branches exist"), "{}", page.body);
    let owner = repo::resolve_owner_ref(&b.ctx().await, "root").await.unwrap();
    repo::create(&b.ctx().await, "root/secret", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let (secret, absent) = (create("root/secret", "main").await, create("root/absent", "main").await);
    assert_eq!(secret.status, StatusCode::BAD_REQUEST);
    assert!(secret.body.contains("there are no such repos"), "{}", secret.body);
    assert_eq!(secret.body.replace("root/secret", "root/absent"), absent.body);

    // Revoked, the token opens nothing any more.
    let list = b.ok(&["federation", "token", "list", "--user", "bob"], "");
    let row = list.lines().find(|line| line.contains("read,write")).unwrap();
    let uid = row.split('\t').next().unwrap();
    b.ok(&["federation", "token", "revoke", uid, "--user", "bob"], "");
    assert_eq!(propose(&token).await.unwrap().status(), 401);
}

/// B decides with its own rules: the token A's user pasted opens the merge
/// requests of each repo it covers, and nothing else of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_merge_requests_of_a_repo_a_node_does_not_list_open_with_its_token_alone() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, alice, _) = node_a(dir_a.path()).await;
    let (b, b_server) = node_b(dir_b.path()).await;
    let b_url = b_server.url();
    let ctx = b.ctx().await;
    let hidden = [
        ("root/unlisted", Visibility::Unlisted),
        ("root/limited", Visibility::Limited),
        ("root/private", Visibility::Private),
    ];
    for (name, visibility) in hidden.into_iter().chain([("root/other", Visibility::Private)]) {
        let owner = repo::resolve_owner_ref(&ctx, "root").await.unwrap();
        repo::create(&ctx, name, None, owner, None, visibility)
            .await
            .unwrap()
            .unwrap();
        let _ = set_repo_perm(&ctx, "bob", name, Some(Permission::Reporter), Locale::En)
            .await
            .unwrap();
    }
    let mut create = vec![
        "federation",
        "token",
        "create",
        "--user",
        "bob",
        "--label",
        "hidden",
        "--show",
    ];
    create.extend(hidden.iter().flat_map(|(name, _)| ["--repo", name]));
    let token = b.ok(&create, "");
    // B's server keeps the accounts it read for a moment, and this process
    // changed bob's behind its back.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        for (name, _) in hidden {
            let asked = http.get(format!("{b_url}/_api/pulls?repo={name}"));
            let asked = asked.bearer_auth(token.trim());
            while asked.try_clone().unwrap().send().await.unwrap().status() != 200 {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    })
    .await
    .expect("node B never accepted its own token");

    let link = [
        ("action", "add_peer"),
        ("name", "node-b"),
        ("web_base_url", b_url.as_str()),
        ("git_base_url", b_url.as_str()),
        ("reauth", PASSWORD),
    ];
    alice.post(&a, "/_peers", &link).await;
    let merges = |name: &str| format!("/_remote/node-b/{name}?view=merges");
    for (name, _) in hidden {
        let page = alice.get(&a, &merges(name)).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{name}: {}", page.body);
    }

    let credential = [
        ("action", "link_peer"),
        ("peer", "node-b"),
        ("secret", token.trim()),
        ("label", "bob"),
    ];
    let page = alice.post(&a, "/_account/tokens", &credential).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for (name, _) in hidden {
        let page = alice.get(&a, &merges(name)).await;
        assert_eq!(page.status, StatusCode::OK, "{name}: {}", page.body);
        let page = alice.get(&a, &format!("/_remote/node-b/{name}")).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{name}: {}", page.body);
    }
    let missing = alice.get(&a, &merges("root/absent")).await;
    let uncovered = alice.get(&a, &merges("root/other")).await;
    assert_eq!(uncovered.status, StatusCode::NOT_FOUND, "{}", uncovered.body);
    assert_eq!(uncovered.body.replace("root/other", "root/absent"), missing.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_without_a_ui_links_becomes_a_sister_bans_and_gossips() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, alice, a_url) = node_a(dir_a.path()).await;
    let (b, b_server) = node_b(dir_b.path()).await;
    let b_url = b_server.url();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    let error = b.refused(&["federation", "peer", "access", "node-a", "full"], "");
    assert!(error.contains("no peer is called 'node-a'"), "{error}");
    let dead = format!("http://127.0.0.1:{}", free_port());
    let error = b.refused(
        &[
            "federation",
            "peer",
            "add",
            "dead",
            "--web-url",
            &dead,
            "--git-url",
            &dead,
        ],
        "",
    );
    assert!(error.contains("couldn't reach"), "{error}");
    b.ok(
        &[
            "federation",
            "peer",
            "add",
            "node-a",
            "--web-url",
            &a_url,
            "--git-url",
            &a_url,
        ],
        "",
    );
    b.ok(&["federation", "peer", "access", "node-a", "browse_and_fork"], "");
    b.ok(&["federation", "peer", "rate-limit", "node-a", "500"], "");

    // Sisters once both asked: B with its command, then A on its page.
    let asked = b.ok(&["federation", "sister", "request", "node-a"], "");
    assert!(asked.contains("once 'node-a' requests it too"), "{asked}");
    let link = [
        ("action", "add_peer"),
        ("name", "node-b"),
        ("web_base_url", b_url.as_str()),
        ("git_base_url", b_url.as_str()),
        ("reauth", PASSWORD),
    ];
    alice.post(&a, "/_peers", &link).await;
    alice
        .post(
            &a,
            "/_peers",
            &[("action", "request_sister"), ("name", "node-b"), ("reauth", PASSWORD)],
        )
        .await;
    let list = b.ok(&["federation", "peer", "list"], "");
    let row = list.lines().find(|line| line.starts_with("node-a\t")).unwrap();
    let row: Vec<&str> = row.split('\t').collect();
    assert_eq!(row[1..], [&a_url, &a_url, "browse_and_fork", "500", "confirmed", "no"]);

    // A ban on B reaches its sister A, and lifting it does too.
    let mallory = free_port();
    let same_answers = http.get(format!("{a_url}/_api/instance")).send().await.unwrap();
    let same_answers = same_answers.text().await.unwrap();
    serve(
        Router::new()
            .fallback(move || async move { ([(axum::http::header::CONTENT_TYPE, "application/json")], same_answers) }),
        mallory,
    )
    .await;
    let mallory = format!("http://127.0.0.1:{mallory}");
    b.ok(
        &[
            "federation",
            "peer",
            "add",
            "mallory",
            "--web-url",
            &mallory,
            "--git-url",
            &mallory,
        ],
        "",
    );
    b.ok(&["federation", "peer", "ban", "mallory", "--reason", "sends spam"], "");
    let banned = |url: String| {
        let http = http.clone();
        async move {
            let answer = http.get(format!("{url}/_api/banned-peers")).send().await.unwrap();
            assert_eq!(answer.status(), 200);
            answer.text().await.unwrap()
        }
    };
    for url in [&b_url, &a_url] {
        let list = banned(url.clone()).await;
        assert!(list.contains("mallory") && list.contains("sends spam"), "{url}: {list}");
    }
    let error = b.refused(&["federation", "peer", "remove", "mallory"], "");
    assert!(error.contains("mallory"), "{error}");

    // A second link to it, as versions up to 0.7 allowed: one ban, one unban.
    let bucket = b.ctx().await;
    let (stored, _) = Peer::get(bucket.backend().as_ref(), &bucket.cipher, "mallory")
        .await
        .unwrap();
    let twin = Peer {
        name: "mallory-2".to_string(),
        banned: false,
        ..stored.unwrap()
    };
    let _ = access::put_peer(bucket.backend().as_ref(), &bucket.cipher, &twin, None)
        .await
        .unwrap();
    let ban_column = |list: &str| -> Vec<String> {
        let rows = list.lines().filter(|line| line.starts_with("mallory"));
        rows.map(|row| row.split('\t').next_back().unwrap().to_string())
            .collect()
    };
    let list = b.ok(&["federation", "peer", "list"], "");
    assert_eq!(ban_column(&list), ["sends spam"; 2], "{list}");
    b.ok(&["federation", "peer", "unban", "mallory-2"], "");
    let list = b.ok(&["federation", "peer", "list"], "");
    assert_eq!(ban_column(&list), ["no"; 2], "{list}");
    b.ok(&["federation", "peer", "remove", "mallory-2"], "");
    let list = banned(a_url.clone()).await;
    assert!(!list.contains("mallory"), "{list}");
    b.ok(&["federation", "peer", "remove", "mallory"], "");

    // Gossip: B takes an announce and vouches for whom it linked.
    let announce = serde_json::json!({ "instance": candidate("node-a", &a_url) });
    let answer = http
        .post(format!("{b_url}/_federation/gossip/announce"))
        .json(&announce)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    let peers = http
        .get(format!("{b_url}/_federation/gossip/peers"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(peers.contains("node-a"), "{peers}");

    // Ending it on B ends it on A too.
    let page = alice.get(&a, "/_peers").await.body;
    assert!(page.contains("value=\"end_sister\""), "{page}");
    b.ok(&["federation", "sister", "end", "node-a"], "");
    let page = alice.get(&a, "/_peers").await.body;
    assert!(page.contains("value=\"request_sister\""), "{page}");
    b.ok(&["federation", "peer", "remove", "node-a"], "");
    assert_eq!(b.ok(&["federation", "peer", "list"], "").lines().count(), 1);

    let ctx = b.ctx().await;
    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    for action in [
        "peer.add",
        "peer.access",
        "peer.rate_limit",
        "peer.request_sister",
        "peer.ban",
        "peer.unban",
        "peer.end_sister",
        "peer.remove",
    ] {
        assert!(
            entries.iter().any(|e| e.action == action && e.actor == "operator"),
            "no {action} entry"
        );
    }
}

/// The config of a federation that the command alone reads: no module runs.
pub fn without_a_module(instance: &Instance, dir: &Path) {
    write_private(
        dir.join("gitquarry-federation.toml"),
        format!(
            "driver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n\
             instance_name = \"node\"\nlisten = \"127.0.0.1:1\"\n\
             core_internal_url = \"http://127.0.0.1:1/_internal\"\ninternal_token = {TOKEN:?}\n\
             allow_insecure_peers = true\n",
            instance.bucket().to_string_lossy()
        ),
    )
    .unwrap();
}

/// The bans it did lift had no entry in the audit trail (#1060).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unban_that_lifts_only_some_bans_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    without_a_module(&instance, dir.path());
    instance.ok(&["init"], "");
    let ctx = instance.ctx().await;
    let backend = ctx.backend();
    for name in ["new", "old"] {
        let peer = Peer {
            name: name.to_string(),
            web_base_url: "http://127.0.0.7:1".to_string(),
            git_base_url: "http://127.0.0.7:1".to_string(),
            link_id: name.to_string(),
            banned: true,
            ..Default::default()
        };
        let _ = access::put_peer(backend.as_ref(), &ctx.cipher, &peer, None)
            .await
            .unwrap();
    }

    // The `files` engine reads under a shared lock and writes under an
    // exclusive one: the command reads both records, lifts the ban of `new`
    // and waits here to write `old`, whose version changes meanwhile.
    let old = instance.bucket().join(".conf/peers/old.json");
    let beside = |suffix: &str| std::path::PathBuf::from(format!("{}{suffix}", old.display()));
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(beside(".s3dblock"))
        .unwrap();
    lock.lock_shared().unwrap();
    let mut command = instance.command(&["federation", "peer", "unban", "old"]);
    let unban = tokio::task::spawn_blocking(move || command.output().unwrap());
    let banned = async |name: &str| {
        let (peer, _) = Peer::get(backend.as_ref(), &ctx.cipher, name).await.unwrap();
        peer.unwrap().banned
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    while banned("new").await {
        assert!(!unban.is_finished(), "{:?}", unban.await);
        assert!(std::time::Instant::now() < deadline, "the ban of 'new' is never lifted");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    std::fs::write(beside(".s3dbrev"), "1000").unwrap();
    drop(lock);
    let out = unban.await.unwrap();

    assert!(!out.status.success(), "{out:?}");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("still banned"), "{error}");
    assert!(banned("old").await);
    let entries = audit::list_recent(&backend, &ctx.cipher).await.unwrap();
    let entry = entries
        .iter()
        .find(|e| e.action == "peer.unban")
        .expect("nothing in the audit trail");
    assert_eq!(entry.target, "old");
    let detail = entry.detail.as_deref().unwrap();
    assert!(
        detail.starts_with("incomplete: lifted from 'new', still banned as 'old': "),
        "{detail}"
    );
}

/// The same for an unlink (#1080), stopped at a credential that can't be deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unlink_that_fails_partway_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    without_a_module(&instance, dir.path());
    instance.ok(&["init"], "");
    let ctx = instance.ctx().await;
    let backend = ctx.backend();
    let sister = Peer {
        name: "sis".to_string(),
        web_base_url: "http://127.0.0.1:1".to_string(),
        git_base_url: "http://127.0.0.1:1".to_string(),
        sister_confirmed: true,
        ..Default::default()
    };
    let _ = access::put_peer(backend.as_ref(), &ctx.cipher, &sister, None)
        .await
        .unwrap();
    let held = instance.bucket().join(".conf/peer-tokens/bob");
    // The `files` engine can't lock what has a directory for a lock file.
    std::fs::create_dir_all(held.join("sis.json.s3dblock")).unwrap();
    std::fs::write(held.join("sis.json"), "sealed").unwrap();

    instance.refused(&["federation", "peer", "remove", "sis"], "");

    let entries = audit::list_recent(&backend, &ctx.cipher).await.unwrap();
    let entry = entries
        .iter()
        .find(|e| e.action == "peer.remove")
        .expect("nothing in the audit trail");
    assert_eq!(entry.target, "sis");
    assert_eq!(
        entry.detail.as_deref(),
        Some(
            "incomplete: not unlinked: couldn't delete the credential, it is still linked; \
             sister relationship ended"
        )
    );
}

/// Ending a sister relationship, stopped at the instance's own credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sister_end_that_fails_partway_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    without_a_module(&instance, dir.path());
    instance.ok(&["init"], "");
    let ctx = instance.ctx().await;
    let backend = ctx.backend();
    let sister = Peer {
        name: "sis".to_string(),
        web_base_url: "http://127.0.0.1:1".to_string(),
        git_base_url: "http://127.0.0.1:1".to_string(),
        sister_confirmed: true,
        ..Default::default()
    };
    let _ = access::put_peer(backend.as_ref(), &ctx.cipher, &sister, None)
        .await
        .unwrap();
    let held = instance.bucket().join(".conf/peer-tokens");
    // The `files` engine can't lock what has a directory for a lock file.
    std::fs::create_dir_all(held.join("sis.json.s3dblock")).unwrap();
    std::fs::write(held.join("sis.json"), "sealed").unwrap();

    instance.refused(&["federation", "sister", "end", "sis"], "");

    let entries = audit::list_recent(&backend, &ctx.cipher).await.unwrap();
    let entry = entries
        .iter()
        .find(|e| e.action == "peer.end_sister")
        .expect("nothing in the audit trail");
    assert_eq!(entry.target, "sis");
    assert_eq!(
        entry.detail.as_deref(),
        Some("incomplete: couldn't delete the credential, it is still linked; sister relationship ended")
    );
}
