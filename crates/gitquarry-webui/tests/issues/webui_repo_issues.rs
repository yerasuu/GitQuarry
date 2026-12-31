#![cfg(feature = "tracker")]
//! The issues list, issue detail and new-issue views, driven through
//! `webui::router` against a real tracker.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, tracker_fixture};
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;
use std::sync::atomic::Ordering;

async fn get(f: &TrackerFixture, query: &str) -> Page {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    Session::get_as(&app, &format!("/team/proj?{query}"), None).await
}

async fn view(f: &TrackerFixture, query: &str) -> String {
    let page = get(f, query).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn issue_routes_say_why_they_503_without_a_configured_tracker() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_core::domain::repo::create(
        &ctx,
        "team/proj",
        None,
        None,
        None,
        gitquarry_core::storage::entities::Visibility::Public,
    )
    .await
    .unwrap()
    .unwrap();
    gitquarry_test_support::user(&ctx, "alice", true).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "alice").await;

    let page = session
        .post(&app, "/_issues", &[("repo", "team/proj"), ("title", "x")])
        .await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
    assert!(
        page.body
            .contains(&gitquarry_i18n::shared::tracker::tracker_not_configured(Locale::En)),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn issues_list_shows_hint_when_empty() {
    let f = tracker_fixture(&[]).await;
    let html = view(&f, "view=issues").await;
    assert!(html.contains("no tasks yet"));
}

#[tokio::test]
async fn issues_list_shows_each_issue_linked_by_number() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "First bug", "b", "alice")
        .await
        .unwrap();

    let html = view(&f, "view=issues").await;
    assert!(html.contains("First bug"));
    assert!(html.contains(r#"number=1"#));
}

#[tokio::test]
async fn issues_list_q_filters_by_title_or_body_case_insensitively() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Fix login bug", "b", "alice")
        .await
        .unwrap();
    gitquarry_tracker::domain::issue::create(
        &f.tracker,
        &f.target,
        "Add dark mode",
        "mentions LOGIN flow too",
        "alice",
    )
    .await
    .unwrap();
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Unrelated", "nothing here", "alice")
        .await
        .unwrap();

    let html = view(&f, "view=issues&q=login").await;
    assert!(html.contains("Fix login bug"), "{html}");
    assert!(html.contains("Add dark mode"), "{html}");
    assert!(!html.contains("Unrelated"), "{html}");
}

#[tokio::test]
async fn issues_list_q_with_no_matches_shows_the_no_matches_hint() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Something", "else", "alice")
        .await
        .unwrap();

    let html = view(&f, "view=issues&q=nope").await;
    assert!(html.contains("no matches"), "{html}");
    assert!(!html.contains("Something"), "{html}");
}

#[tokio::test]
async fn issues_list_hides_bulk_actions_from_an_anonymous_viewer() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "First bug", "b", "alice")
        .await
        .unwrap();

    let html = view(&f, "view=issues").await;
    assert!(!html.contains(r#"action="/_issues/bulk""#), "{html}");
    // Scoped to the bulk-select checkbox specifically (`name="numbers"`),
    // not `type="checkbox"` generally -- the status filter's own mobile
    // menu toggle (`page_chrome::tab_links`) is a real, unrelated checkbox
    // that renders for every viewer regardless of permission.
    assert!(!html.contains(r#"name="numbers""#), "{html}");
}

#[tokio::test]
async fn issue_detail_404s_without_an_issue() {
    let f = tracker_fixture(&[]).await;
    assert_eq!(get(&f, "view=issue&number=99").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn issue_detail_hides_manage_forms_from_an_anonymous_viewer() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Add widget", "steps", "alice")
        .await
        .unwrap();

    let html = view(&f, "view=issue&number=1").await;
    assert!(html.contains("Add widget"));
    assert!(html.contains("steps"));
    assert!(html.contains("no comments yet"));
    assert!(!html.contains(r#"action="/_issues/close""#));
    assert!(!html.contains(r#"action="/_issues/edit""#));
    assert!(!html.contains(r#"action="/_issues/comment""#));
}

#[tokio::test]
async fn issue_detail_shows_existing_comments() {
    let f = tracker_fixture(&[]).await;
    let issue = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Add widget", "b", "alice")
        .await
        .unwrap();
    gitquarry_tracker::domain::issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        issue.number,
        "bob",
        "looking into it",
        Locale::En,
    )
    .await
    .unwrap();

    let html = view(&f, &format!("view=issue&number={}", issue.number)).await;
    assert!(html.contains("looking into it"));
}

#[tokio::test]
async fn new_issue_form_posts_to_issues() {
    let f = tracker_fixture(&[]).await;
    let html = view(&f, "view=new_issue").await;
    assert!(html.contains(r#"action="/_issues""#));
    assert!(html.contains(r#"name="title""#));
    assert!(html.contains(r#"name="body""#));
}

#[tokio::test]
async fn new_issue_form_prefills_the_body_from_a_template() {
    let f = tracker_fixture(&[("ISSUE_TEMPLATE.md", "## Steps to reproduce")]).await;
    let html = view(&f, "view=new_issue").await;
    assert!(html.contains("## Steps to reproduce"));
}

#[tokio::test]
async fn new_issue_form_ignores_a_folder_named_like_the_template() {
    let f = tracker_fixture(&[("ISSUE_TEMPLATE.md/inside.txt", "x")]).await;
    let html = view(&f, "view=new_issue").await;
    assert!(!html.contains("inside.txt"), "{html}");
}

#[tokio::test]
async fn new_issue_form_body_is_empty_without_a_template() {
    let f = tracker_fixture(&[]).await;
    let html = view(&f, "view=new_issue").await;
    // The one newline is the parser's to drop, so the field is empty.
    assert!(
        html.contains(r#"<textarea name="body" id="issue-body""#) && html.contains("\">\n</textarea>"),
        "{html}"
    );
}

#[tokio::test]
async fn issue_detail_links_a_hash_mention_that_resolves_to_another_issue() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "First", "the original bug", "alice")
        .await
        .unwrap();
    let second =
        gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Second", "see #1 for context", "alice")
            .await
            .unwrap();

    let html = view(&f, &format!("view=issue&number={}", second.number)).await;
    assert!(
        html.contains(r#"<a href="/team/proj?view=issue&amp;number=1">#1</a>"#),
        "{html}"
    );
}

#[tokio::test]
async fn issue_detail_leaves_an_unresolved_hash_mention_as_plain_text() {
    let f = tracker_fixture(&[]).await;
    let issue = gitquarry_tracker::domain::issue::create(
        &f.tracker,
        &f.target,
        "First",
        "references #999, nothing there",
        "alice",
    )
    .await
    .unwrap();

    let html = view(&f, &format!("view=issue&number={}", issue.number)).await;
    assert!(html.contains("references #999, nothing there"), "{html}");
    assert!(!html.contains(r#"number=999"#), "{html}");
}

#[tokio::test]
async fn issue_detail_shows_its_assigned_milestone() {
    let f = tracker_fixture(&[]).await;
    let milestone = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v1.0", "", "", "")
        .await
        .unwrap();
    let issue = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap();
    let _ = gitquarry_tracker::domain::issue::edit(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        issue.number,
        gitquarry_tracker::domain::issue::IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: Some(milestone.number),
            fields: Default::default(),
        },
        Locale::En,
    )
    .await
    .unwrap();

    let html = view(&f, &format!("view=issue&number={}", issue.number)).await;
    assert!(html.contains("v1.0"), "{html}");
}

#[tokio::test]
async fn issue_detail_wraps_actions_in_an_async_fragment_target() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap();

    let html = view(&f, "view=issue&number=1").await;
    assert!(html.contains(r#"id="issue-actions""#), "{html}");
}

/// An issue by alice carrying one comment of hers, the comment's id, and
/// alice logged in.
async fn commented_issue(f: &TrackerFixture) -> (axum::Router, Session, u64, String) {
    let issue = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap();
    gitquarry_tracker::domain::issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        issue.number,
        "alice",
        "mine",
        Locale::En,
    )
    .await
    .unwrap();
    let (comment_id, _) =
        gitquarry_tracker::domain::issue::list_comments_unfiltered(&f.tracker, &f.target, issue.number)
            .await
            .unwrap()
            .remove(0);
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "alice").await;
    (app, session, issue.number, comment_id)
}

#[tokio::test]
async fn comment_delete_rejects_a_comment_id_that_rewrites_the_tracker_url() {
    let f = tracker_fixture(&[]).await;
    let (app, session, number, comment_id) = commented_issue(&f).await;
    let number_field = number.to_string();
    let payload = format!("{comment_id}/delete?uid={}#", f.repo.uid);

    for route in ["/_issues/comment/delete", "/_issues/comment/edit"] {
        let fields = [
            ("repo", "team/proj"),
            ("number", number_field.as_str()),
            ("comment_id", payload.as_str()),
            ("body", "edited"),
        ];
        let page = session.post(&app, route, &fields).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{route}: {}", page.body);
    }
    let comments = gitquarry_tracker::domain::issue::list_comments_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].1.body, "mine");
}

#[tokio::test]
async fn comment_delete_with_a_valid_id_removes_the_comment() {
    let f = tracker_fixture(&[]).await;
    let (app, session, number, comment_id) = commented_issue(&f).await;
    let number_field = number.to_string();

    let fields = [
        ("repo", "team/proj"),
        ("number", number_field.as_str()),
        ("comment_id", comment_id.as_str()),
    ];
    let page = session.post(&app, "/_issues/comment/delete", &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let comments = gitquarry_tracker::domain::issue::list_comments_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap();
    assert!(comments.is_empty());
}

#[tokio::test]
async fn issue_edit_shows_a_tracker_refusal_verbatim() {
    let f = tracker_fixture(&[]).await;
    let (app, session, number, _) = commented_issue(&f).await;
    let number_field = number.to_string();
    let fields = [("repo", "team/proj"), ("number", number_field.as_str()), ("title", " ")];
    let page = session.post(&app, "/_issues/edit", &fields).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert!(page.body.contains("task title"), "{}", page.body);
}

#[tokio::test]
async fn issue_edit_hides_a_tracker_failure_behind_the_generic_message() {
    // An issue object that no longer decrypts fails inside tracker, whose
    // error text must stay out of the page.
    let f = tracker_fixture(&[]).await;
    let (app, session, number, _) = commented_issue(&f).await;
    let key = gitquarry_tracker::storage::issues::issues_collection(&f.target.uid)
        .key(&number.to_string())
        .unwrap();
    let backend = f.ctx.backend();
    let (_, etag) = backend.get(&key).await.unwrap();
    let _ = backend
        .put_cas(&key, b"not a sealed object".to_vec(), etag.as_deref())
        .await
        .unwrap();
    let number_field = number.to_string();
    let fields = [
        ("repo", "team/proj"),
        ("number", number_field.as_str()),
        ("title", "Bug"),
        ("labels", "bug"),
    ];
    let page = session.post(&app, "/_issues/edit", &fields).await;
    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
    assert!(
        page.body.contains(&gitquarry_i18n::shared::internal_error(Locale::En)),
        "{}",
        page.body
    );
    assert!(!page.body.contains("127.0.0.1"), "{}", page.body);
    assert!(!page.body.contains("gitquarry-core"), "{}", page.body);
}

#[tokio::test]
async fn issue_detail_links_only_the_first_50_distinct_hash_mentions() {
    let f = tracker_fixture(&[]).await;
    for n in 1..=51 {
        gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, &format!("Issue {n}"), "b", "alice")
            .await
            .unwrap();
    }
    let body = (1..=51).map(|n| format!("#{n}")).collect::<Vec<_>>().join(" ");
    let mentioning = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Index", &body, "alice")
        .await
        .unwrap();

    let html = view(&f, &format!("view=issue&number={}", mentioning.number)).await;
    assert!(
        html.contains(r#"<a href="/team/proj?view=issue&amp;number=50">#50</a>"#),
        "{html}"
    );
    assert!(!html.contains(r#"number=51">"#), "{html}");
}

async fn developer_session(f: &TrackerFixture) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "carol").await;
    (app, session)
}

#[tokio::test]
async fn bulk_close_and_reopen_apply_to_every_repeated_number() {
    use gitquarry_tracker::storage::issues::IssueStatus;
    let f = tracker_fixture(&[]).await;
    for title in ["One", "Two", "Three"] {
        gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, title, "b", "alice")
            .await
            .unwrap();
    }
    let (app, carol) = developer_session(&f).await;

    for (action, expected) in [("close", IssueStatus::Closed), ("reopen", IssueStatus::Open)] {
        let fields = [
            ("repo", "team/proj"),
            ("numbers", "1"),
            ("numbers", "2"),
            ("numbers", "3"),
            ("action", action),
        ];
        let page = carol.post(&app, "/_issues/bulk", &fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        for number in [1, 2, 3] {
            let issue = gitquarry_tracker::domain::issue::get_unfiltered(&f.tracker, &f.target, number)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(issue.status, expected, "{action} #{number}");
        }
    }
}

#[tokio::test]
async fn bulk_refuses_a_selection_over_the_cap() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = developer_session(&f).await;
    let numbers: Vec<String> = (1..=101).map(|n| n.to_string()).collect();
    let mut fields = vec![("repo", "team/proj"), ("action", "close")];
    fields.extend(numbers.iter().map(|n| ("numbers", n.as_str())));
    let page = carol.post(&app, "/_issues/bulk", &fields).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

async fn file_issue(f: &TrackerFixture, title: &str) {
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, title, "b", "alice")
        .await
        .unwrap();
}

async fn comment(f: &TrackerFixture, number: u64, body: &str) {
    gitquarry_tracker::domain::issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "alice",
        body,
        Locale::En,
    )
    .await
    .unwrap();
}

/// The issue page, with how many calls it made to the tracker.
async fn view_counting(f: &TrackerFixture, query: &str) -> (String, usize) {
    let before = f.tracker_calls.load(Ordering::SeqCst);
    let html = view(f, query).await;
    (html, f.tracker_calls.load(Ordering::SeqCst) - before)
}

/// Anyone who can read the repo opens this page, so what it asks the tracker
/// must not grow with the thread.
#[tokio::test]
async fn an_issue_page_looks_every_mention_of_the_thread_up_at_once() {
    let f = tracker_fixture(&[]).await;
    file_issue(&f, "one").await;
    file_issue(&f, "two").await;
    comment(&f, 1, "after #2, not #100").await;
    let (_, calls_for_one) = view_counting(&f, "view=issue&number=1").await;

    for n in 1..12 {
        comment(&f, 1, &format!("after #2, not #{}", 100 + n)).await;
    }
    let (html, calls) = view_counting(&f, "view=issue&number=1").await;

    assert_eq!(calls, calls_for_one);
    assert_eq!(html.matches(">#2</a>").count(), 12, "{html}");
    assert!(!html.contains(">#100</a>"), "{html}");
}

/// Only so many numbers are looked up for one page, whatever its comments say;
/// the rest stay text.
#[tokio::test]
async fn mentions_past_what_an_issue_page_looks_up_stay_text() {
    let f = tracker_fixture(&[]).await;
    file_issue(&f, "one").await;
    file_issue(&f, "two").await;
    for n in 1..=4_u64 {
        let missing: Vec<String> = (0..50).map(|i| format!("!{}", 1000 * n + i)).collect();
        comment(&f, 1, &missing.join(" ")).await;
    }
    comment(&f, 1, "see #2").await;

    let html = view(&f, "view=issue&number=1").await;

    assert!(html.contains("see #2"), "{html}");
}

/// Browsers submit a textarea's line breaks as CRLF, which was stored as
/// sent (#1076).
#[tokio::test]
async fn issue_forms_store_line_breaks_as_lf() {
    let f = tracker_fixture(&[]).await;
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = Session::login(&app, "alice").await;
    let post = async |path: &str, fields: &[(&str, &str)]| {
        let mut fields = fields.to_vec();
        fields.push(("repo", "team/proj"));
        let page = alice.post(&app, path, &fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{path}: {}", page.body);
    };
    let issue = async || {
        gitquarry_tracker::domain::issue::get_unfiltered(&f.tracker, &f.target, 1)
            .await
            .unwrap()
            .unwrap()
    };
    let comments = async || {
        gitquarry_tracker::domain::issue::list_comments_unfiltered(&f.tracker, &f.target, 1)
            .await
            .unwrap()
    };

    post("/_issues", &[("title", "Lines"), ("body", "a\r\nb")]).await;
    assert_eq!(issue().await.body, "a\nb");

    post(
        "/_issues/edit",
        &[("number", "1"), ("title", "Lines"), ("body", "c\r\nd")],
    )
    .await;
    assert_eq!(issue().await.body, "c\nd");

    post("/_issues/comment", &[("number", "1"), ("body", "e\r\nf")]).await;
    let (comment_id, comment) = comments().await.remove(0);
    assert_eq!(comment.body, "e\nf");

    post(
        "/_issues/comment/edit",
        &[("number", "1"), ("comment_id", &comment_id), ("body", "g\r\nh")],
    )
    .await;
    assert_eq!(comments().await[0].1.body, "g\nh");
}

/// The indentation of the first line makes a Markdown code block (#1081).
#[tokio::test]
async fn a_comment_keeps_the_indentation_it_starts_with() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Bug", "", "alice")
        .await
        .unwrap();
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = Session::login(&app, "alice").await;
    let stored = async || {
        gitquarry_tracker::domain::issue::list_comments_unfiltered(&f.tracker, &f.target, 1)
            .await
            .unwrap()
    };
    let to = [("repo", "team/proj"), ("number", "1")];

    let text = [("body", "\r\n    let a;\r\n    let b;\r\n")];
    let page = alice.post(&app, "/_issues/comment", &[&to[..], &text].concat()).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let (id, comment) = stored().await.remove(0);
    assert_eq!(comment.body, "    let a;\n    let b;");
    let page = alice.get(&app, "/team/proj?view=issue&number=1").await;
    assert!(page.body.contains("<pre><code>let a;\nlet b;"), "{}", page.body);

    let edit = [("comment_id", id.as_str()), ("body", "\tcode\r\n")];
    let page = alice
        .post(&app, "/_issues/comment/edit", &[&to[..], &edit].concat())
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(stored().await[0].1.body, "\tcode");
}

/// `/_api/v1` refuses one too.
#[tokio::test]
async fn an_empty_comment_is_refused_and_not_stored() {
    let f = tracker_fixture(&[]).await;
    let (app, alice, number, id) = commented_issue(&f).await;
    let number_field = number.to_string();
    let to = [("repo", "team/proj"), ("number", number_field.as_str())];

    for typed in ["", " \r\n\t "] {
        let add = [("body", typed)];
        let edit = [("comment_id", id.as_str()), ("body", typed)];
        for (route, fields) in [("/_issues/comment", &add[..]), ("/_issues/comment/edit", &edit[..])] {
            let page = alice.post(&app, route, &[&to[..], fields].concat()).await;
            assert_eq!(page.status, StatusCode::SEE_OTHER, "{route}: {}", page.body);
            let flash = page.cookie("gq_flash");
            assert!(flash.contains("the+comment+is+empty"), "{route}: {flash}");
        }
    }

    let comments = gitquarry_tracker::domain::issue::list_comments_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].1.body, "mine");
}

/// The HTML parser drops a newline right after `<textarea>`, so a body that
/// starts with one lost it on the next save (#1076).
#[tokio::test]
async fn the_edit_form_keeps_a_leading_newline_of_the_body() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Bug", "\nfirst", "alice")
        .await
        .unwrap();
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = Session::login(&app, "alice").await;

    let page = alice.get(&app, "/team/proj?view=issue&number=1&edit=1").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(">\n\nfirst</textarea>"), "{}", page.body);
}

#[tokio::test]
async fn issue_markdown_sits_in_a_block_container() {
    let f = tracker_fixture(&[]).await;
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let body = "## Steps\n\n- one\n";
    let issue = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Bug", body, "alice")
        .await
        .unwrap();
    gitquarry_tracker::domain::issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        issue.number,
        "alice",
        body,
        Locale::En,
    )
    .await
    .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = Session::login(&app, "alice").await;

    let page = alice
        .get(&app, &format!("/team/proj?view=issue&number={}", issue.number))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let html = page.body;
    let blocks = html.matches("<div class=\"readme plain\"><h2>Steps</h2>").count();
    assert_eq!(blocks, 2, "{html}");
    assert!(!html.contains("<p><h2>"), "{html}");
}
