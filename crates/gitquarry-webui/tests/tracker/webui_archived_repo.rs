#![cfg(feature = "tracker")]
//! An archived repo's issues, board and milestones: every form answers 403 and the
//! pages offer none of them.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, set_archived, tracker_fixture};
use gitquarry_tracker::domain::{board, issue, milestone};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

const REPO: (&str, &str) = ("repo", "team/proj");

#[tokio::test]
async fn an_archived_repo_takes_no_tracker_change_and_shows_no_form() {
    let f = tracker_fixture(&[]).await;
    let everyone = Viewer::public();
    for title in ["Crash", "Second"] {
        issue::create(&f.tracker, &f.target, title, "- [ ] step", "carol")
            .await
            .unwrap();
    }
    let (comment, ..) = issue::add_comment(&f.tracker, &f.target, &everyone, 1, "carol", "said before", Locale::En)
        .await
        .unwrap();
    milestone::create(&f.tracker, &f.target, "1.0", "", "", "")
        .await
        .unwrap();
    board::add_card(
        &f.tracker,
        &f.target,
        &everyone,
        0,
        CardRef::Note("a note".to_string()),
        "carol",
        Locale::En,
    )
    .await
    .unwrap();
    let before = board::get(&f.tracker, &f.target, &everyone).await.unwrap().0;
    let card = before.columns[0].cards[0].id.to_string();

    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let carol = Session::login(&app, "carol").await;
    set_archived(&f.ctx, &f.repo, true).await;

    let one = ("number", "1");
    let posts: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("/_issues", vec![("title", "New")]),
        ("/_issues/edit", vec![one, ("title", "Changed")]),
        ("/_issues/task", vec![one, ("index", "0")]),
        (
            "/_issues/field",
            vec![one, ("field", "assignees"), ("assignees", "carol")],
        ),
        ("/_issues/relations/add", vec![one, ("kind", "related"), ("other", "2")]),
        (
            "/_issues/relations/remove",
            vec![one, ("kind", "related"), ("other", "2")],
        ),
        ("/_issues/subtasks", vec![one, ("title", "Sub")]),
        ("/_issues/subtasks/add", vec![one, ("child", "2")]),
        ("/_issues/close", vec![one]),
        ("/_issues/transition", vec![one, ("state", "closed")]),
        ("/_issues/reopen", vec![one]),
        ("/_issues/lock", vec![one, ("enabled", "1")]),
        ("/_issues/pin", vec![one, ("enabled", "1")]),
        ("/_issues/bulk", vec![("numbers", "1"), ("action", "close")]),
        ("/_issues/comment", vec![one, ("body", "more")]),
        (
            "/_issues/comment/edit",
            vec![one, ("comment_id", &comment), ("body", "changed")],
        ),
        ("/_issues/comment/delete", vec![one, ("comment_id", &comment)]),
        ("/_milestones", vec![("title", "2.0")]),
        ("/_milestones/edit", vec![one, ("title", "Changed")]),
        ("/_milestones/close", vec![one]),
        ("/_milestones/reopen", vec![one]),
        ("/_milestones/bulk", vec![("numbers", "1"), ("action", "close")]),
        ("/_board/add_column", vec![("name", "x")]),
        ("/_board/rename_column", vec![("column", "0"), ("name", "x")]),
        ("/_board/move_column_up", vec![("column", "1")]),
        ("/_board/move_column_down", vec![("column", "0")]),
        ("/_board/column_settings", vec![("column", "0"), ("wip_limit", "3")]),
        ("/_board/remove_column", vec![("column", "3")]),
        (
            "/_board/add_card",
            vec![("column", "0"), ("kind", "note"), ("value", "x")],
        ),
        ("/_board/remove_card", vec![("card_id", &card)]),
        ("/_board/move_up", vec![("card_id", &card)]),
        ("/_board/move_down", vec![("card_id", &card)]),
        ("/_board/move_card", vec![("card_id", &card), ("to_column", "1")]),
        ("/_board/move_to_column", vec![("card_id", &card), ("to_column", "1")]),
    ];
    let mut wrong = Vec::new();
    for (route, mut fields) in posts {
        fields.push(REPO);
        let page = carol.post(&app, route, &fields).await;
        if page.status != StatusCode::FORBIDDEN || !page.body.contains("archived") {
            wrong.push(format!("{route}: {}", page.status));
        }
    }
    assert!(wrong.is_empty(), "not refused: {wrong:?}");

    for (query, shown) in [
        ("view=issues", "Crash"),
        ("view=issue&number=1", "said before"),
        ("view=issue&number=1&edit=1", "said before"),
        ("view=milestones", "1.0"),
        ("view=board", "a note"),
    ] {
        let page = carol.get(&app, &format!("/team/proj?{query}")).await;
        assert_eq!(page.status, StatusCode::OK, "{query}");
        assert!(page.body.contains(shown), "{query}: {}", page.body);
        // A saved filter is the reader's own.
        let html = page.body.replace("/_issues/filters", "");
        for control in [
            r#"action="/_issues"#,
            r#"action="/_milestones"#,
            r#"action="/_board"#,
            "data-move-url",
            "view=new_issue",
        ] {
            if html.contains(control) {
                wrong.push(format!("{query} offers {control}"));
            }
        }
    }
    let form = carol.get(&app, "/team/proj?view=new_issue").await;
    if form.status != StatusCode::FORBIDDEN {
        wrong.push(format!("the new issue page: {}", form.status));
    }
    assert!(wrong.is_empty(), "still offered: {wrong:?}");

    let link = f.ctx.tracker.as_ref().unwrap();
    let issues = gitquarry_core::tracker_client::search_issues(link, &f.repo.uid, &everyone, "", 10)
        .await
        .unwrap();
    let mut titles: Vec<_> = issues.into_iter().map(|issue| issue.title).collect();
    titles.sort_unstable();
    assert_eq!(titles, ["Crash", "Second"]);
    let after = board::get(&f.tracker, &f.target, &everyone).await.unwrap().0;
    assert_eq!(after.columns.len(), before.columns.len());
}

/// What only reads the repo, and what is the reader's own, still works.
#[tokio::test]
async fn an_archived_repo_still_suggests_previews_and_keeps_filters() {
    let f = tracker_fixture(&[]).await;
    issue::create(&f.tracker, &f.target, "Crash", "", "carol")
        .await
        .unwrap();
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let carol = Session::login(&app, "carol").await;
    set_archived(&f.ctx, &f.repo, true).await;

    let suggested = carol.get(&app, "/_issues/suggest?repo=team/proj&q=Cra").await;
    assert_eq!(suggested.status, StatusCode::OK, "{}", suggested.body);
    assert!(suggested.body.contains("Crash"), "{}", suggested.body);
    let preview = carol
        .post(&app, "/_markdown/preview", &[REPO, ("body", "**bold**")])
        .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    for route in ["/_issues/filters", "/_issues/filters/delete"] {
        let fields = [REPO, ("name", "mine"), ("q", "is:open")];
        let page = carol.post(&app, route, &fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{route}: {}", page.body);
    }
}
