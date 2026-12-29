#![cfg(feature = "tracker")]
//! An issue's parent, dependencies and estimate on the issue page, driven
//! through `webui::router` against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue::{self, RelationsEdit};
use std::sync::Arc;

async fn issues(f: &TrackerFixture, titles: &[&str]) -> Vec<u64> {
    let mut numbers = Vec::with_capacity(titles.len());
    for title in titles {
        numbers.push(
            issue::create(&f.tracker, &f.target, title, "", "alice")
                .await
                .unwrap()
                .number,
        );
    }
    numbers
}

async fn relate(f: &TrackerFixture, number: u64, edit: RelationsEdit<'_>) {
    let _ = issue::edit_relations(&f.tracker, &f.target, number, edit, Locale::En)
        .await
        .unwrap();
}

async fn detail(f: &TrackerFixture, number: u64) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?view=issue&number={number}"), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn the_page_shows_the_breadcrumb_children_and_estimate() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Epic", "Story", "Task"]).await;
    let none = RelationsEdit {
        actor: "alice",
        parent: None,
        blocks: &[],
        blocked_by: &[],
        estimate: None,
        is_moderator: true,
    };
    relate(
        &f,
        n[1],
        RelationsEdit {
            actor: "alice",
            parent: Some(n[0]),
            estimate: Some(8),
            ..none
        },
    )
    .await;
    relate(
        &f,
        n[2],
        RelationsEdit {
            actor: "alice",
            parent: Some(n[1]),
            ..none
        },
    )
    .await;

    let html = detail(&f, n[1]).await;
    assert!(html.contains(r#"<ol class="breadcrumb">"#), "{html}");
    assert!(html.contains(&format!("#{} Epic</a>", n[0])), "{html}");
    assert!(html.contains(r#"id="issue-subtasks""#), "{html}");
    assert!(html.contains(&format!("#{} Task</a> (open)", n[2])), "{html}");
    assert!(
        html.contains(r#"<span class="sidebar-field-value">8 points</span>"#)
            || html.contains(r#"<div class="sidebar-field-value">8 points</div>"#),
        "{html}"
    );
}

#[tokio::test]
async fn the_blocked_banner_follows_the_blockers_state() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Blocker", "Blocked"]).await;
    relate(
        &f,
        n[1],
        RelationsEdit {
            actor: "alice",
            parent: None,
            blocks: &[],
            blocked_by: &[n[0]],
            estimate: None,
            is_moderator: true,
        },
    )
    .await;

    let html = detail(&f, n[1]).await;
    assert!(html.contains(r#"id="issue-blocked""#), "{html}");
    assert!(
        html.contains(&format!(
            "blocked by <a href=\"/team/proj?view=issue&amp;number={}\">#{} Blocker</a> (open)",
            n[0], n[0]
        )),
        "{html}"
    );
    let blocker = detail(&f, n[0]).await;
    assert!(
        blocker.contains(r#"<li class="relation relation-blocks">"#),
        "{blocker}"
    );

    let _ = issue::close(&f.tracker, &f.target, n[0], "tester", Locale::En)
        .await
        .unwrap();
    let html = detail(&f, n[1]).await;
    assert!(!html.contains(r#"id="issue-blocked""#), "{html}");
    assert!(
        html.contains(&format!(r#"#{} Blocker</a> <span class="badge">closed</span>"#, n[0])),
        "{html}"
    );
}

async fn login(f: &TrackerFixture, name: &str) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    (app, session)
}

async fn stored(f: &TrackerFixture, number: u64) -> gitquarry_tracker::storage::issues::IssueMeta {
    issue::get(&f.tracker, &f.target, number).await.unwrap().unwrap()
}

#[tokio::test]
async fn the_author_saves_the_relations_form_and_sees_it_prefilled() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Epic", "Blocker", "Mine"]).await;
    let (app, alice) = login(&f, "alice").await;
    let number = n[2].to_string();
    let parent = format!("#{}", n[0]);
    let blocked_by = format!(" #{} ", n[1]);

    let page = alice
        .post(
            &app,
            "/_issues/relations",
            &[
                ("repo", "team/proj"),
                ("number", &number),
                ("parent", &parent),
                ("blocked_by", &blocked_by),
                ("blocks", ""),
                ("estimate", "3"),
            ],
        )
        .await;
    assert!(page.status.is_redirection(), "{}: {}", page.status, page.body);
    let mine = stored(&f, n[2]).await;
    assert_eq!(mine.parent, Some(n[0]));
    assert_eq!(mine.blocked_by, vec![n[1]]);
    assert_eq!(mine.estimate, Some(3));
    assert_eq!(stored(&f, n[1]).await.blocks, vec![n[2]]);

    let html = Session::get_as(
        &app,
        &format!("/team/proj?view=issue&number={}", n[2]),
        Some(alice.cookie.as_str()),
    )
    .await
    .body;
    assert!(html.contains(r#"action="/_issues/relations""#), "{html}");
    assert!(
        html.contains(&format!(r#"name="parent" size="10" value="{}""#, n[0])),
        "{html}"
    );
    assert!(
        html.contains(&format!(r#"name="blocked_by" size="40" value="{}""#, n[1])),
        "{html}"
    );
    assert!(html.contains(r#"value="3""#), "{html}");

    // Cleared again with blank fields.
    let page = alice
        .post(
            &app,
            "/_issues/relations",
            &[("repo", "team/proj"), ("number", &number)],
        )
        .await;
    assert!(page.status.is_redirection(), "{}: {}", page.status, page.body);
    let mine = stored(&f, n[2]).await;
    assert_eq!((mine.parent, mine.blocked_by.len(), mine.estimate), (None, 0, None));
    assert!(stored(&f, n[1]).await.blocks.is_empty());
}

#[tokio::test]
async fn a_bad_number_or_a_tracker_refusal_goes_back_and_writes_nothing() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Mine"]).await;
    let (app, alice) = login(&f, "alice").await;
    let number = n[0].to_string();

    for (field, value) in [
        ("blocks", "1, two"),
        ("estimate", "lots"),
        ("parent", &number),
        ("estimate", "1001"),
    ] {
        let page = alice
            .post(
                &app,
                "/_issues/relations",
                &[("repo", "team/proj"), ("number", &number), (field, value)],
            )
            .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{field}={value}: {}", page.body);
        let cookies = format!("{}; {}", alice.cookie, page.cookie("gq_kept"));
        let back = Session::get_as(&app, page.location(), Some(&cookies)).await;
        assert!(
            back.body.contains(&format!(r#"value="{value}""#)),
            "{field}: {}",
            back.body
        );
    }
    let mine = stored(&f, n[0]).await;
    assert_eq!((mine.parent, mine.blocks.len(), mine.estimate), (None, 0, None));
}

#[tokio::test]
async fn someone_who_cannot_edit_the_issue_gets_a_403_and_no_form() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Epic", "Mine"]).await;
    let (app, bob) = login(&f, "bob").await;
    let number = n[1].to_string();
    let parent = n[0].to_string();

    let html = Session::get_as(
        &app,
        &format!("/team/proj?view=issue&number={}", n[1]),
        Some(bob.cookie.as_str()),
    )
    .await
    .body;
    assert!(!html.contains(r#"action="/_issues/relations""#), "{html}");
    let page = bob
        .post(
            &app,
            "/_issues/relations",
            &[("repo", "team/proj"), ("number", &number), ("parent", &parent)],
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(stored(&f, n[1]).await.parent, None);
}

#[tokio::test]
async fn an_issue_page_lists_the_issues_that_mention_it() {
    let f = tracker_fixture(&[]).await;
    let target = issues(&f, &["Target"]).await[0];
    let mention = issue::create(&f.tracker, &f.target, "Mentions it", &format!("see #{target}"), "alice")
        .await
        .unwrap()
        .number;

    let html = detail(&f, target).await;
    assert!(html.contains(r#"id="mentioned-in""#), "{html}");
    assert!(html.contains(&format!("#{mention} Mentions it</a> (open)")), "{html}");
    assert!(!detail(&f, mention).await.contains(r#"id="mentioned-in""#));
}

#[tokio::test]
async fn a_merge_request_page_lists_the_issues_that_mention_its_number() {
    let f = tracker_fixture(&[("f.txt", "hello\n")]).await;
    gitquarry_test_support::git(f.work.path(), &["checkout", "--quiet", "-b", "feature"]).await;
    f.work.commit(&[("f.txt", "hello\nworld\n")], "add world").await;
    f.work.push(&f.repo, "refs/heads/main").await;
    let new = gitquarry_core::domain::merge_request::NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add world",
        description: "",
        author: "alice",
    };
    let mr = gitquarry_core::domain::merge_request::create(&f.ctx, &f.repo, new, Locale::En)
        .await
        .unwrap();
    let mention = gitquarry_tracker::storage::issues::IssueMeta {
        number: 5,
        title: "Waiting on the merge".to_string(),
        body: format!("lands with !{}", mr.number),
        ..Default::default()
    };
    let _ = gitquarry_tracker::storage::issues::put_issue(
        f.tracker.backend.as_ref(),
        &f.tracker.cipher,
        &f.target.uid,
        &mention,
        None,
    )
    .await
    .unwrap();

    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?view=merge&number={}", mr.number), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(r#"id="mentioned-in""#), "{}", page.body);
    assert!(page.body.contains("#5 Waiting on the merge</a>"), "{}", page.body);
}

/// Stored before the kinds had levels, as a repo that upgrades has it.
#[tokio::test]
async fn a_stored_parent_the_levels_no_longer_allow_is_kept_and_warned_about() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Above", "Below", "Fine"]).await;
    let set_kinds = |raw: &'static str| {
        let (ctx, repo) = (&f.ctx, &f.repo);
        async move {
            let in_use = std::collections::BTreeSet::new();
            let field = gitquarry_core::domain::issue_fields::IssueField::Kind;
            let _ = gitquarry_core::domain::issue_fields::set_choices(ctx, repo, field, raw, &in_use, Locale::En)
                .await
                .unwrap();
        }
    };
    set_kinds("task | Task\nbug | Bug").await;
    for number in [n[0], n[1]] {
        let task = issue::IssueChange::SetKind(Some("task"));
        let _ = issue::change(&f.tracker, &f.target, number, "alice", task, Locale::En)
            .await
            .unwrap();
    }
    for number in [n[1], n[2]] {
        let edit = RelationsEdit {
            actor: "alice",
            parent: Some(n[0]),
            blocks: &[],
            blocked_by: &[],
            estimate: None,
            is_moderator: true,
        };
        relate(&f, number, edit).await;
    }
    let warning = r#"id="issue-level-mismatch""#;
    assert!(!detail(&f, n[1]).await.contains(warning));

    set_kinds("").await;
    for (page, named, unnamed) in [(n[0], n[1], n[2]), (n[1], n[0], n[2])] {
        let html = detail(&f, page).await;
        let (_, rest) = html.split_once(warning).unwrap_or_else(|| panic!("{html}"));
        let (banner, _) = rest.split_once("</div>").unwrap();
        assert!(banner.contains(&format!(">#{named} ")), "{banner}");
        assert!(!banner.contains(&format!(">#{unnamed} ")), "{banner}");
    }
    assert!(!detail(&f, n[2]).await.contains(warning));
    assert_eq!(stored(&f, n[1]).await.parent, Some(n[0]));
}

async fn related(f: &TrackerFixture, number: u64) -> Vec<u64> {
    let related = issue::related(&f.tracker, &f.target, number).await.unwrap().unwrap();
    related.issues.iter().map(|issue| issue.number).collect()
}

#[tokio::test]
async fn the_related_form_saves_only_what_its_reader_changed() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Mine", "First", "Second", "Meanwhile"]).await;
    let (app, alice) = login(&f, "alice").await;
    let number = n[0].to_string();
    let save = |related: String, was: String| {
        let fields = [
            ("repo", "team/proj".to_string()),
            ("number", number.clone()),
            ("related", related),
            ("was", was),
        ];
        let (app, alice) = (&app, &alice);
        async move {
            let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            alice.post(app, "/_issues/related", &fields).await
        }
    };

    let page = save(format!("#{}", n[1]), String::new()).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let html = detail(&f, n[1]).await;
    assert!(html.contains(r#"<li class="relation relation-related">"#), "{html}");
    assert!(
        html.contains(&format!(r#"#{} Mine</a> <span class="badge ok">open</span>"#, n[0])),
        "{html}"
    );

    // A page rendered now, saved after another link was made.
    let was = n[1].to_string();
    let page = save(format!("{}, {}", n[1], n[3]), was.clone()).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let page = save(n[2].to_string(), was).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(related(&f, n[0]).await, [n[2], n[3]]);
    assert!(related(&f, n[1]).await.is_empty());

    let page = save(n[0].to_string(), String::new()).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let page = save("two".to_string(), String::new()).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(page.cookie("gq_kept").contains("related=two"));
    assert_eq!(related(&f, n[0]).await, [n[2], n[3]]);
}

#[tokio::test]
async fn below_developer_only_ones_own_issues_are_related() {
    let f = tracker_fixture(&[]).await;
    let theirs = issues(&f, &["Theirs"]).await[0];
    let mine = issue::create(&f.tracker, &f.target, "Mine", "", "bob")
        .await
        .unwrap()
        .number;
    let (app, bob) = login(&f, "bob").await;
    for (number, other) in [(theirs, mine), (mine, theirs)] {
        let (number, other) = (number.to_string(), other.to_string());
        let fields = [("repo", "team/proj"), ("number", &number), ("related", &other)];
        let page = bob.post(&app, "/_issues/related", &fields).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    }
    assert!(related(&f, mine).await.is_empty());
}
