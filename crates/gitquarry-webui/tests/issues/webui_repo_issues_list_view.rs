#![cfg(feature = "tracker")]
//! What the issue list draws: its columns, the headers that sort it, the
//! filter toolbar and the bulk bar, driven through `webui::router` against a
//! real tracker.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::storage::issues::{IssueMeta, put_issue};
use std::sync::Arc;

async fn seed(f: &TrackerFixture, issue: IssueMeta) {
    let _ = put_issue(f.tracker.backend.as_ref(), &f.tracker.cipher, &f.repo.uid, &issue, None)
        .await
        .unwrap();
}

fn issue(number: u64, title: &str) -> IssueMeta {
    IssueMeta {
        number,
        title: title.to_string(),
        author: "alice".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        ..IssueMeta::default()
    }
}

async fn page(f: &TrackerFixture, query: &str, cookie: Option<&str>) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?view=issues{query}"), cookie).await;
    assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
    page.body
}

async fn developer(f: &TrackerFixture) -> String {
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    Session::login(&app, "carol").await.cookie
}

/// The part of `html` from `start` up to the next `end`.
fn between<'a>(html: &'a str, start: &str, end: &str) -> &'a str {
    let from = html.find(start).unwrap_or_else(|| panic!("no {start}: {html}"));
    let rest = &html[from..];
    &rest[..rest.find(end).unwrap_or(rest.len())]
}

#[tokio::test]
async fn a_row_shows_its_fields_in_columns_and_no_author() {
    let f = tracker_fixture(&[]).await;
    let milestone = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "<v1>", "", "", "")
        .await
        .unwrap()
        .number;
    seed(
        &f,
        IssueMeta {
            author: "zelda".to_string(),
            assignees: ["a1", "a2", "a3", "a4", "<a5>"].map(String::from).to_vec(),
            labels: vec!["<bug>".to_string()],
            milestone: Some(milestone),
            body: "- [x] one\n- [ ] two\n".to_string(),
            ..issue(1, "<script>x</script>")
        },
    )
    .await;

    let html = page(&f, "", None).await;
    let table = between(&html, "<table class=\"list issue-rows issue-list\">", "</table>");
    for header in ["kind", "title", "status", "assignees", "milestone"] {
        assert!(table.contains(&format!(">{header}</th>")), "{header}: {table}");
    }
    assert!(!table.contains("author") && !table.contains("zelda"), "{table}");
    assert!(
        !html.contains("<script>x") && !html.contains("<v1>") && !html.contains("<bug>"),
        "{html}"
    );
    assert!(
        table.contains("&lt;script&gt;x&lt;/script&gt;</a><div class=\"issue-meta\">"),
        "{table}"
    );
    assert!(table.contains("&lt;bug&gt;</span>"), "{table}");
    assert!(table.contains("1/2 tasks"), "{table}");
    assert!(
        table.contains("<td class=\"issue-milestone\">&lt;v1&gt;</td>"),
        "{table}"
    );
    for name in ["a1", "a2", "a3"] {
        assert!(
            table.contains(&format!("<span class=\"issue-assignee\" title=\"{name}\">")),
            "{table}"
        );
    }
    assert!(!table.contains("title=\"a4\""), "{table}");
    assert!(table.contains("title=\"a4, &lt;a5&gt;\">+2"), "{table}");
    assert!(table.contains("datetime=\"2026-01-01T00:00:00Z\""), "{table}");
}

#[tokio::test]
async fn column_headers_sort_the_list_and_keep_the_filters() {
    let f = tracker_fixture(&[]).await;
    seed(&f, issue(1, "one")).await;

    let base = "/team/proj?view=issues&amp;status=all&amp;q=label%3Abug&amp;kind=bug";
    let html = page(&f, "&status=all&q=label:bug&kind=bug&page=3", None).await;
    for href in [
        format!("href=\"{base}&amp;sort=oldest\">#</a>"),
        format!("href=\"{base}&amp;sort=priority\">priority</a>"),
        format!("href=\"{base}&amp;sort=updated\">updated</a>"),
    ] {
        assert!(html.contains(&href), "{href}: {html}");
    }
    assert_eq!(html.matches("aria-sort=").count(), 1, "{html}");
    assert!(html.contains("aria-sort=\"descending\"><a href="), "{html}");

    // Oldest first: the number header goes back to newest, the default.
    let html = page(&f, "&status=all&q=label:bug&kind=bug&sort=oldest", None).await;
    assert!(html.contains("aria-sort=\"ascending\""), "{html}");
    assert!(html.contains(&format!("href=\"{base}\">#</a>")), "{html}");

    // A `sort:` in the query gives way to the header clicked.
    let html = page(&f, "&q=sort:updated-desc+label:bug", None).await;
    assert!(
        html.contains(
            "href=\"/team/proj?view=issues&amp;status=open&amp;q=label%3Abug&amp;sort=priority\">priority</a>"
        ),
        "{html}"
    );
}

#[tokio::test]
async fn the_toolbar_folds_the_less_used_filters_and_counts_the_ones_set() {
    let f = tracker_fixture(&[]).await;
    let html = page(&f, "", None).await;
    let folded = between(&html, "issue-more-filters", "</details>");
    assert!(folded.contains("<summary>more filters</summary>"), "{folded}");
    for name in ["priority", "kind", "author", "sort"] {
        assert!(folded.contains(&format!("name=\"{name}\"")), "{name}: {folded}");
    }
    for name in [
        "name=\"q\"",
        "name=\"assignee\"",
        "name=\"label\"",
        "name=\"milestone\"",
    ] {
        assert!(!folded.contains(name), "{name}: {folded}");
    }
    // An anonymous visitor has no views to open and nothing to file.
    assert!(!html.contains("issue-views"), "{html}");
    assert!(!html.contains("view=new_issue\">new task</a></div>"), "{html}");

    let html = page(&f, "&priority=high&author=alice&sort=oldest", None).await;
    assert!(html.contains("<summary>more filters (2)</summary>"), "{html}");
}

#[tokio::test]
async fn a_signed_in_user_gets_new_task_above_the_table_and_a_views_menu_for_a_query() {
    let f = tracker_fixture(&[]).await;
    seed(&f, issue(1, "one")).await;
    let carol = developer(&f).await;

    let html = page(&f, "", Some(&carol)).await;
    let new_task = html.find("view=new_issue\">new task</a>").expect("new task");
    assert!(new_task < html.find("issue-list").unwrap(), "{html}");
    assert!(!html.contains("issue-views"), "{html}");

    let html = page(&f, "&q=one", Some(&carol)).await;
    let views = between(&html, "issue-views", "</details>");
    assert!(views.contains("<summary>views</summary>"), "{views}");
    assert!(views.contains("id=\"saved-filter-form\""), "{views}");
}

#[tokio::test]
async fn the_bulk_bar_offers_priority_and_kind_to_developers_only() {
    let f = tracker_fixture(&[]).await;
    seed(&f, issue(1, "one")).await;
    let anonymous = page(&f, "", None).await;
    assert!(
        !anonymous.contains("issue-bulk") && !anonymous.contains("data-bulk"),
        "{anonymous}"
    );

    let carol = developer(&f).await;
    let html = page(&f, "", Some(&carol)).await;
    let bar = between(&html, "id=\"issue-bulk-actions\"", "</p>");
    for needed in [
        "<option value=\"set_priority\">set priority</option>",
        "<option value=\"set_kind\">set kind</option>",
        "name=\"priority\"",
        "name=\"kind\"",
        "<option value=\"high\">High</option>",
        "data-bulk-count=\"selected: {n}\"",
    ] {
        assert!(bar.contains(needed), "{needed}: {bar}");
    }
    assert!(
        html.contains("data-bulk-all=\"\" aria-label=\"select all\" hidden"),
        "{html}"
    );
}

#[tokio::test]
async fn the_list_reads_in_spanish() {
    let f = tracker_fixture(&[]).await;
    seed(&f, issue(1, "uno")).await;
    let carol = developer(&f).await;
    let html = page(&f, "&q=uno", Some(&format!("{carol}; locale=es"))).await;
    for text in [
        "más filtros",
        "vistas",
        ">actualizada</a>",
        ">asignados</th>",
        "cambiar la prioridad",
        "marcadas: {n}",
        "aria-label=\"marcar todas\"",
    ] {
        assert!(html.contains(text), "{text}: {html}");
    }
}

#[tokio::test]
async fn an_unapplied_quick_filter_does_not_look_like_an_applied_one() {
    let f = tracker_fixture(&[]).await;
    seed(&f, issue(1, "one")).await;
    let cookie = developer(&f).await;

    let off = page(&f, "", Some(&cookie)).await;
    assert!(
        off.contains(r#"id="quick-assigned-to-me" class="btn secondary""#),
        "{off}"
    );

    let on = page(&f, "&q=assignee:me", Some(&cookie)).await;
    assert!(on.contains(r#"id="quick-assigned-to-me" class="btn active""#), "{on}");
    assert!(on.contains(r#"id="quick-created-by-me" class="btn secondary""#), "{on}");
}
