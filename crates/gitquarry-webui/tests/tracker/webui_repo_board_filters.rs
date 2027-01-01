#![cfg(feature = "tracker")]
//! The board's search, "only mine", "unassigned" and clearing them, all
//! through the query string.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::{self, MrMetadataEdit, NewMergeRequest};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, blank_board, git, tracker_fixture};
use gitquarry_tracker::domain::issue::IssueChange;
use gitquarry_tracker::domain::{board, issue};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

/// One column: issue #1 "Fix Crash" assigned to `dev`, issue #2 "Write docs"
/// with nobody, and the note "buy milk".
async fn mixed_board(f: &TrackerFixture) -> (axum::Router, Session) {
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "A").await.unwrap();
    for title in ["Fix Crash", "Write docs"] {
        let number = issue::create(&f.tracker, &f.target, title, "", "alice")
            .await
            .unwrap()
            .number;
        board::add_card(
            &f.tracker,
            &f.target,
            &Viewer::public(),
            0,
            CardRef::Issue(number),
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }
    let note = CardRef::Note("buy milk".into());
    board::add_card(&f.tracker, &f.target, &Viewer::public(), 0, note, "alice", Locale::En)
        .await
        .unwrap();
    gitquarry_test_support::user(&f.ctx, "dev", false).await;
    let _ = user::set_repo_perm(&f.ctx, "dev", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let assign = IssueChange::SetAssignee(Some("dev"));
    let _ = issue::change(&f.tracker, &f.target, &Viewer::public(), 1, "alice", assign, Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "dev").await;
    (app, session)
}

/// Which of the three cards the page shows.
fn shown(html: &str) -> Vec<&'static str> {
    let (_, board) = html.split_once(r#"<div class="board-columns full-bleed""#).unwrap();
    ["Fix Crash", "Write docs", "buy milk"]
        .into_iter()
        .filter(|card| board.contains(&format!("{card}</")))
        .collect()
}

#[tokio::test]
async fn the_search_matches_titles_notes_and_numbers_whatever_their_case() {
    let f = tracker_fixture(&[]).await;
    let (app, dev) = mixed_board(&f).await;
    for (query, expected) in [
        ("crash", vec!["Fix Crash"]),
        ("MILK", vec!["buy milk"]),
        ("%232", vec!["Write docs"]),
        ("nothing", vec![]),
        ("", vec!["Fix Crash", "Write docs", "buy milk"]),
    ] {
        let html = dev.get(&app, &format!("/team/proj?view=board&q={query}")).await.body;
        assert_eq!(shown(&html), expected, "q={query}: {html}");
    }
    let html = dev.get(&app, "/team/proj?view=board&q=crash").await.body;
    assert!(html.contains(r#"value="crash""#), "{html}");
    assert!(!html.contains("data-move-url"), "dragging is off while searching");
}

#[tokio::test]
async fn only_mine_and_unassigned_keep_the_issue_cards_that_fit() {
    let f = tracker_fixture(&[]).await;
    let (app, dev) = mixed_board(&f).await;

    let mine = dev.get(&app, "/team/proj?view=board&mine=1").await.body;
    assert_eq!(shown(&mine), ["Fix Crash"], "{mine}");
    assert!(
        mine.contains(r#"<input type="hidden" name="mine" value="1">"#),
        "{mine}"
    );

    let free = dev.get(&app, "/team/proj?view=board&unassigned=1").await.body;
    assert_eq!(shown(&free), ["Write docs"], "a note can't be assigned: {free}");

    let both = dev.get(&app, "/team/proj?view=board&mine=1&unassigned=1").await.body;
    assert!(shown(&both).is_empty(), "{both}");
}

#[tokio::test]
async fn the_switches_keep_the_other_filters_and_clearing_drops_them_all() {
    let f = tracker_fixture(&[]).await;
    let (app, dev) = mixed_board(&f).await;

    let all = dev.get(&app, "/team/proj?view=board").await.body;
    assert!(!all.contains("clear filters"), "{all}");

    let html = dev.get(&app, "/team/proj?view=board&q=a%26b&unassigned=1").await.body;
    assert!(
        html.contains(r#"href="/team/proj?view=board&amp;q=a%26b&amp;mine=1""#),
        "{html}"
    );
    assert!(html.contains(r#"href="/team/proj?view=board&amp;q=a%26b""#), "{html}");
    assert!(
        html.contains(r#"<a href="/team/proj?view=board">clear filters</a>"#),
        "{html}"
    );
}

#[tokio::test]
async fn an_anonymous_viewer_searches_but_has_no_cards_of_their_own() {
    let f = tracker_fixture(&[]).await;
    let (app, _dev) = mixed_board(&f).await;
    let html = Session::get_as(&app, "/team/proj?view=board&mine=1", None).await.body;
    assert_eq!(shown(&html), ["Fix Crash", "Write docs", "buy milk"], "{html}");
    assert!(!html.contains("only mine"), "{html}");
    let html = Session::get_as(&app, "/team/proj?view=board&q=docs", None).await.body;
    assert_eq!(shown(&html), ["Write docs"], "{html}");
}

#[tokio::test]
async fn a_search_is_bounded_and_printed_escaped() {
    let f = tracker_fixture(&[]).await;
    let (app, dev) = mixed_board(&f).await;
    for query in ["a".repeat(101), "a%00b".to_string()] {
        let page = dev.get(&app, &format!("/team/proj?view=board&q={query}")).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    }
    let page = dev.get(&app, "/team/proj?view=board&q=%22%3E%3Cscript%3E").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(!page.body.contains(r#""><script>"#), "{}", page.body);
}

#[tokio::test]
async fn a_merge_request_card_is_found_by_its_title_and_its_assignee() {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    let (app, dev) = mixed_board(&f).await;
    git(f.work.path(), &["checkout", "-b", "feature"]).await;
    f.work.commit(&[("b.txt", "b\n")], "feature").await;
    f.work.push(&f.repo, "refs/heads/feature").await;
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add b",
        description: "d",
        author: "alice",
    };
    let number = merge_request::create(&f.ctx, &f.repo, new, Locale::En)
        .await
        .unwrap()
        .number;
    let edit = MrMetadataEdit {
        title: "Add b",
        description: "d",
        labels_csv: "",
        assignees_csv: "dev",
        reviewers_csv: "",
        milestone: None,
    };
    let _ = merge_request::edit_metadata(&f.ctx, &f.repo, number, edit, "alice", Locale::En)
        .await
        .unwrap();
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::MergeRequest(number),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    for query in ["q=add%20b", "mine=1", "assignee=dev"] {
        let html = dev.get(&app, &format!("/team/proj?view=board&{query}")).await.body;
        assert!(html.contains(">Add b</a>"), "{query}: {html}");
        assert!(!html.contains("buy milk</"), "{query}: {html}");
    }
    let html = dev.get(&app, "/team/proj?view=board&unassigned=1").await.body;
    assert!(!html.contains(">Add b</a>"), "{html}");

    let query = format!("q=%21{number}");
    let html = dev.get(&app, &format!("/team/proj?view=board&{query}")).await.body;
    assert!(html.contains(">Add b</a>"), "{query}: {html}");
    assert!(
        html.contains(&format!(
            r#"<span class="sr-only">merge request </span>!{number}</span>"#
        )),
        "{html}"
    );
    assert!(!html.contains(&format!("#{number} Add b")), "{html}");
}

#[tokio::test]
async fn only_the_lanes_are_wider_than_the_reading_column() {
    let f = tracker_fixture(&[]).await;
    let (app, dev) = mixed_board(&f).await;
    let html = dev.get(&app, "/team/proj?view=board").await.body;
    let css = dev.get(&app, "/_assets/style.css").await.body;
    assert!(html.contains(r#"<div class="board-columns full-bleed""#), "{html}");
    assert!(!css.contains("#content:has(.board-columns)"));
    assert!(css.contains("html:has(.full-bleed) { overflow-x: clip; }"));
}

#[tokio::test]
async fn adding_a_column_sits_beside_the_heading_not_among_the_lanes() {
    let f = tracker_fixture(&[]).await;
    let (app, dev) = mixed_board(&f).await;
    let html = dev.get(&app, "/team/proj?view=board").await.body;
    let (before, lanes) = html.split_once(r#"<div class="board-columns"#).unwrap();
    assert!(before.contains(r#"class="board-newcol""#), "{html}");
    assert!(!lanes.contains(r#"class="board-newcol""#), "{html}");
}
