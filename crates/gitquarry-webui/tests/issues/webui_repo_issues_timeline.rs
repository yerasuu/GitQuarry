#![cfg(feature = "tracker")]
//! The issue page's timeline: comments and events on one chronological
//! thread, driven through `webui::router` against a real tracker and core.
//! A tracker whose events route misbehaves is a real tracker behind a small
//! forwarding proxy, so everything else on the page stays real.

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use gitquarry_core::app::{AppContext, TrackerLink};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, Work, serve_core_tracker_api, spawn_tracker, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::{self, IssueEvent, IssueEventKind};
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

async fn page(ctx: &Arc<AppContext>, number: u64) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(ctx));
    let page = Session::get_as(&app, &format!("/team/proj?view=issue&number={number}"), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

fn at(html: &str, needle: &str) -> usize {
    html.find(needle)
        .unwrap_or_else(|| panic!("{needle} missing in {html}"))
}

async fn push_event(state: &TrackerState, target: &TrackerTarget, number: u64, actor: &str, kind: IssueEventKind) {
    let event = IssueEvent {
        actor: Some(actor.to_string()),
        created_at: "2026-01-01 00:00:00".to_string(),
        kind,
    };
    issue_events::add_issue_event(state.backend.as_ref(), &state.cipher, &target.uid, number, &event)
        .await
        .unwrap();
}

/// What the proxy answers on `/_internal/.../events` instead of forwarding.
struct EventsReply {
    status: StatusCode,
    body: String,
}

async fn forward(State((link, events)): State<(TrackerLink, Arc<EventsReply>)>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    if parts.uri.path().ends_with("/events") {
        return Response::builder()
            .status(events.status)
            .header("content-type", "application/json")
            .body(Body::from(events.body.clone()))
            .unwrap();
    }
    let url = format!("{}{}", link.base_url, parts.uri.path_and_query().unwrap());
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let mut out = link.http.request(parts.method, url).body(bytes);
    for (name, value) in &parts.headers {
        if name != "host" && name != "content-length" {
            out = out.header(name, value);
        }
    }
    let resp = out.send().await.unwrap();
    let mut builder = Response::builder().status(resp.status());
    for (name, value) in resp.headers() {
        if name != "transfer-encoding" {
            builder = builder.header(name, value);
        }
    }
    builder.body(Body::from(resp.bytes().await.unwrap())).unwrap()
}

/// Core and tracker as in `tracker_fixture`, with core's tracker link going
/// through a proxy that answers the events route with `reply`.
async fn proxied(reply: EventsReply) -> (Arc<AppContext>, u64, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
    let (state, real, port) = spawn_tracker(&base).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .fallback(forward)
        .with_state((real.clone(), Arc::new(reply)));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let ctx = Arc::new(AppContext {
        tracker: Some(TrackerLink {
            base_url: format!("http://{addr}"),
            ..real
        }),
        ..base
    });
    serve_core_tracker_api(Arc::clone(&ctx), port).await;
    let repo = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[], "initial").await;
    work.push(&repo, "refs/heads/main").await;
    let target = TrackerTarget { uid: repo.uid };
    let number = issue::create(&state, &target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    issue::add_comment(
        &state,
        &target,
        &Viewer::public(),
        number,
        "bob",
        "a comment",
        Locale::En,
    )
    .await
    .unwrap();
    (ctx, number, dir)
}

#[tokio::test]
async fn events_and_comments_interleave_in_order() {
    let f = tracker_fixture(&[]).await;
    let n = issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        n,
        "bob",
        "first comment",
        Locale::En,
    )
    .await
    .unwrap();
    let _ = issue::close(&f.tracker, &f.target, &Viewer::public(), n, "carol", Locale::En)
        .await
        .unwrap();
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        n,
        "bob",
        "second comment",
        Locale::En,
    )
    .await
    .unwrap();
    let _ = issue::reopen(&f.tracker, &f.target, &Viewer::public(), n, "dave", Locale::En)
        .await
        .unwrap();

    let html = page(&f.ctx, n).await;
    let first = at(&html, "first comment");
    let closed = at(&html, "closed the task as");
    let second = at(&html, "second comment");
    let reopened = at(&html, "reopened the task in");
    assert!(first < closed && closed < second && second < reopened, "{html}");
    assert!(html.contains(r#"href="/_profile/carol""#), "{html}");
    assert!(html.contains(r#"id="issue-event-"#), "{html}");
}

#[tokio::test]
async fn events_of_a_merge_request_link_to_it_as_a_merge_request() {
    let f = tracker_fixture(&[]).await;
    let n = issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    issue::close_referenced_by_merge_request(
        &f.tracker,
        &f.target,
        7,
        &format!("fix, closes #{n}"),
        "",
        "carol",
        Locale::En,
    )
    .await
    .unwrap();

    let mention = IssueEventKind::ReferencedByMergeRequest { number: 7 };
    push_event(&f.tracker, &f.target, n, "carol", mention).await;

    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    for (locale, texts) in [
        (
            "en",
            [
                "closed the task with merge request",
                "mentioned the task in merge request",
            ],
        ),
        (
            "es",
            [
                "cerró la tarea con el merge request",
                "mencionó la tarea en el merge request",
            ],
        ),
    ] {
        let uri = format!("/team/proj?view=issue&number={n}");
        let html = Session::get_as(&app, &uri, Some(&format!("locale={locale}")))
            .await
            .body;
        for text in texts {
            let row = &html[at(&html, text)..];
            let link = &row[..at(row, "</a>")];
            assert!(
                link.contains("view=merge") && link.contains("number=7") && link.ends_with(">!7"),
                "{link}"
            );
        }
    }
}

#[tokio::test]
async fn only_a_developer_is_told_who_changed_the_time_estimate_and_in_their_language() {
    let f = tracker_fixture(&[]).await;
    let n = issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    for (from, to) in [(None, Some(45)), (Some(45), Some(90)), (Some(90), None)] {
        let kind = IssueEventKind::TimeEstimateChanged { from, to };
        push_event(&f.tracker, &f.target, n, "carol", kind).await;
    }
    for (name, permission) in [("dev", Permission::Developer), ("reader", Permission::Reporter)] {
        gitquarry_test_support::user(&f.ctx, name, false).await;
        let set = repo::set_permission(&f.ctx, &f.repo.uid, name, Some(permission), Locale::En).await;
        assert_eq!(set.unwrap(), gitquarry_core::storage::Cas::Ok);
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let uri = format!("/team/proj?view=issue&number={n}");
    let dev = Session::login(&app, "dev").await;
    for (locale, text, none) in [
        ("en", "changed the time estimate:", "none"),
        ("es", "cambió el tiempo estimado:", "ninguno"),
    ] {
        let cookie = format!("{}; locale={locale}", dev.cookie);
        let html = Session::get_as(&app, &uri, Some(&cookie)).await.body;
        for change in [
            format!("{none} → 45 min"),
            "45 min → 1 h 30 min".to_string(),
            format!("1 h 30 min → {none}"),
        ] {
            assert!(html.contains(&format!("{text} {change}")), "{change}: {html}");
        }
    }

    let reader = Session::login(&app, "reader").await;
    for html in [page(&f.ctx, n).await, reader.get(&app, &uri).await.body] {
        // The estimate itself is a field of the sidebar that anybody reads.
        assert!(
            !html.contains("changed the time estimate") && !html.contains("45 min") && !html.contains("carol"),
            "{html}"
        );
    }
}

#[tokio::test]
async fn event_text_is_escaped() {
    let f = tracker_fixture(&[]).await;
    let n = issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    let label = IssueEventKind::Labeled {
        label: "<img src=x>".to_string(),
    };
    push_event(&f.tracker, &f.target, n, "<b>eve</b>", label).await;

    let html = page(&f.ctx, n).await;
    assert!(
        html.contains("&lt;img src=x&gt;") && html.contains("&lt;b&gt;eve&lt;/b&gt;"),
        "{html}"
    );
    assert!(!html.contains("<img src=x>") && !html.contains("<b>eve</b>"), "{html}");
}

#[tokio::test]
async fn an_unknown_kind_renders_a_generic_row() {
    let f = tracker_fixture(&[]).await;
    let n = issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    push_event(&f.tracker, &f.target, n, "carol", IssueEventKind::Unknown).await;

    let html = page(&f.ctx, n).await;
    assert!(html.contains("changed the task"), "{html}");
}

#[tokio::test]
async fn an_unreadable_kind_from_a_newer_tracker_does_not_fail_the_page() {
    let body = r#"{"events":[{"id":"9","actor":"carol","created_at":"t","kind":{"type":"from_the_future","x":1}}]}"#;
    let (ctx, n, _dir) = proxied(EventsReply {
        status: StatusCode::OK,
        body: body.to_string(),
    })
    .await;

    let html = page(&ctx, n).await;
    assert!(
        html.contains("changed the task") && html.contains("a comment"),
        "{html}"
    );
    assert!(html.contains(r#"id="issue-event-9""#), "{html}");
}

#[tokio::test]
async fn a_failing_events_call_leaves_the_comments_and_a_notice() {
    let (ctx, n, _dir) = proxied(EventsReply {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        body: "{}".to_string(),
    })
    .await;

    let html = page(&ctx, n).await;
    assert!(html.contains("a comment"), "{html}");
    assert!(html.contains(r#"id="issue-events-unavailable""#), "{html}");
}

#[tokio::test]
async fn a_partial_thread_says_older_events_were_omitted() {
    let (ctx, n, _dir) = proxied(EventsReply {
        status: StatusCode::OK,
        body: r#"{"events":[],"partial":true}"#.to_string(),
    })
    .await;

    let html = page(&ctx, n).await;
    assert!(
        html.contains(r#"id="issue-events-partial""#) && html.contains("older events omitted"),
        "{html}"
    );
}

/// A row of a table is completed to the width of its header, so a few KiB of
/// Markdown make megabytes of HTML.
#[tokio::test]
async fn a_thread_of_wide_tables_cannot_grow_the_page_without_bound() {
    let f = tracker_fixture(&[]).await;
    let bomb = format!("{}\n{}\n{}", "|a".repeat(500), "|-".repeat(500), "|b\n".repeat(500));
    let n = issue::create(&f.tracker, &f.target, "Bug", "the **body**\n\n- [ ] a task", "alice")
        .await
        .unwrap()
        .number;
    let mut comments = vec!["the **first** comment"];
    comments.extend([bomb.as_str(); 12]);
    comments.push("the **last** comment\n<b>");
    for body in comments {
        issue::add_comment(&f.tracker, &f.target, &Viewer::public(), n, "bob", body, Locale::En)
            .await
            .unwrap();
    }

    let html = page(&f.ctx, n).await;
    assert!(html.len() < 16 * 1024 * 1024, "{} bytes", html.len());
    assert!(html.contains("<td>b</td>"), "no table at all");
    assert!(html.contains("the <strong>body</strong>"));
    assert!(html.contains(r#"id="issue-task-0""#));
    assert!(html.contains("the <strong>first</strong> comment"));
    // What isn't rendered keeps its lines, escaped.
    assert!(html.contains("<pre>|a|a"));
    assert!(html.contains("<pre>the **last** comment\n&lt;b&gt;</pre>"));
}
