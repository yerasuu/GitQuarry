#![cfg(feature = "tracker")]
//! The milestones view and the milestone picker on an issue, driven through
//! `webui::router` against a real tracker.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::milestone;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;
use std::sync::atomic::Ordering;

async fn view(f: &TrackerFixture, query: &str, cookie: Option<&str>) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?{query}"), cookie).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn milestones_list_shows_hint_when_empty() {
    let f = tracker_fixture(&[]).await;
    let html = view(&f, "view=milestones", None).await;
    assert!(html.contains("no open milestones"), "{html}");
    assert!(html.contains("no closed milestones"), "{html}");
}

#[tokio::test]
async fn milestones_list_shows_each_milestone_split_by_status() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v1.0", "first stable", "2026-12-01", "")
        .await
        .unwrap();
    let closed = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v0.9", "beta", "", "")
        .await
        .unwrap();
    let _ = gitquarry_tracker::domain::milestone::close(&f.tracker, &f.target, closed.number, Locale::En)
        .await
        .unwrap();

    let html = view(&f, "view=milestones", None).await;
    assert!(html.contains("v1.0"), "{html}");
    assert!(html.contains("v0.9"), "{html}");
    assert!(html.contains("2026-12-01"), "{html}");
    // Anonymous viewer: no manage forms (create/close/reopen).
    assert!(!html.contains(r#"action="/_milestones""#));
    assert!(!html.contains(r#"action="/_milestones/close""#));
}

#[tokio::test]
async fn issue_edit_form_marks_the_current_milestone_selected() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v1.0", "", "", "")
        .await
        .unwrap();
    let current = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v2.0", "", "", "")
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
            milestone: Some(current.number),
            fields: Default::default(),
        },
        Locale::En,
    )
    .await
    .unwrap();
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "carol").await;

    let html = view(
        &f,
        &format!("view=issue&number={}", issue.number),
        Some(&session.cookie),
    )
    .await;
    assert!(
        html.contains(&format!(r#"value="{}" selected"#, current.number)),
        "{html}"
    );
    assert!(!html.contains(r#"value="1" selected"#), "{html}");
}

/// `fields` POSTed to `route` by a logged-in user with no grant on
/// `team/proj` after it was made private: refused as 404, the same answer a
/// repo that doesn't exist gets, not as a 403 that confirms it does.
async fn assert_hidden_from_an_outsider(route: &str, fields: &[(&str, &str)]) {
    let f = tracker_fixture(&[]).await;
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.visibility = Visibility::Private;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    gitquarry_test_support::user(&f.ctx, "mallory", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "mallory").await;

    let mut all = vec![("repo", "team/proj")];
    all.extend_from_slice(fields);
    let page = session.post(&app, route, &all).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{route}: {}", page.body);
    let refusal = gitquarry_i18n::shared::repo::write_permission_required(Locale::En);
    assert!(!page.body.contains(&refusal), "{route}: {}", page.body);
}

#[tokio::test]
async fn milestones_create_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_milestones", &[("title", "v1")]).await;
}

#[tokio::test]
async fn milestones_edit_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_milestones/edit", &[("number", "1"), ("title", "v1")]).await;
}

#[tokio::test]
async fn milestones_close_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_milestones/close", &[("number", "1")]).await;
}

#[tokio::test]
async fn milestones_reopen_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_milestones/reopen", &[("number", "1")]).await;
}

#[tokio::test]
async fn milestones_bulk_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_milestones/bulk", &[("action", "close")]).await;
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
async fn milestones_bulk_close_and_reopen_apply_to_every_repeated_number() {
    use gitquarry_tracker::storage::milestones::MilestoneStatus;
    let f = tracker_fixture(&[]).await;
    for title in ["v1", "v2", "v3"] {
        gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, title, "", "", "")
            .await
            .unwrap();
    }
    let (app, carol) = developer_session(&f).await;

    for (action, expected) in [("close", MilestoneStatus::Closed), ("reopen", MilestoneStatus::Open)] {
        let fields = [
            ("repo", "team/proj"),
            ("numbers", "1"),
            ("numbers", "2"),
            ("numbers", "3"),
            ("action", action),
        ];
        let page = carol.post(&app, "/_milestones/bulk", &fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        for number in [1, 2, 3] {
            let milestone = gitquarry_tracker::domain::milestone::get(&f.tracker, &f.target, number)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(milestone.status, expected, "{action} #{number}");
        }
    }
}

#[tokio::test]
async fn milestones_bulk_refuses_a_selection_over_the_cap() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = developer_session(&f).await;
    let numbers: Vec<String> = (1..=101).map(|n| n.to_string()).collect();
    let mut fields = vec![("repo", "team/proj"), ("action", "close")];
    fields.extend(numbers.iter().map(|n| ("numbers", n.as_str())));
    let page = carol.post(&app, "/_milestones/bulk", &fields).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

#[tokio::test]
async fn an_open_milestone_past_its_due_date_is_marked_overdue() {
    let f = tracker_fixture(&[]).await;
    let create = |title: &'static str, due: &'static str| {
        gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, title, "", due, "")
    };
    create("stale", "2020-01-01").await.unwrap();
    create("distant", "2999-01-01").await.unwrap();
    let closed = create("shipped", "2020-02-02").await.unwrap();
    let _ = gitquarry_tracker::domain::milestone::close(&f.tracker, &f.target, closed.number, Locale::En)
        .await
        .unwrap();

    let html = view(&f, "view=milestones", None).await;
    assert_eq!(html.matches(r#"class="overdue badge""#).count(), 1, "{html}");
    let marker = html.find(r#"class="overdue badge""#).unwrap();
    assert!(
        html[..marker].rfind("stale").is_some_and(|at| marker - at < 400),
        "{html}"
    );
}

#[tokio::test]
async fn milestones_are_listed_soonest_due_first() {
    let f = tracker_fixture(&[]).await;
    for (title, due) in [("later", "2998-06-01"), ("nodate", ""), ("sooner", "2997-01-01")] {
        gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, title, "", due, "")
            .await
            .unwrap();
    }
    let html = view(&f, "view=milestones", None).await;
    let at = |title: &str| html.find(&format!("#{title}")).or_else(|| html.find(title)).unwrap();
    assert!(at("sooner") < at("later") && at("later") < at("nodate"), "{html}");
}

#[tokio::test]
async fn a_milestone_description_renders_as_sanitised_markdown_with_mentions() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Tracked", "b", "alice")
        .await
        .unwrap();
    gitquarry_tracker::domain::milestone::create(
        &f.tracker,
        &f.target,
        "v1.0",
        "**ship it** see #1 and #77\n\n<script>alert(1)</script>\n\n[bad](javascript:alert(1))",
        "",
        "",
    )
    .await
    .unwrap();

    let html = view(&f, "view=milestones", None).await;
    assert!(html.contains("<strong>ship it</strong>"), "{html}");
    assert!(html.contains(r#"<a href="#), "{html}");
    assert!(html.contains("#77"), "{html}");
    assert!(!html.contains("<script>alert(1)"), "{html}");
    assert!(!html.contains("javascript:"), "{html}");
}

/// Anyone who can read the repo opens this page, so what it asks the tracker
/// must not grow with the descriptions (#774).
#[tokio::test]
async fn the_milestones_page_looks_every_mention_up_at_once() {
    let f = tracker_fixture(&[]).await;
    for title in ["one", "two"] {
        gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, title, "b", "alice")
            .await
            .unwrap();
    }
    for n in 0..12 {
        let description = format!("after #1 and #2, not #{} nor #{}", 100 + n, 200 + n);
        milestone::create(&f.tracker, &f.target, &format!("v{n}"), &description, "", "")
            .await
            .unwrap();
    }

    let before = f.tracker_calls.load(Ordering::SeqCst);
    let html = view(&f, "view=milestones", None).await;
    let calls = f.tracker_calls.load(Ordering::SeqCst) - before;
    for number in [1, 2] {
        let links = html.matches(&format!(">#{number}</a>")).count();
        assert_eq!(links, 12, "#{number}: {html}");
    }
    assert!(!html.contains(">#100</a>"), "{html}");
    assert!(calls <= 2, "{calls} calls to the tracker for one page");
}

/// Only so many numbers are looked up for one page, whatever its milestones
/// say; the rest stay text.
#[tokio::test]
async fn mentions_past_what_one_page_looks_up_stay_text() {
    let f = tracker_fixture(&[]).await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "one", "b", "alice")
        .await
        .unwrap();
    for n in 0..5_u64 {
        let missing: Vec<String> = (0..50).map(|i| format!("!{}", 1000 * (n + 1) + i)).collect();
        let due = format!("2997-01-0{}", n + 1);
        milestone::create(&f.tracker, &f.target, "v", &missing.join(" "), &due, "")
            .await
            .unwrap();
    }
    milestone::create(&f.tracker, &f.target, "last", "see #1", "2998-01-01", "")
        .await
        .unwrap();

    let html = view(&f, "view=milestones", None).await;
    assert!(html.contains("see #1"), "{html}");
}

#[tokio::test]
async fn the_milestones_page_shows_counts_derived_from_the_issues() {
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
    let (stored, etag) = gitquarry_tracker::storage::milestones::get_milestone(
        f.tracker.backend.as_ref(),
        &f.tracker.cipher,
        &f.target.uid,
        milestone.number,
    )
    .await
    .unwrap();
    let mut stored = stored.unwrap();
    stored.open_issues = 9;
    let _ = gitquarry_tracker::storage::milestones::put_milestone(
        f.tracker.backend.as_ref(),
        &f.tracker.cipher,
        &f.target.uid,
        &stored,
        etag.as_deref(),
    )
    .await
    .unwrap();

    let html = view(&f, "view=milestones", None).await;
    assert!(html.contains("1 open task · 0 closed"), "{html}");
    let healed = gitquarry_tracker::domain::milestone::get(&f.tracker, &f.target, milestone.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(healed.open_issues, 1);
}

#[tokio::test]
async fn issue_edit_form_still_offers_the_closed_milestone_the_issue_holds() {
    let f = tracker_fixture(&[]).await;
    let held = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v1.0", "", "", "")
        .await
        .unwrap();
    let other = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v0.9", "", "", "")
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
            milestone: Some(held.number),
            fields: Default::default(),
        },
        Locale::En,
    )
    .await
    .unwrap();
    for number in [held.number, other.number] {
        let _ = gitquarry_tracker::domain::milestone::close(&f.tracker, &f.target, number, Locale::En)
            .await
            .unwrap();
    }
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "carol").await;

    let html = view(
        &f,
        &format!("view=issue&number={}", issue.number),
        Some(&session.cookie),
    )
    .await;
    assert!(html.contains(&format!(r#"value="{}" selected"#, held.number)), "{html}");
    assert!(
        !html.contains(&format!(r#"<option value="{}""#, other.number)),
        "{html}"
    );
}

/// Gives a stored issue or milestone a status no version writes: it still
/// decrypts, but can't be parsed.
async fn damage(f: &TrackerFixture, kind: &str, number: u64) {
    let collection = s3db::Collection::new_owned(format!("repos/{}/{kind}", f.repo.uid));
    let (backend, name) = (f.ctx.backend(), number.to_string());
    let (record, etag) = collection
        .get::<serde_json::Value>(backend.as_ref(), &f.ctx.cipher, &name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record["status"] = "Archived".into();
    let _ = collection
        .put(backend.as_ref(), &f.ctx.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();
}

/// `v1.0` is milestone 1 and holds issue 1, `v2.0` is milestone 2 and holds
/// issue 2.
async fn two_milestones_with_an_issue_each(f: &TrackerFixture) {
    for (title, bug) in [("v1.0", "first bug"), ("v2.0", "second bug")] {
        let milestone = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, title, "", "", "")
            .await
            .unwrap();
        let issue = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, bug, "b", "alice")
            .await
            .unwrap();
        let edit = gitquarry_tracker::domain::issue::IssueEdit {
            actor: "alice",
            title: bug,
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: Some(milestone.number),
            fields: Default::default(),
        };
        let _ = gitquarry_tracker::domain::issue::edit(
            &f.tracker,
            &f.target,
            &Viewer::public(),
            issue.number,
            edit,
            Locale::En,
        )
        .await
        .unwrap();
    }
}

const MILESTONES_MISSING: [(&str, &str); 2] = [
    ("locale=en", "a milestone is missing from this page: 1 can't be read"),
    ("locale=es", "falta un milestone en esta página: 1 no se puede leer"),
];
const ISSUES_MISSING: [(&str, &str); 2] = [
    ("locale=en", "a task is missing from this page: 1 can't be read"),
    ("locale=es", "falta una tarea en esta página: 1 no se puede leer"),
];

/// One damaged milestone took down its own list and every page that names
/// milestones (#918).
#[tokio::test]
async fn pages_show_the_other_milestones_and_warn_of_a_damaged_one() {
    let f = tracker_fixture(&[]).await;
    two_milestones_with_an_issue_each(&f).await;
    let whole = view(&f, "view=milestones", None).await;
    assert!(
        !whole.contains("milestones are missing") && !whole.contains("a milestone is missing"),
        "{whole}"
    );
    damage(&f, "milestones", 2).await;

    for (cookie, warning) in MILESTONES_MISSING {
        let html = view(&f, "view=milestones", Some(cookie)).await;
        assert!(html.contains("v1.0") && !html.contains("v2.0"), "{html}");
        for query in ["view=milestones", "view=issues", "view=board"] {
            let html = view(&f, query, Some(cookie)).await;
            assert!(html.contains(warning), "{query} {cookie}: {html}");
        }
    }

    // Its own page says neither that it is fine nor that it doesn't exist.
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let own = Session::get_as(&app, "/team/proj?view=milestone&number=2", None).await;
    assert!(own.status.is_server_error(), "{} {}", own.status, own.body);
    let missing = Session::get_as(&app, "/team/proj?view=milestone&number=9", None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pages_show_the_other_issues_and_warn_of_a_damaged_one() {
    // On a repo of its own: tracker would go on answering from the listing
    // this view leaves in memory, blind to what `damage` writes around it.
    let undamaged = tracker_fixture(&[]).await;
    two_milestones_with_an_issue_each(&undamaged).await;
    let whole = view(&undamaged, "view=issues", None).await;
    assert!(whole.contains("second bug"), "{whole}");
    assert!(
        !whole.contains("tasks are missing") && !whole.contains("a task is missing"),
        "{whole}"
    );

    let f = tracker_fixture(&[]).await;
    two_milestones_with_an_issue_each(&f).await;
    damage(&f, "issues", 2).await;

    let (_, developer) = developer_session(&f).await;
    for (locale, warning) in ISSUES_MISSING {
        let cookie = format!("{}; {locale}", developer.cookie);
        for query in ["view=issues", "view=milestone&number=1"] {
            let html = view(&f, query, Some(&cookie)).await;
            assert!(html.contains("first bug") && !html.contains("second bug"), "{html}");
            assert!(html.contains(warning), "{query} {locale}: {html}");
            // It may be confidential, so only who sees every issue is told.
            let html = view(&f, query, Some(locale)).await;
            assert!(html.contains("first bug") && !html.contains(warning), "{html}");
        }
    }
}

/// The edit form posts whatever its picker holds, so a milestone it can't
/// list has to stay selected or saving would take the issue off it.
#[tokio::test]
async fn editing_an_issue_on_a_damaged_milestone_does_not_take_it_off() {
    let f = tracker_fixture(&[]).await;
    two_milestones_with_an_issue_each(&f).await;
    damage(&f, "milestones", 2).await;
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "carol").await;

    let html = view(&f, "view=issue&number=2", Some(&session.cookie)).await;
    assert!(html.contains(r##"<option value="2" selected>#2</option>"##), "{html}");
    let html = view(&f, "view=issue&number=1", Some(&session.cookie)).await;
    assert!(!html.contains(r##"<option value="2""##), "{html}");
}

/// The value the milestone picker of merge request `number` posts, and
/// whether it offers milestone 1.
async fn picked_milestone(app: &axum::Router, session: &Session, number: u64) -> (String, bool) {
    let page = session
        .get(app, &format!("/team/proj?view=merge&number={number}"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let picker = page
        .body
        .split(r#"<select id="mr-edit-milestone" name="milestone""#)
        .nth(1)
        .unwrap();
    let picker = picker.split("</select>").next().unwrap();
    let selected = picker
        .split("<option value=\"")
        .filter_map(|option| option.split_once('"'))
        .find(|(_, rest)| rest.starts_with(" selected"))
        .map_or(String::new(), |(value, _)| value.to_string());
    (selected, picker.contains(r##"#1 v1.0"##))
}

/// The form offered open milestones only, so saving any change to a merge
/// request on a closed one took it off (#933).
#[tokio::test]
async fn editing_a_merge_request_on_a_closed_milestone_does_not_take_it_off() {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    let mut numbers = Vec::new();
    for branch in ["held", "free"] {
        gitquarry_test_support::git(f.work.path(), &["checkout", "--quiet", "-B", branch, "main"]).await;
        f.work.commit(&[(branch, "b\n")], branch).await;
        f.work.push(&f.repo, &format!("refs/heads/{branch}")).await;
        let new = merge_request::NewMergeRequest {
            source_repo: &f.repo.uid,
            source_branch: branch,
            target_branch: "main",
            title: branch,
            description: "",
            author: "alice",
        };
        let mr = merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
        numbers.push(mr.number);
    }
    let (held, free) = (numbers[0], numbers[1]);
    milestone::create(&f.tracker, &f.target, "v1.0", "", "", "")
        .await
        .unwrap();
    let edit = merge_request::MrMetadataEdit {
        title: "held",
        description: "",
        labels_csv: "",
        assignees_csv: "",
        reviewers_csv: "",
        milestone: Some(1),
    };
    let _ = merge_request::edit_metadata(&f.ctx, &f.repo, held, edit, "alice", Locale::En)
        .await
        .unwrap();
    let _ = milestone::close(&f.tracker, &f.target, 1, Locale::En).await.unwrap();
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "carol").await;

    let (posted, _) = picked_milestone(&app, &session, held).await;
    let (uid, number) = (f.repo.uid.to_string(), held.to_string());
    let fields = [
        ("repo_uid", uid.as_str()),
        ("number", &number),
        ("title", "renamed"),
        ("milestone", &posted),
    ];
    let page = session.post(&app, "/_merges/edit_metadata/team/proj", &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let stored = merge_request::get(&f.ctx, &f.repo, held).await.unwrap().unwrap();
    assert_eq!((stored.title.as_str(), stored.milestone), ("renamed", Some(1)));

    // Closed, it isn't offered to a merge request that isn't on it.
    let offered = picked_milestone(&app, &session, free).await;
    assert_eq!(offered, (String::new(), false));
}

/// Browsers submit a textarea's line breaks as CRLF, which was stored as
/// sent (#1077).
#[tokio::test]
async fn milestone_forms_store_line_breaks_as_lf() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = developer_session(&f).await;
    let post = async |path: &str, fields: &[(&str, &str)]| {
        let mut fields = fields.to_vec();
        fields.push(("repo", "team/proj"));
        let page = carol.post(&app, path, &fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{path}: {}", page.body);
    };
    let description = async || {
        milestone::get(&f.tracker, &f.target, 1)
            .await
            .unwrap()
            .unwrap()
            .description
    };

    post("/_milestones", &[("title", "v1"), ("description", "a\r\nb")]).await;
    assert_eq!(description().await, "a\nb");

    post(
        "/_milestones/edit",
        &[("number", "1"), ("title", "v1"), ("description", "c\r\nd")],
    )
    .await;
    assert_eq!(description().await, "c\nd");
}

/// The HTML parser drops a newline right after `<textarea>`, so a description
/// that starts with one lost it on the next save (#1077).
#[tokio::test]
async fn the_milestone_edit_form_keeps_a_leading_newline_of_the_description() {
    let f = tracker_fixture(&[]).await;
    milestone::create(&f.tracker, &f.target, "v1", "\nfirst", "", "")
        .await
        .unwrap();
    let (_app, carol) = developer_session(&f).await;

    let html = view(&f, "view=milestones", Some(&carol.cookie)).await;

    assert!(html.contains(">\n\nfirst</textarea>"), "{html}");
}

/// As in a thread: a few KiB of table Markdown make megabytes of HTML, and
/// this page renders every description at once.
#[tokio::test]
async fn milestone_descriptions_cannot_grow_the_page_without_bound() {
    let f = tracker_fixture(&[]).await;
    let bomb = format!("{}\n{}\n{}", "|a".repeat(500), "|-".repeat(500), "|b\n".repeat(500));
    for n in 0..12 {
        milestone::create(&f.tracker, &f.target, &format!("v{n}"), &bomb, "", "")
            .await
            .unwrap();
    }

    let html = view(&f, "view=milestones", None).await;

    assert!(html.len() < 16 * 1024 * 1024, "{} bytes", html.len());
    assert!(html.contains("<td>b</td>"), "no table at all");
    assert!(html.contains("<pre>|a|a"), "nothing left as source");
}
