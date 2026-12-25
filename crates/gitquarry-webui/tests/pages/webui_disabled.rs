//! `[web] enabled = false`: every page but the licence answers 404 and
//! everything a program calls on the same port keeps working. The two route
//! lists are read out of `webui/mod.rs` and `webui/assets.rs`, so a route
//! added tomorrow is held to the half it was put in.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{PASSWORD, Page, Work, ctx, git, send, user};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

const ROUTES_SOURCE: &str = include_str!("../../src/webui/mod.rs");
const ASSET_ROUTES_SOURCE: &str = include_str!("../../src/webui/assets.rs");

/// The licence and what its page links: the pages that stay.
const LICENSE: [&str; 3] = ["/_license", "/_assets/style.css", "/_assets/favicon.svg"];

/// The paths registered between two markers of the source, `{..}` segments
/// filled in.
fn routes(source: &str, from: &str, to: &str) -> Vec<String> {
    let (_, rest) = source.split_once(from).expect("the start of the table");
    let (table, _) = rest.split_once(to).expect("the end of the table");
    table
        .split(".route(")
        .skip(1)
        .filter_map(|chunk| chunk.split('"').nth(1))
        .map(|path| {
            path.split('/')
                .map(|segment| {
                    if segment.starts_with('{') {
                        "placeholder"
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect()
}

fn page_paths() -> Vec<String> {
    let mut pages = routes(ASSET_ROUTES_SOURCE, "\npub fn asset_routes", "\n}\n");
    pages.extend(routes(
        ROUTES_SOURCE,
        "\n#[cfg(feature = \"tracker\")]\nfn tracker_routes",
        "\n}\n",
    ));
    pages.extend(routes(ROUTES_SOURCE, "\nfn page_routes", "\n}\n"));
    pages
}

fn machine_paths() -> Vec<String> {
    routes(ROUTES_SOURCE, "\nfn machine_routes", "\n}\n")
}

fn without_ui(root: &Path) -> AppContext {
    AppContext {
        web_enabled: false,
        ..ctx(root)
    }
}

async fn request(app: &Router, method: Method, path: &str) -> Page {
    let request = Request::builder().method(method).uri(path).body(Body::empty()).unwrap();
    send(app, request).await
}

#[tokio::test]
async fn every_other_page_and_asset_is_a_404() {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(without_ui(dir.path())));
    let pages = page_paths();
    assert!(pages.len() > 100, "only found {} page routes", pages.len());
    for path in pages.iter().filter(|path| !LICENSE.contains(&path.as_str())) {
        for method in [Method::GET, Method::POST] {
            let page = request(&app, method.clone(), path).await;
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{method} {path}");
            assert_eq!(page.body, "", "{method} {path}");
            assert!(!page.headers.contains_key(header::SET_COOKIE), "{method} {path}");
        }
    }
}

/// The AGPL's terms are for whoever uses the program over the network, git and
/// API clients included. The page may only link what still answers.
#[tokio::test]
async fn the_licence_is_served_without_the_ui() {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(without_ui(dir.path())));
    let page = request(&app, Method::GET, "/_license").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("GNU AFFERO GENERAL PUBLIC LICENSE"));
    assert!(!page.headers.contains_key(header::SET_COOKIE));
    let links: Vec<&str> = page
        .body
        .split(['"', ' ', '>'])
        .filter(|part| part.starts_with("/_"))
        .collect();
    assert!(!links.is_empty());
    for link in links {
        assert_eq!(request(&app, Method::GET, link).await.status, StatusCode::OK, "{link}");
    }
    assert!(!page.body.contains("<form") && !page.body.contains("<script"));
    assert!(!page.body.contains("href=\"/\""));
}

/// Which half a route is in is the whole feature, so what a program calls is
/// also pinned here by prefix.
#[test]
fn the_two_halves_hold_what_their_names_say() {
    const MACHINE: [&str; 6] = ["/_healthz", "/_readyz", "/_metrics", "/_raw/", "/_packages/", "/_api/"];
    let is_machine =
        |path: &String| path.starts_with("/_federation/") || MACHINE.iter().any(|prefix| path.starts_with(prefix));
    let machine = machine_paths();
    assert!(machine.len() > 20, "only found {} machine routes", machine.len());
    assert!(machine.iter().all(is_machine), "{machine:?}");
    let pages = page_paths();
    assert!(!pages.iter().any(is_machine), "{pages:?}");
}

/// Without `[federation]` or `[artifacts]` their routes say so with a 503, and
/// a wrong method is a plain 405, not the redirect to a home page that is off.
#[tokio::test]
async fn machine_routes_are_still_routed() {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(without_ui(dir.path())));
    for path in machine_paths() {
        for method in [Method::GET, Method::POST] {
            let page = request(&app, method.clone(), &path).await;
            assert!(!page.status.is_redirection(), "{method} {path}: {}", page.status);
            if page.status == StatusCode::NOT_FOUND {
                assert_ne!(page.body, "", "{method} {path} isn't routed");
            }
        }
    }
    assert_eq!(request(&app, Method::GET, "/_healthz").await.status, StatusCode::OK);
    let instance = request(&app, Method::GET, "/_api/instance").await;
    assert_eq!(instance.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn git_the_api_and_raw_downloads_work_without_the_ui() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(without_ui(dir.path()));
    user(&ctx, "alice", true).await;
    let owner = repo::resolve_owner_ref(&ctx, "alice").await.unwrap();
    let resolved = repo::create(&ctx, "alice/demo", None, owner, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    let sha = work.commit(&[("README.md", "hello\n")], "first").await;
    work.push(&resolved, "refs/heads/main").await;
    let alice = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap()
        .0
        .unwrap();
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::AccountRead]),
        ..Default::default()
    };
    let (_, secret) = pat::create_api(&ctx, &alice.uid, "t", BTreeMap::new(), grant, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();

    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let served = app.clone();
    tokio::spawn(async move {
        axum::serve(listener, served.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap()
    });

    let url = format!("http://{addr}/alice/demo");
    let refs = git(dir.path(), &["ls-remote", &url, "refs/heads/main"]).await;
    assert!(refs.starts_with(&sha), "{refs}");
    let with_password = format!("http://alice:{}@{addr}/alice/demo", PASSWORD.replace(' ', "%20"));
    git(dir.path(), &["clone", "-q", &with_password, "clone"]).await;
    let cloned = git(&dir.path().join("clone"), &["rev-parse", "HEAD"]).await;
    assert_eq!(cloned, sha);

    let raw = request(&app, Method::GET, "/_raw/plain/alice/demo?ref=main&path=README.md").await;
    assert_eq!((raw.status, raw.body.as_str()), (StatusCode::OK, "hello\n"));

    let whoami = Request::get("/_api/v1/whoami")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap();
    let whoami = send(&app, whoami).await;
    assert_eq!(whoami.status, StatusCode::OK, "{}", whoami.body);
    assert!(whoami.body.contains("alice"), "{}", whoami.body);

    let page = request(&app, Method::GET, "/alice/demo").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
}
