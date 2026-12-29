//! `/_remote/{peer}/{repo}?view=merges`, the live PR tab: where it lets a
//! peer's `web_base_url` send this server, against real sockets for the peer,
//! the federation lookup and whatever the peer points at.

use axum::http::StatusCode;
use futures::StreamExt;
use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::peer_guard::PeerTransport;
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_test_support::{Session, Work, ctx, user};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A listener that only counts the TCP connections it receives: a count
/// above zero means a client reached it, whatever it meant to say.
async fn counting_listener() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    (addr, hits)
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap()
    });
    format!("http://{addr}")
}

/// Another instance serving a public `acme/demo` with one commit over git
/// smart-HTTP, so the remote view gets as far as the PR tab.
async fn git_peer(root: &Path) -> String {
    let peer = Arc::new(ctx(root));
    let resolved = peer.create_repo("acme/demo").await.unwrap().unwrap();
    let config = RepoConfig {
        uid: resolved.uid.clone(),
        full_name: "acme/demo".to_string(),
        visibility: Visibility::Public,
        ..Default::default()
    };
    let _ = gitquarry_core::storage::settings::put_repo_config(
        peer.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        None,
        &peer.cipher,
    )
    .await
    .unwrap();
    gitquarry_core::storage::settings::set_visible_index(peer.backend().as_ref(), &peer.cipher, &resolved.uid, true)
        .await;
    let work = Work::new().await;
    work.commit(&[("README.md", "hello\n")], "init").await;
    work.push(&resolved, "refs/heads/main").await;
    serve(gitquarry_webui::webui::router(peer)).await
}

/// A federation process that knows one peer, `instance-b`, at these URLs,
/// listing `acme/demo` as public.
async fn federation_knowing(web_base_url: String, git_base_url: String) -> String {
    let peer = serde_json::json!({
        "web_base_url": web_base_url,
        "git_base_url": git_base_url,
        "banned": false,
    });
    let listing =
        serde_json::json!([{"peer_name": "instance-b", "repos": [{"name": "acme/demo", "description": null}]}]);
    serve(
        axum::Router::new()
            .route(
                "/_internal-out/peer/instance-b",
                axum::routing::get(move || async move { axum::Json(peer) }),
            )
            .route(
                "/_internal-out/peer-repos",
                axum::routing::get(move || async move { axum::Json(listing) }),
            ),
    )
    .await
}

/// This instance, with `alice` logged in: only a logged-in visit makes it
/// fetch a peer's repo.
async fn instance(root: &Path, federation: String, peer_transport: PeerTransport) -> (axum::Router, Session) {
    let ctx = AppContext {
        federation: Some(FederationLink {
            base_url: federation,
            internal_token: "unused".to_string(),
            http: gitquarry_wire::ipc::loopback_client().unwrap(),
            peer_transport,
        }),
        ..ctx(root)
    };
    user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::new(ctx));
    let alice = Session::login(&app, "alice").await;
    (app, alice)
}

#[tokio::test]
async fn a_peer_on_an_internal_address_is_never_contacted_by_default() {
    let (addr, hits) = counting_listener().await;
    let federation = federation_knowing(format!("https://{addr}"), format!("https://{addr}")).await;
    let dir = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir.path(), federation, PeerTransport::SecureOnly).await;

    let page = alice.get(&app, "/_remote/instance-b/acme/demo?view=merges").await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the internal peer was contacted");
}

/// The peer's PR API answers with a redirect to another internal address,
/// over https so that a policy allowing https redirects would follow it.
#[tokio::test]
async fn the_pr_tab_does_not_follow_a_peer_redirect() {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let (target, hits) = counting_listener().await;
    let location = format!("https://{target}/_api/pulls?repo=acme%2Fdemo");
    let web_base_url = serve(axum::Router::new().fallback(move || {
        let location = location.clone();
        async move { (StatusCode::FOUND, [(axum::http::header::LOCATION, location)]) }
    }))
    .await;
    let federation = federation_knowing(web_base_url, git_base_url).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;

    let page = alice.get(&app, "/_remote/instance-b/acme/demo?view=merges").await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the redirect was followed");
}

/// A peer web server whose `/_api/pulls` answers `[]` and records the
/// `Authorization` header of every call.
async fn pulls_peer() -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let url = serve(axum::Router::new().route(
        "/_api/pulls",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let seen = Arc::clone(&seen);
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                seen.lock().unwrap().push(auth);
                axum::Json(serde_json::json!([]))
            }
        }),
    ))
    .await;
    (url, calls)
}

/// Federation knowing `instance-b` at `web_base_url`, plus a credential for
/// alice that says it belongs to `credential_url`.
async fn federation_with_credential(web_base_url: String, git_base_url: String, credential_url: String) -> String {
    let peer = serde_json::json!({
        "web_base_url": web_base_url, "git_base_url": git_base_url, "banned": false,
    });
    let credential = serde_json::json!({
        "secret": "s3cr3t", "web_base_url": credential_url, "link_id": "link-1",
    });
    let listing =
        serde_json::json!([{"peer_name": "instance-b", "repos": [{"name": "acme/demo", "description": null}]}]);
    serve(
        axum::Router::new()
            .route(
                "/_internal-out/peer/instance-b",
                axum::routing::get(move || async move { axum::Json(peer) }),
            )
            .route(
                "/_internal-out/credential/instance-b",
                axum::routing::get(move || async move { axum::Json(credential) }),
            )
            .route(
                "/_internal-out/peer-repos",
                axum::routing::get(move || async move { axum::Json(listing) }),
            ),
    )
    .await
}

#[tokio::test]
async fn the_credential_only_goes_to_the_address_federation_bound_it_to() {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let (old_peer, old_calls) = pulls_peer().await;
    let (bound_peer, bound_calls) = pulls_peer().await;
    let federation = federation_with_credential(old_peer, git_base_url, bound_peer).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;

    let page = alice.get(&app, "/_remote/instance-b/acme/demo?view=merges").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        old_calls.lock().unwrap().iter().all(Option::is_none),
        "the credential went to the address the peer lookup returned"
    );
    assert_eq!(*bound_calls.lock().unwrap(), vec![Some("Bearer s3cr3t".to_string())]);
}

#[tokio::test]
async fn a_visitor_cannot_make_the_server_call_the_peer_for_merge_requests() {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let (web_base_url, calls) = pulls_peer().await;
    let federation = federation_knowing(web_base_url, git_base_url).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;
    // A logged-in visit leaves the mirror a visitor is allowed to read.
    let page = alice.get(&app, "/_remote/instance-b/acme/demo").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    for view in ["merges", "merge&number=1"] {
        let page = Session::get_as(&app, &format!("/_remote/instance-b/acme/demo?view={view}"), None).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{view}: {}", page.body);
        assert!(page.location().starts_with("/_login"), "{}", page.location());
    }
    assert!(calls.lock().unwrap().is_empty(), "a visitor reached the peer");
}

#[tokio::test]
async fn repeated_views_of_the_merge_tab_reach_the_peer_once() {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let (web_base_url, calls) = pulls_peer().await;
    let federation = federation_knowing(web_base_url, git_base_url).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;

    for _ in 0..5 {
        let page = alice.get(&app, "/_remote/instance-b/acme/demo?view=merges").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_failed_peer_call_shows_neither_the_peer_address_nor_the_git_command() {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let federation = federation_knowing("http://127.0.0.1:1".to_string(), git_base_url).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;
    let page = alice.get(&app, "/_remote/instance-b/acme/demo?view=merges").await;
    assert!(!page.body.contains("127.0.0.1:1"), "{}", page.body);

    let federation = federation_knowing("http://127.0.0.1:1".to_string(), "http://127.0.0.1:1/x".to_string()).await;
    let dir_c = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_c.path(), federation, PeerTransport::AllowInsecure).await;
    let page = alice.get(&app, "/_remote/instance-b/acme/demo").await;
    assert!(!page.body.contains("127.0.0.1"), "{}", page.body);
    assert!(!page.body.contains("git "), "{}", page.body);
}

#[tokio::test]
async fn a_refused_peer_address_is_not_echoed_to_the_visitor() {
    let (addr, _hits) = counting_listener().await;
    let federation = federation_knowing(format!("https://{addr}"), format!("https://{addr}")).await;
    let dir = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir.path(), federation, PeerTransport::SecureOnly).await;
    let page = alice.get(&app, "/_remote/instance-b/acme/demo?view=merges").await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    assert!(!page.body.contains("127.0.0.1"), "{}", page.body);
}

/// The peer lists what it could read and says how many it couldn't (#918).
#[tokio::test]
async fn the_pr_tab_warns_of_merge_requests_the_peer_could_not_read() {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let web_base_url = serve(axum::Router::new().route(
        "/_api/pulls",
        axum::routing::get(|| async {
            let listed = serde_json::json!([{ "number": 1, "title": "Readable" }]);
            ([("x-gitquarry-unreadable", "3")], axum::Json(listed))
        }),
    ))
    .await;
    let federation = federation_knowing(web_base_url, git_base_url).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;

    let page = alice.get(&app, "/_remote/instance-b/acme/demo?view=merges").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Readable"), "{}", page.body);
    assert!(page.body.contains("the peer can't read 3"), "{}", page.body);
}

#[tokio::test]
async fn a_pull_request_page_warns_of_what_the_peer_could_not_read() {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let web_base_url = serve(axum::Router::new().route(
        "/_api/pulls/detail",
        axum::routing::get(|| async { axum::Json(serde_json::json!({ "mr": { "number": 1 }, "unreadable": 2 })) }),
    ))
    .await;
    let federation = federation_knowing(web_base_url, git_base_url).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;

    let page = alice
        .get(&app, "/_remote/instance-b/acme/demo?view=merge&number=1")
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("the peer can't read 2"), "{}", page.body);
}

/// Merge request 1 as shown when the peer answers its detail with `answer`.
async fn pull_request_page(answer: axum::routing::MethodRouter) -> gitquarry_test_support::Page {
    peer_page("/_api/pulls/detail", answer, "merge&number=1").await
}

/// The merge request tab when the peer answers its list with `answer`.
async fn pull_requests_page(answer: axum::routing::MethodRouter) -> gitquarry_test_support::Page {
    peer_page("/_api/pulls", answer, "merges").await
}

async fn peer_page(route: &str, answer: axum::routing::MethodRouter, view: &str) -> gitquarry_test_support::Page {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let web_base_url = serve(axum::Router::new().route(route, answer)).await;
    let federation = federation_knowing(web_base_url, git_base_url).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;
    alice
        .get(&app, &format!("/_remote/instance-b/acme/demo?view={view}"))
        .await
}

/// The page of a merge request with `text` as its description, as a review and
/// as a comment, each of them alone in its `.readme`.
async fn texts_shown(text: &'static str) -> Vec<String> {
    let page = pull_request_page(axum::routing::get(move || async move {
        axum::Json(serde_json::json!({
            "mr": { "number": 1, "description": text },
            "comments": [{ "author": "bob", "body": text }],
            "reviews": [{ "author": "bob", "body": text }],
        }))
    }))
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let shown: Vec<_> = page
        .body
        .split(r#"<div class="readme plain">"#)
        .skip(1)
        .map(|rest| rest.split("</div>").next().unwrap().to_string())
        .collect();
    assert_eq!(shown.len(), 3, "{}", page.body);
    shown
}

#[tokio::test]
async fn a_peer_s_texts_are_shown_as_markdown() {
    let text =
        "First\n\n- **one**\n- [two](https://example.com/x)\n\n```rust\nlet a;\n\nlet b;\n```\n\n<me@example.com>";
    for html in texts_shown(text).await {
        for expected in [
            "<p>First</p>",
            "<li><strong>one</strong></li>",
            r#"<a href="https://example.com/x">two</a>"#,
            "let a;\n\nlet b;",
            r#"<a href="mailto:me@example.com">"#,
        ] {
            assert!(html.contains(expected), "{expected}: {html}");
        }
    }
}

/// The peer is another party's: nothing it writes may run here, load anything
/// or point at this server's own pages.
#[tokio::test]
async fn a_peer_s_texts_hold_nothing_that_acts_on_this_server() {
    let text = "<script>alert(1)</script><img src=x onerror=alert(1)>\n\n\
        [js](javascript:alert(1)) [entity](java&#115;cript:alert(1)) [data](data:text/html,x)\n\n\
        [relative](/_account/tokens) [dots](../../_peers) [fragment](#title-bar) [host](//evil.example/x)\n\n\
        ![pixel](/_logout) ![](https://evil.example/pixel.png) [![inner](https://evil.example/i.png)](/_peers)\n\n\
        [ref][r] note[^title-bar]\n\n[r]: /_search\n\n[^title-bar]: a footnote\n\n\
        ```rust alert modal\nfn main() {}\n```\n";
    for html in texts_shown(text).await {
        for forbidden in [
            "<script",
            "<img",
            "onerror=",
            "javascript:",
            "data:text",
            "href=\"/",
            "href=\"#",
            "href=\".",
            "id=",
            "alert modal",
        ] {
            assert!(!html.contains(forbidden), "{forbidden}: {html}");
        }
        for kept in ["js", "relative", "pixel", "ref"] {
            assert!(html.contains(kept), "{kept}: {html}");
        }
        let image = r#"<a href="https://evil.example/pixel.png">https://evil.example/pixel.png</a>"#;
        assert!(html.contains(image), "{html}");
        assert!(
            html.contains(r#"<a href="https://evil.example/i.png">inner</a>"#),
            "{html}"
        );
        assert!(html.contains(r#"class="language-rust""#), "{html}");
    }
}

/// A row of a table is completed to the width of its header, so a few KiB of
/// Markdown make megabytes of HTML.
#[tokio::test]
async fn a_peer_s_texts_cannot_grow_without_bound_when_rendered() {
    let page = pull_request_page(axum::routing::get(|| async {
        let bomb = format!("{}\n{}\n{}", "|a".repeat(500), "|-".repeat(500), "|b\n".repeat(500));
        let bomb = serde_json::json!({ "body": bomb });
        axum::Json(serde_json::json!({
            "mr": { "number": 1, "description": format!("{}\n<b>", "long\n".repeat(20_000)) },
            "comments": vec![bomb; gitquarry_wire::MrDetail::MAX_THREAD_ENTRIES],
        }))
    }))
    .await;

    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("<td>b</td>"), "no table at all");
    assert!(page.body.len() < 16 * 1024 * 1024, "{} bytes", page.body.len());
    // What isn't rendered keeps its lines, escaped.
    assert!(page.body.contains("<pre>long\nlong\n"));
    assert!(page.body.contains("&lt;b&gt;</pre>"));
}

#[tokio::test]
async fn a_pull_request_page_says_how_much_of_the_thread_the_peer_left_out() {
    let page = pull_request_page(axum::routing::get(|| async {
        axum::Json(serde_json::json!({
            "mr": { "number": 1 },
            "comments": [{ "author": "bob", "body": "the newest" }],
            "comments_omitted": 41,
            "reviews_omitted": 7,
        }))
    }))
    .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("<h3>!1 "), "{}", page.body);
    assert!(page.body.contains("the newest"), "{}", page.body);
    assert!(page.body.contains("41 comments"), "{}", page.body);
    assert!(page.body.contains("7 reviews"), "{}", page.body);
}

/// A peer of an earlier version sends its threads whole, and a hostile one
/// as many entries as it likes, each far smaller sent than held or rendered.
#[tokio::test]
async fn only_the_newest_entries_of_a_peer_s_endless_thread_are_kept() {
    use gitquarry_wire::MrDetail;

    let page = pull_request_page(axum::routing::get(|| async {
        let count = MrDetail::MAX_THREAD_ENTRIES + 25;
        let bodies = |what: &str| -> Vec<_> {
            (0..count)
                .map(|i| serde_json::json!({ "body": format!("{what}-{i}.") }))
                .collect()
        };
        axum::Json(serde_json::json!({
            "mr": { "number": 1 },
            "comments": bodies("comment"),
            "reviews": bodies("review"),
            // Added to what is dropped here, so it must not overflow.
            "reviews_omitted": usize::MAX,
        }))
    }))
    .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for what in ["comment", "review"] {
        assert!(!page.body.contains(&format!("{what}-24.")), "{what}");
        assert!(page.body.contains(&format!("{what}-25.")), "{what}");
        assert!(
            page.body
                .contains(&format!("{what}-{}.", MrDetail::MAX_THREAD_ENTRIES + 24)),
            "{what}"
        );
    }
    assert!(page.body.contains("25 comments"), "{}", page.body);
}

/// `CHUNKS` MiB of JSON between `open` and `close`, counting in `sent` those
/// that were asked for.
fn endless(open: &'static str, close: &'static str, sent: &Arc<AtomicUsize>) -> axum::routing::MethodRouter {
    let sent = Arc::clone(sent);
    axum::routing::get(move || {
        let counter = Arc::clone(&sent);
        async move {
            let filler = futures::stream::iter(0..CHUNKS).map(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                "x".repeat(1024 * 1024)
            });
            let body = futures::stream::once(async move { open.to_string() })
                .chain(filler)
                .chain(futures::stream::once(async move { close.to_string() }))
                .map(Ok::<_, std::io::Error>);
            axum::body::Body::from_stream(body)
        }
    })
}

const CHUNKS: usize = 64;

#[tokio::test]
async fn a_peer_s_oversized_answer_is_not_read_to_its_end() {
    let sent = Arc::new(AtomicUsize::new(0));
    let page = pull_request_page(endless(r#"{"mr":{"number":1},"filler":""#, r#""}"#, &sent)).await;

    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let sent = sent.load(Ordering::SeqCst);
    assert!(sent < CHUNKS, "all {sent} MiB were read");
}

#[tokio::test]
async fn a_peer_s_oversized_list_is_not_read_to_its_end() {
    let sent = Arc::new(AtomicUsize::new(0));
    let page = pull_requests_page(endless(r#"[{"number":1,"filler":""#, r#""}]"#, &sent)).await;

    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    let sent = sent.load(Ordering::SeqCst);
    assert!(sent < CHUNKS, "all {sent} MiB were read");
}

/// The list comes newest first, so its start is what is worth keeping of one
/// from a peer that doesn't cut it.
#[tokio::test]
async fn only_the_start_of_a_peer_s_endless_list_is_kept() {
    const KEPT: usize = 500;
    let page = pull_requests_page(axum::routing::get(|| async {
        let listed: Vec<_> = (0..KEPT + 25)
            .map(|i| serde_json::json!({ "number": i, "title": format!("title-{i}.") }))
            .collect();
        ([("x-gitquarry-omitted", "7")], axum::Json(listed))
    }))
    .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("title-0."));
    assert!(page.body.contains(&format!("title-{}.", KEPT - 1)));
    assert!(!page.body.contains(&format!("title-{KEPT}.")));
    // What the peer left out and what was dropped here.
    assert!(page.body.contains("32 pull requests"), "{}", page.body);
}

#[tokio::test]
async fn a_list_the_peer_left_everything_out_of_does_not_look_empty() {
    let page = pull_requests_page(axum::routing::get(|| async {
        ([("x-gitquarry-omitted", "1")], axum::Json(serde_json::json!([])))
    }))
    .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("1 pull request is left out"), "{}", page.body);
    assert!(!page.body.contains("(no pull requests"), "{}", page.body);
}

/// A peer's list whose title says what it was asked for, with `headers`.
fn asked_for(headers: &'static [(&'static str, &'static str)]) -> axum::routing::MethodRouter {
    axum::routing::get(move |uri: axum::http::Uri| async move {
        let title = uri.query().unwrap_or_default().replace('&', " ");
        (
            axum::response::AppendHeaders(headers.iter().copied()),
            axum::Json(serde_json::json!([{ "number": 41, "title": title }])),
        )
    })
}

#[tokio::test]
async fn a_long_list_links_to_its_next_page() {
    const FIRST: &[(&str, &str)] = &[("x-gitquarry-omitted", "9"), ("x-gitquarry-next-before", "41")];
    let next = "/_remote/instance-b/acme/demo?view=merges&amp;before=41";
    let page = pull_requests_page(asked_for(FIRST)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(next), "{}", page.body);
    assert!(!page.body.contains("9 pull requests"), "{}", page.body);
    assert!(!page.body.contains("before=41 "), "{}", page.body);

    let page = peer_page("/_api/pulls", asked_for(&[]), "merges&before=41").await;
    assert!(page.body.contains("repo=acme%2Fdemo before=41"), "{}", page.body);
    assert!(!page.body.contains("&amp;before="), "{}", page.body);

    let page = peer_page("/_api/pulls", asked_for(&[]), "merges&before=x").await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

/// Without the header the peer doesn't know `before` and would answer with the
/// same page; with one that doesn't go back, it would send the reader in circles.
#[tokio::test]
async fn no_next_page_is_offered_where_there_is_none() {
    const LOOP: &[(&str, &str)] = &[("x-gitquarry-omitted", "9"), ("x-gitquarry-next-before", "41")];
    const JUNK: &[(&str, &str)] = &[("x-gitquarry-omitted", "9"), ("x-gitquarry-next-before", "41&x=1")];
    for (headers, view) in [
        (&[("x-gitquarry-omitted", "9")][..], "merges"),
        (LOOP, "merges&before=41"),
        (JUNK, "merges"),
    ] {
        let page = peer_page("/_api/pulls", asked_for(headers), view).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(!page.body.contains("&amp;before="), "{view}: {}", page.body);
        assert!(page.body.contains("9 pull requests"), "{view}: {}", page.body);
    }
}

/// Of a repo the peer lists, whoever can't open one is told what is missing.
#[tokio::test]
async fn a_new_merge_request_takes_an_account_and_a_credential() {
    let dir_b = tempfile::tempdir().unwrap();
    let git_base_url = git_peer(dir_b.path()).await;
    let (addr, hits) = counting_listener().await;
    let federation = federation_knowing(format!("http://{addr}"), git_base_url).await;
    let dir_a = tempfile::tempdir().unwrap();
    let (app, alice) = instance(dir_a.path(), federation, PeerTransport::AllowInsecure).await;
    let path = "/_remote/instance-b/acme/demo?view=new_merge";

    let page = alice.get(&app, path).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("to open merge requests here"), "{}", page.body);
    assert!(!page.body.contains("/_remote_pulls/create"), "{}", page.body);

    let page = Session::get_as(&app, path, None).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert!(page.location().starts_with("/_login?"), "{}", page.location());
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the peer's API was called");
}
