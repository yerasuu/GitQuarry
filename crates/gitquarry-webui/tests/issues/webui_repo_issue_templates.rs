#![cfg(feature = "tracker")]
//! The new-issue form's `.gitquarry/ISSUE_TEMPLATE/*.md` selector and prefill.

use axum::http::StatusCode;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use std::sync::Arc;

async fn new_issue(f: &TrackerFixture, extra: &str) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?view=new_issue{extra}"), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

const BUG: &str = "---\nname: Bug report\nabout: Something is broken\ntitle: \"[bug] \"\nlabels: x\n---\n## Steps\n";

#[tokio::test]
async fn templates_are_listed_and_non_markdown_files_ignored() {
    let f = tracker_fixture(&[
        (".gitquarry/ISSUE_TEMPLATE/bug.md", BUG),
        (".gitquarry/ISSUE_TEMPLATE/plain.md", "just text"),
        (".gitquarry/ISSUE_TEMPLATE/notes.txt", "no"),
    ])
    .await;
    let html = new_issue(&f, "").await;
    assert!(html.contains(r#"id="issue-template-select""#), "{html}");
    assert!(
        html.contains(r#"id="issue-template-bug""#) && html.contains("Bug report"),
        "{html}"
    );
    assert!(html.contains(r#"id="issue-template-plain""#), "{html}");
    assert!(!html.contains("issue-template-notes"), "{html}");
    assert!(!html.contains("## Steps"), "{html}");
}

#[tokio::test]
async fn choosing_a_template_prefills_body_and_title() {
    let f = tracker_fixture(&[(".gitquarry/ISSUE_TEMPLATE/bug.md", BUG)]).await;
    let html = new_issue(&f, "&template=bug").await;
    assert!(html.contains("## Steps"), "{html}");
    assert!(!html.contains("labels: x"), "{html}");
    assert!(html.contains(r#"value="[bug] ""#), "{html}");
}

#[tokio::test]
async fn unknown_or_hostile_template_ids_are_ignored_without_an_error() {
    let f = tracker_fixture(&[(".gitquarry/ISSUE_TEMPLATE/bug.md", BUG), ("secret.md", "TOP-SECRET")]).await;
    for id in ["nope", "..%2F..%2Fsecret", "..%2Fsecret.md", "bug.md", "%2e%2e", ""] {
        let html = new_issue(&f, &format!("&template={id}")).await;
        assert!(
            !html.contains("TOP-SECRET") && !html.contains("## Steps"),
            "{id}: {html}"
        );
        assert!(html.contains(r#"name="body""#), "{id}");
    }
}

#[tokio::test]
async fn oversize_templates_are_skipped() {
    let big = "x".repeat(64 * 1024 + 1);
    let f = tracker_fixture(&[
        (".gitquarry/ISSUE_TEMPLATE/huge.md", big.as_str()),
        (".gitquarry/ISSUE_TEMPLATE/ok.md", "fine"),
    ])
    .await;
    let html = new_issue(&f, "").await;
    assert!(!html.contains("issue-template-huge"), "{html}");
    assert!(html.contains("issue-template-ok"), "{html}");
}

#[tokio::test]
async fn at_most_twenty_templates_are_listed() {
    let names: Vec<String> = (0..25)
        .map(|i| format!(".gitquarry/ISSUE_TEMPLATE/t{i:02}.md"))
        .collect();
    let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "b")).collect();
    let f = tracker_fixture(&files).await;
    let html = new_issue(&f, "").await;
    assert_eq!(html.matches(r#"id="issue-template-t"#).count(), 20, "{html}");
}

#[tokio::test]
async fn without_templates_the_form_has_no_selector() {
    let f = tracker_fixture(&[]).await;
    let html = new_issue(&f, "&template=bug").await;
    assert!(!html.contains("issue-template-select"), "{html}");
    assert!(html.contains(r#"<textarea name="body" id="issue-body""#), "{html}");
}

#[tokio::test]
async fn hostile_template_text_is_escaped() {
    let f = tracker_fixture(&[(
        ".gitquarry/ISSUE_TEMPLATE/x.md",
        "---\nname: <script>alert(1)</script>\n---\n</textarea><script>alert(2)</script>",
    )])
    .await;
    let html = new_issue(&f, "&template=x").await;
    assert!(!html.contains("<script>alert"), "{html}");
    assert!(html.contains("&lt;script&gt;alert(2)"), "{html}");
}
