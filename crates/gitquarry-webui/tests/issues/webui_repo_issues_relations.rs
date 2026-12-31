#![cfg(feature = "tracker")]
//! An issue's links and estimate on the issue page, and the forms that add and
//! remove them, driven through `webui::router` against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, post_form, tracker_fixture};
use gitquarry_tracker::domain::issue::{self, RelationsEdit};
use gitquarry_wire::tracker::Viewer;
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
    let _ = issue::edit_relations(&f.tracker, &f.target, &Viewer::public(), number, edit, Locale::En)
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
    assert!(html.contains(r#"<li class="relation relation-blocked-by">"#), "{html}");

    let _ = issue::close(&f.tracker, &f.target, &Viewer::public(), n[0], "tester", Locale::En)
        .await
        .unwrap();
    let html = detail(&f, n[1]).await;
    assert!(!html.contains(r#"id="issue-blocked""#), "{html}");
    assert!(
        html.contains(&format!(
            r#"#{} Blocker</a></span><span class="badge">closed</span>"#,
            n[0]
        )),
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
    issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap()
}

async fn link(app: &axum::Router, session: &Session, action: &str, number: u64, kind: &str, other: &str) -> Page {
    let number = number.to_string();
    let fields = [
        ("repo", "team/proj"),
        ("number", &number),
        ("kind", kind),
        ("other", other),
    ];
    session
        .post(app, &format!("/_issues/relations/{action}"), &fields)
        .await
}

async fn page_of(app: &axum::Router, session: &Session, number: u64) -> String {
    session
        .get(app, &format!("/team/proj?view=issue&number={number}"))
        .await
        .body
}

/// The markup between the section's heading and its end.
fn section(html: &str) -> &str {
    let (_, rest) = html
        .split_once(r#"<section class="issue-relations">"#)
        .unwrap_or_else(|| panic!("{html}"));
    rest.split_once("</section>").unwrap().0
}

fn assert_done(page: &Page, number: u64) {
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(
        page.location(),
        format!("/team/proj?view=issue&number={number}#issue-relations")
    );
}

#[tokio::test]
async fn the_author_adds_and_removes_each_kind_of_link_one_at_a_time() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Epic", "Blocker", "Blocked", "Cousin", "Mine", "Second blocker"]).await;
    let [epic, blocker, blocked, cousin, mine, second] = n[..] else {
        unreachable!()
    };
    let none = RelationsEdit {
        actor: "alice",
        parent: None,
        blocks: &[],
        blocked_by: &[],
        estimate: Some(3),
        is_moderator: true,
    };
    relate(&f, mine, none).await;
    let (app, alice) = login(&f, "alice").await;

    let added = [
        ("parent", format!("#{epic}")),
        ("blocked_by", format!(" #{blocker} ")),
        ("blocked_by", second.to_string()),
        ("blocks", blocked.to_string()),
        ("related", cousin.to_string()),
    ];
    for (kind, other) in &added {
        assert_done(&link(&app, &alice, "add", mine, kind, other).await, mine);
    }
    let meta = stored(&f, mine).await;
    assert_eq!(meta.parent, Some(epic));
    assert_eq!(meta.blocked_by, [blocker, second]);
    assert_eq!(meta.blocks, [blocked]);
    assert_eq!(meta.estimate, Some(3));
    assert_eq!(related(&f, mine).await, [cousin]);
    assert_eq!(stored(&f, blocker).await.blocks, [mine]);

    // Adding what is already there changes nothing.
    assert_done(
        &link(&app, &alice, "add", mine, "blocks", &blocked.to_string()).await,
        mine,
    );
    assert_eq!(stored(&f, mine).await.blocks, [blocked]);

    assert_done(
        &link(&app, &alice, "remove", mine, "blocked_by", &blocker.to_string()).await,
        mine,
    );
    let meta = stored(&f, mine).await;
    assert_eq!((meta.parent, meta.estimate), (Some(epic), Some(3)));
    assert_eq!(meta.blocked_by, [second]);
    assert_eq!(meta.blocks, [blocked]);
    assert!(stored(&f, blocker).await.blocks.is_empty());

    for (kind, other) in [
        ("blocked_by", second),
        ("blocks", blocked),
        ("parent", epic),
        ("related", cousin),
    ] {
        assert_done(
            &link(&app, &alice, "remove", mine, kind, &other.to_string()).await,
            mine,
        );
    }
    let meta = stored(&f, mine).await;
    assert_eq!((meta.parent, meta.estimate), (None, Some(3)));
    assert!(meta.blocked_by.is_empty() && meta.blocks.is_empty());
    assert!(related(&f, mine).await.is_empty());
}

#[tokio::test]
async fn one_section_lists_a_row_per_link_and_a_single_add_form() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Epic <script>x</script>", "Blocker", "Blocked", "Cousin", "Mine"]).await;
    let [epic, blocker, blocked, cousin, mine] = n[..] else {
        unreachable!()
    };
    let (app, alice) = login(&f, "alice").await;
    for (kind, other) in [
        ("related", cousin),
        ("blocks", blocked),
        ("blocked_by", blocker),
        ("parent", epic),
    ] {
        assert_done(&link(&app, &alice, "add", mine, kind, &other.to_string()).await, mine);
    }

    let html = page_of(&app, &alice, mine).await;
    assert_eq!(
        html.matches(r#"<section class="issue-relations">"#).count(),
        1,
        "{html}"
    );
    let section = section(&html);
    assert!(section.contains(r#"id="issue-relations">relations</h3>"#), "{section}");
    let rows: Vec<&str> = section.split(r#"<li class="relation "#).skip(1).collect();
    let expected = [
        ("parent", "parent", "parent task", epic),
        ("blocked-by", "blocked_by", "blocked by", blocker),
        ("blocks", "blocks", "blocks", blocked),
        ("related", "related", "related to", cousin),
    ];
    assert_eq!(rows.len(), expected.len() + 1, "{section}");
    for (row, (class, kind, label, other)) in rows.iter().zip(expected) {
        assert!(row.starts_with(&format!("relation-{class}\">")), "{row}");
        assert!(
            row.contains(&format!(r#"<span class="relation-kind">{label}</span>"#)),
            "{row}"
        );
        assert!(row.contains(&format!("number={other}\">#{other} ")), "{row}");
        assert!(row.contains(r#"<span class="badge ok">open</span>"#), "{row}");
        assert!(
            row.contains(r#"<form method="post" action="/_issues/relations/remove" class="relation-remove">"#),
            "{row}"
        );
        assert!(row.contains(r#"name="csrf" value=""#), "{row}");
        assert!(
            row.contains(&format!(
                r#"<input type="hidden" name="kind" value="{kind}"><input type="hidden" name="other" value="{other}">"#
            )),
            "{row}"
        );
        assert!(
            row.contains(&format!(r#"title="remove the link to #{other}"><svg"#)),
            "{row}"
        );
        assert!(
            row.contains(&format!(r#"<span class="sr-only">remove the link to #{other}</span>"#)),
            "{row}"
        );
    }
    assert!(rows[0].contains("Epic &lt;script&gt;x&lt;/script&gt;"), "{}", rows[0]);
    assert!(!html.contains("<script>x"), "{html}");

    let add = rows[expected.len()];
    assert!(add.starts_with(r#"relation-add">"#), "{add}");
    assert!(add.contains(r#"action="/_issues/relations/add""#), "{add}");
    assert!(add.contains(r#"name="csrf" value=""#), "{add}");
    assert!(
        add.contains(r#"<label class="sr-only" for="relation-add-kind">"#),
        "{add}"
    );
    assert!(
        add.contains(r#"<label class="sr-only" for="relation-add-issue">"#),
        "{add}"
    );
    assert!(
        add.contains(concat!(
            r#"<select id="relation-add-kind" name="kind">"#,
            r#"<option value="blocked_by">blocked by</option>"#,
            r#"<option value="blocks">blocks</option>"#,
            r#"<option value="related">related to</option>"#,
            r#"<option value="parent">parent task</option></select>"#,
        )),
        "{add}"
    );
    assert!(
        add.contains(r##"name="other" size="12" required placeholder="#number""##),
        "{add}"
    );
    assert_eq!(section.matches(r#"action="/_issues/relations/add""#).count(), 1);

    let spanish = Session::get_as(
        &app,
        &format!("/team/proj?view=issue&number={mine}"),
        Some(&format!("{}; locale=es", alice.cookie)),
    )
    .await
    .body;
    for text in [
        ">relaciones</h3>",
        ">tipo de vínculo</label>",
        ">número de tarea</label>",
        r##"placeholder="#número""##,
        ">añadir</button>",
        ">bloqueado por</option>",
    ] {
        assert!(spanish.contains(text), "{text}: {spanish}");
    }
    assert!(spanish.contains(&format!("quitar el vínculo con #{epic}")), "{spanish}");
}

#[tokio::test]
async fn a_bad_number_or_a_tracker_refusal_goes_back_and_writes_nothing() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Mine"]).await;
    let mine = n[0];
    let (app, alice) = login(&f, "alice").await;
    let own = mine.to_string();

    for (kind, other) in [
        ("blocks", "two"),
        ("parent", &own),
        ("related", "99"),
        ("blocked_by", "99"),
    ] {
        let page = link(&app, &alice, "add", mine, kind, other).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{kind}={other}: {}", page.body);
        let cookies = format!("{}; {}", alice.cookie, page.cookie("gq_kept"));
        let back = Session::get_as(&app, page.location(), Some(&cookies)).await;
        let section = section(&back.body);
        assert!(section.contains(&format!(r#"value="{other}""#)), "{kind}: {section}");
        assert!(
            section.contains(&format!(r#"<option value="{kind}" selected>"#)),
            "{kind}: {section}"
        );
    }
    let meta = stored(&f, mine).await;
    assert_eq!((meta.parent, meta.blocks.len(), meta.blocked_by.len()), (None, 0, 0));
    assert!(related(&f, mine).await.is_empty());

    let unknown = link(&app, &alice, "add", mine, "child", "1").await;
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", unknown.body);
}

#[tokio::test]
async fn removing_from_a_page_rendered_before_the_parent_changed_keeps_the_new_one() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Old", "New", "Mine"]).await;
    let (app, alice) = login(&f, "alice").await;
    for parent in [n[0], n[1]] {
        assert_done(
            &link(&app, &alice, "add", n[2], "parent", &parent.to_string()).await,
            n[2],
        );
    }
    assert_done(
        &link(&app, &alice, "remove", n[2], "parent", &n[0].to_string()).await,
        n[2],
    );
    assert_eq!(stored(&f, n[2]).await.parent, Some(n[1]));
}

#[tokio::test]
async fn someone_who_cannot_edit_the_issue_gets_a_403_and_no_forms() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Epic", "Mine", "Loose"]).await;
    let none = RelationsEdit {
        actor: "alice",
        parent: Some(n[0]),
        blocks: &[],
        blocked_by: &[],
        estimate: None,
        is_moderator: true,
    };
    relate(&f, n[1], none).await;
    let (app, bob) = login(&f, "bob").await;

    let html = page_of(&app, &bob, n[1]).await;
    assert!(section(&html).contains("relation relation-parent"), "{html}");
    assert!(!html.contains("/_issues/relations/"), "{html}");
    // Nothing to show and nothing to do.
    let loose = page_of(&app, &bob, n[2]).await;
    assert!(!loose.contains(r#"class="issue-relations""#), "{loose}");

    for (action, kind) in [("add", "blocks"), ("add", "related"), ("remove", "parent")] {
        let page = link(&app, &bob, action, n[1], kind, &n[0].to_string()).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{action} {kind}: {}", page.body);
    }

    let (_, alice) = login(&f, "alice").await;
    let number = n[1].to_string();
    let other = n[0].to_string();
    let fields = [
        ("repo", "team/proj"),
        ("number", &number),
        ("kind", "parent"),
        ("other", &other),
    ];
    for action in ["add", "remove"] {
        let path = format!("/_issues/relations/{action}");
        let forged = post_form(&app, &path, Some(&alice.cookie), &fields).await;
        assert_eq!(forged.status, StatusCode::BAD_REQUEST, "{action}: {}", forged.body);
        let anonymous = post_form(&app, &path, None, &fields).await;
        assert!(
            anonymous.location().starts_with("/_login"),
            "{action}: {}",
            anonymous.body
        );
    }
    let meta = stored(&f, n[1]).await;
    assert_eq!((meta.parent, meta.blocks.len()), (Some(n[0]), 0));
    assert!(related(&f, n[1]).await.is_empty());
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
        let _ = issue::change(
            &f.tracker,
            &f.target,
            &Viewer::public(),
            number,
            "alice",
            task,
            Locale::En,
        )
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
    let related = issue::related(&f.tracker, &f.target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap();
    related.issues.iter().map(|issue| issue.number).collect()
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
        let page = link(&app, &bob, "add", number, "related", &other.to_string()).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    }
    assert!(related(&f, mine).await.is_empty());
}
