//! `/_remote/{peer}/{repo}` for a repo the peer doesn't list as public: only
//! its merge requests open, and only when the peer accepts the viewer's own
//! credential. Anything else has to look like a repo that doesn't exist, and
//! every peer here records what reaches it.

use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::peer_guard::PeerTransport;
use gitquarry_test_support::{Page, Session, ctx, user};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

const HIDDEN: &str = "acme/hidden";
const MISSING: &str = "acme/absent";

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

/// The path and `Authorization` of every request a server received.
type Calls = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// A server answering every request with `answer`.
async fn recording(answer: impl Fn(&Request) -> Response + Clone + Send + Sync + 'static) -> (String, Calls) {
    let calls = Calls::default();
    let seen = Arc::clone(&calls);
    let app = axum::Router::new().fallback(move |request: Request| {
        let auth = request.headers().get(header::AUTHORIZATION);
        let auth = auth.map(|value| value.to_str().unwrap().to_string());
        seen.lock().unwrap().push((request.uri().path().to_string(), auth));
        let response = answer(&request);
        async move { response }
    });
    (serve(app).await, calls)
}

/// What a real peer answers: the merge requests of [`HIDDEN`] to the token
/// `good`, and one and the same refusal to any other token or name.
fn honest(request: &Request) -> Response {
    let known = request.headers().get(header::AUTHORIZATION).map(|v| v.as_bytes()) == Some(b"Bearer good");
    let query = request.uri().query().unwrap_or_default();
    if !known || !query.contains("repo=acme%2Fhidden") {
        return StatusCode::FORBIDDEN.into_response();
    }
    match request.uri().path() {
        "/_api/pulls" => {
            axum::Json(serde_json::json!([{ "number": 7, "title": "<b>Quiet</b> change" }])).into_response()
        }
        "/_api/pulls/detail" if query.contains("number=7") => axum::Json(serde_json::json!({
            "mr": { "number": 7, "title": "<b>Quiet</b> change" },
            "comments": [{ "author": "bob", "body": "from the peer" }],
        }))
        .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

struct Link {
    /// Where the peer lookup says the peer is.
    peer: String,
    banned: bool,
    /// Alice's secret and the address federation bound it to.
    credential: Option<(&'static str, String)>,
    transport: PeerTransport,
}

impl Link {
    fn new(peer: &str, secret: Option<&'static str>) -> Self {
        Link {
            peer: peer.to_string(),
            banned: false,
            credential: secret.map(|secret| (secret, peer.to_string())),
            transport: PeerTransport::AllowInsecure,
        }
    }
}

/// This instance with `alice` logged in, linked to `instance-b`, which lists
/// `acme/demo` as its only public repo.
struct Here {
    ctx: Arc<AppContext>,
    app: axum::Router,
    alice: Session,
    federation_calls: Calls,
}

impl Here {
    async fn new(root: &Path, link: Link) -> Self {
        let peer = serde_json::json!({
            "web_base_url": link.peer, "git_base_url": link.peer, "banned": link.banned,
        });
        let credential = link
            .credential
            .map(|(secret, url)| serde_json::json!({ "secret": secret, "web_base_url": url, "link_id": "link-1" }));
        let listing =
            serde_json::json!([{"peer_name": "instance-b", "repos": [{"name": "acme/demo", "description": null}]}]);
        let (base_url, federation_calls) = recording(move |request| match request.uri().path() {
            "/_internal-out/peer/instance-b" => axum::Json(&peer).into_response(),
            "/_internal-out/peer-repos" => axum::Json(&listing).into_response(),
            "/_internal-out/credential/instance-b" if credential.is_some() => axum::Json(&credential).into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        })
        .await;
        let ctx = Arc::new(AppContext {
            federation: Some(FederationLink {
                base_url,
                internal_token: "unused".to_string(),
                http: gitquarry_wire::ipc::loopback_client().unwrap(),
                peer_transport: link.transport,
            }),
            ..ctx(root)
        });
        user(&ctx, "alice", false).await;
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        let alice = Session::login(&app, "alice").await;
        Here {
            ctx,
            app,
            alice,
            federation_calls,
        }
    }

    async fn get(&self, repo: &str, query: &str) -> Page {
        self.alice
            .get(&self.app, &format!("/_remote/instance-b/{repo}{query}"))
            .await
    }

    /// Asserts that [`HIDDEN`] answers `query` as a name the peer never heard
    /// of does when it is browsed, which takes neither peer nor credential.
    async fn assert_hidden(&self, query: &str, what: &str) {
        let missing = self.get(MISSING, "").await;
        let page = self.get(HIDDEN, query).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{what}: {}", page.body);
        assert_eq!(page.body.replace(HIDDEN, MISSING), missing.body, "{what}");
        assert_eq!(page.headers, missing.headers, "{what}");
    }

    fn assert_nothing_mirrored(&self) {
        assert!(!self.ctx.mirrors_root.join("_remote/instance-b").exists());
    }
}

const MERGE_VIEWS: [&str; 3] = ["?view=merges", "?view=merge&number=7", "?view=new_merge"];
/// How often opening [`MERGE_VIEWS`] in that order calls the peer: the form
/// goes by the answer to the list.
const PEER_CALLS: usize = 2;

#[tokio::test]
async fn an_unlisted_repo_opens_its_merge_requests_to_a_credential_the_peer_accepts() {
    let (peer, calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;

    let list = here.get(HIDDEN, "?view=merges").await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert!(list.body.contains("&lt;b&gt;Quiet&lt;/b&gt; change"), "{}", list.body);
    for view in ["log", "tree"] {
        let tab = format!("view={view}");
        assert!(
            !list.body.contains(&tab),
            "links to a view that is refused: {}",
            list.body
        );
    }

    let one = here.get(HIDDEN, "?view=merge&number=7").await;
    assert_eq!(one.status, StatusCode::OK, "{}", one.body);
    assert!(one.body.contains("from the peer"), "{}", one.body);
    assert!(one.body.contains("/_remote_pulls/comment"), "{}", one.body);

    let with_secret = |path: &str| (path.to_string(), Some("Bearer good".to_string()));
    assert_eq!(
        *calls.lock().unwrap(),
        [with_secret("/_api/pulls"), with_secret("/_api/pulls/detail")]
    );
    here.assert_nothing_mirrored();
}

#[tokio::test]
async fn an_accepted_credential_opens_nothing_but_the_merge_requests() {
    let (peer, calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;

    for query in [
        "",
        "?view=summary",
        "?view=tree",
        "?view=blob&path=README.md",
        "?view=log",
        "?view=blame&path=README.md",
        "?view=commit&sha=0123456789012345678901234567890123456789",
        "?view=other",
    ] {
        here.assert_hidden(query, query).await;
    }
    assert_eq!(*calls.lock().unwrap(), [], "the peer was called");
    here.assert_nothing_mirrored();
}

#[tokio::test]
async fn without_a_credential_an_unlisted_repo_does_not_exist_and_the_peer_is_not_asked() {
    let (peer, calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new(&peer, None)).await;

    for query in MERGE_VIEWS {
        here.assert_hidden(query, query).await;
        let visit = |repo| {
            let path = format!("/_remote/instance-b/{repo}{query}");
            let app = here.app.clone();
            async move { Session::get_as(&app, &path, None).await }
        };
        let (hidden, missing) = (visit(HIDDEN).await, visit(MISSING).await);
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{}", hidden.body);
        assert_eq!(hidden.body.replace(HIDDEN, MISSING), missing.body);
    }
    assert_eq!(*calls.lock().unwrap(), [], "the peer was called");
}

/// The peer's answer to alice is reused for a moment, but for her alone.
#[tokio::test]
async fn what_a_credential_opened_is_not_shown_to_a_visitor() {
    let (peer, _calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;

    for query in MERGE_VIEWS {
        assert_eq!(here.get(HIDDEN, query).await.status, StatusCode::OK);
        let path = format!("/_remote/instance-b/{HIDDEN}{query}");
        let page = Session::get_as(&here.app, &path, None).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
        assert!(!page.body.contains("Quiet"), "{}", page.body);
    }
}

#[tokio::test]
async fn a_credential_the_peer_rejects_shows_a_repo_that_does_not_exist() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::BAD_GATEWAY,
    ] {
        let (peer, calls) = recording(move |_| (status, "acme/hidden is private").into_response()).await;
        let dir = tempfile::tempdir().unwrap();
        let here = Here::new(dir.path(), Link::new(&peer, Some("bad"))).await;
        for query in MERGE_VIEWS {
            here.assert_hidden(query, &format!("{status} {query}")).await;
        }
        assert_eq!(calls.lock().unwrap().len(), PEER_CALLS, "the peer decides");
        here.assert_nothing_mirrored();
    }
}

#[tokio::test]
async fn a_merge_request_that_is_missing_or_badly_numbered_does_not_give_the_repo_away() {
    let (peer, _calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;

    for query in ["?view=merge&number=8", "?view=merge", "?view=merge&number=x"] {
        here.assert_hidden(query, query).await;
    }
}

#[tokio::test]
async fn a_broken_peer_answers_as_a_repo_that_does_not_exist() {
    let answers: [fn(&Request) -> Response; 3] = [
        |_| "not json".into_response(),
        |_| axum::Json(serde_json::json!("neither a list nor an object")).into_response(),
        |_| "[".repeat(9 * 1024 * 1024).into_response(),
    ];
    for (i, answer) in answers.into_iter().enumerate() {
        let (peer, _calls) = recording(answer).await;
        let dir = tempfile::tempdir().unwrap();
        let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;
        for query in MERGE_VIEWS {
            here.assert_hidden(query, &format!("answer {i} {query}")).await;
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new("http://127.0.0.1:1", Some("good"))).await;
    for query in MERGE_VIEWS {
        here.assert_hidden(query, "unreachable").await;
    }
}

#[tokio::test]
async fn a_redirect_takes_the_credential_nowhere() {
    let (target, target_calls) = recording(honest).await;
    for status in [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ] {
        let to = target.clone();
        let (peer, calls) = recording(move |request| {
            let location = format!("{to}{}", request.uri());
            (status, [(header::LOCATION, location)]).into_response()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;
        for query in MERGE_VIEWS {
            here.assert_hidden(query, &format!("{status} {query}")).await;
        }
        assert_eq!(calls.lock().unwrap().len(), PEER_CALLS);
    }
    assert_eq!(*target_calls.lock().unwrap(), [], "a redirect was followed");
}

#[tokio::test]
async fn the_credential_of_an_unlisted_repo_only_goes_to_the_address_it_is_bound_to() {
    let (relinked, relinked_calls) = recording(honest).await;
    let (bound, bound_calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let link = Link {
        credential: Some(("good", bound)),
        ..Link::new(&relinked, None)
    };
    let here = Here::new(dir.path(), link).await;

    for query in MERGE_VIEWS {
        assert_eq!(here.get(HIDDEN, query).await.status, StatusCode::OK);
    }
    assert_eq!(bound_calls.lock().unwrap().len(), PEER_CALLS);
    assert_eq!(*relinked_calls.lock().unwrap(), []);
}

#[tokio::test]
async fn a_refused_peer_address_gets_no_credential_and_says_nothing() {
    let (peer, calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    for url in [peer.clone(), peer.replace("http://", "https://")] {
        let link = Link {
            transport: PeerTransport::SecureOnly,
            ..Link::new(&url, Some("good"))
        };
        let root = dir.path().join(url.split(':').next().unwrap());
        let here = Here::new(&root, link).await;
        for query in MERGE_VIEWS {
            here.assert_hidden(query, &url).await;
        }
    }
    assert_eq!(*calls.lock().unwrap(), [], "the internal peer was contacted");
}

#[tokio::test]
async fn a_banned_peer_is_not_asked_and_its_credential_is_not_even_read() {
    let (peer, calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let link = Link {
        banned: true,
        ..Link::new(&peer, Some("good"))
    };
    let here = Here::new(dir.path(), link).await;

    for query in MERGE_VIEWS {
        assert_eq!(here.get(HIDDEN, query).await.status, StatusCode::NOT_FOUND);
    }
    assert_eq!(*calls.lock().unwrap(), []);
    let asked = here.federation_calls.lock().unwrap();
    assert!(!asked.iter().any(|(path, _)| path.contains("credential")), "{asked:?}");
}

/// Each name or number tried costs the peer a request, so one account only
/// gets so many, and the refusal is the same whatever it asked for.
#[tokio::test]
async fn one_account_can_only_make_so_many_requests_to_a_peer_and_the_refusal_says_nothing() {
    let (peer, calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;
    user(&here.ctx, "bob", false).await;
    let bob = Session::login(&here.app, "bob").await;

    let mut tried = 0;
    let refused = loop {
        let page = if tried % 2 == 0 {
            here.get(&format!("acme/guess{tried}"), "?view=merges").await
        } else {
            here.get(HIDDEN, &format!("?view=merge&number={}", 1000 + tried)).await
        };
        if page.status != StatusCode::NOT_FOUND {
            break page;
        }
        tried += 1;
        assert!(tried <= 200, "{tried} guesses in a row and no limit");
    };
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS, "{}", refused.body);
    assert_eq!(refused.headers[header::RETRY_AFTER], "60");
    assert!(
        tried >= 60,
        "{tried} pages a minute is less than reading merge requests needs"
    );
    let asked = calls.lock().unwrap().len();
    assert_eq!(asked, tried);

    let federation_asked = here.federation_calls.lock().unwrap().len();
    for path in [
        format!("instance-b/{HIDDEN}?view=merges"),
        format!("instance-b/{HIDDEN}?view=merge&number=7"),
        format!("instance-b/{HIDDEN}?view=merge&number=x"),
        format!("instance-b/{MISSING}?view=merges"),
        "instance-b/acme/demo?view=merges".to_string(),
        "nobody/acme/demo?view=merges".to_string(),
    ] {
        let page = here.alice.get(&here.app, &format!("/_remote/{path}")).await;
        assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "{path}");
        assert_eq!(page.body, refused.body, "{path}");
        assert_eq!(page.headers, refused.headers, "{path}");
    }
    assert_eq!(calls.lock().unwrap().len(), asked, "a refused visit reached the peer");
    assert_eq!(here.federation_calls.lock().unwrap().len(), federation_asked);

    // Neither another account's visits nor alice's own reading of code count.
    let page = bob
        .get(&here.app, &format!("/_remote/instance-b/{HIDDEN}?view=merges"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(here.get(MISSING, "").await.status, StatusCode::NOT_FOUND);
}

/// The answers are kept for everybody in one place of limited size. Going from
/// one repo to the next, past that size, drops the oldest of them and never the
/// one that has just come.
#[tokio::test]
async fn a_full_cache_of_peer_answers_keeps_the_newest() {
    let (peer, calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;
    // Another account, because the visits of one to a peer are limited.
    user(&here.ctx, "bob", false).await;
    let bob = Session::login(&here.app, "bob").await;
    let visit = async |who: &Session, i: usize| {
        let path = format!("/_remote/instance-b/acme/repo{i}?view=merges");
        assert_eq!(who.get(&here.app, &path).await.status, StatusCode::NOT_FOUND);
    };

    visit(&here.alice, 0).await;
    for i in 1..=33 {
        visit(&here.alice, i).await;
        visit(&bob, i - 1).await;
        assert_eq!(calls.lock().unwrap().len(), i + 1, "repo{} was asked for again", i - 1);
    }
}

/// The form asks the peer for nothing by itself, so without a check it would
/// open for any name, or tell which ones it doesn't open for.
#[tokio::test]
async fn the_form_for_a_new_merge_request_opens_for_a_repo_the_credential_can_see() {
    let (peer, _calls) = recording(honest).await;
    let dir = tempfile::tempdir().unwrap();
    let here = Here::new(dir.path(), Link::new(&peer, Some("good"))).await;

    let form = here.get(HIDDEN, "?view=new_merge").await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.body);
    for text in [
        r#"action="/_remote_pulls/create""#,
        r#"name="peer" value="instance-b""#,
        r#"name="repo" value="acme/hidden""#,
        r#"name="csrf""#,
        "already be on the peer",
    ] {
        assert!(form.body.contains(text), "{text}: {}", form.body);
    }
    assert!(!form.body.contains("good"), "the credential is on the page");
    let list = here.get(HIDDEN, "?view=merges").await;
    assert!(list.body.contains("view=new_merge"), "{}", list.body);

    let missing = here.get(MISSING, "").await;
    let refused = here.get(MISSING, "?view=new_merge").await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(refused.body, missing.body);
}
