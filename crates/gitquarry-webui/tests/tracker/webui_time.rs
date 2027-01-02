#![cfg(feature = "tracker")]
//! The time of an issue on its page: totals for whoever sees it, the entries for
//! those who may read them, and logging with plain forms alone.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, set_archived, tracker_fixture};
use gitquarry_tracker::domain::{issue, milestone};
use s3db::{Cas, Collection};
use std::sync::Arc;

const DAY: &str = "2026-12-30";

/// `team/proj`, public, with issue 1 filed by `rita` and assigned to `bob`, both
/// reporters; `dev` is a developer and `eve` has no role.
struct Setup {
    f: TrackerFixture,
    app: Router,
    dev: Session,
    rita: Session,
    bob: Session,
    eve: Session,
}

async fn setup() -> Setup {
    let f = tracker_fixture(&[]).await;
    for (name, permission) in [
        ("dev", Some(Permission::Developer)),
        ("rita", Some(Permission::Reporter)),
        ("bob", Some(Permission::Reporter)),
        ("eve", None),
    ] {
        gitquarry_test_support::user(&f.ctx, name, false).await;
        if permission.is_some() {
            let _ = user::set_repo_perm(&f.ctx, name, "team/proj", permission, Locale::En)
                .await
                .unwrap();
        }
    }
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.visibility = Visibility::Public;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    issue::create(&f.tracker, &f.target, "Title", "body", "rita")
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let (dev, rita, bob, eve) = (
        Session::login(&app, "dev").await,
        Session::login(&app, "rita").await,
        Session::login(&app, "bob").await,
        Session::login(&app, "eve").await,
    );
    let s = Setup {
        f,
        app,
        dev,
        rita,
        bob,
        eve,
    };
    let assigned = s
        .post(&s.dev, "field", &[("field", "assignees"), ("assignees", "bob")])
        .await;
    assert_eq!(assigned.status, StatusCode::SEE_OTHER, "{}", assigned.body);
    s
}

/// The time block of an issue page.
fn block(page: &str) -> &str {
    let from = page.split_once(r#"id="sidebar-time">"#).expect("no time block").1;
    from.split_once("</section>").unwrap().0
}

impl Setup {
    async fn post(&self, session: &Session, route: &str, fields: &[(&str, &str)]) -> Page {
        let mut all = vec![("repo", "team/proj"), ("number", "1")];
        all.extend_from_slice(fields);
        session.post(&self.app, &format!("/_issues/{route}"), &all).await
    }

    async fn page(&self, session: &Session) -> String {
        let page = session.get(&self.app, "/team/proj?view=issue&number=1").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        page.body
    }

    async fn anonymous(&self) -> Page {
        Session::get_as(&self.app, "/team/proj?view=issue&number=1", None).await
    }

    /// Logs as `session` and returns the new entry's id, read off its own page.
    async fn log(&self, session: &Session, duration: &str, note: &str) -> String {
        let fields = [("duration", duration), ("day", DAY), ("note", note)];
        let page = self.post(session, "time/log", &fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        let page = self.page(session).await;
        let (before, _) = block(&page).split_once(note).expect("the entry is not shown");
        let (_, id) = before.rsplit_once(r#"id="time-"#).unwrap();
        id.split_once('"').unwrap().0.to_string()
    }

    /// The page a refused post goes back to, with what it says and keeps.
    async fn followed(&self, session: &Session, refused: &Page) -> String {
        assert_eq!(refused.status, StatusCode::SEE_OTHER, "{}", refused.body);
        let mut cookie = format!("{}; {}", session.cookie, refused.cookie("gq_flash"));
        let keeps = refused
            .headers
            .get_all(header::SET_COOKIE)
            .iter()
            .any(|value| value.to_str().unwrap().starts_with("gq_kept="));
        if keeps {
            cookie = format!("{cookie}; {}", refused.cookie("gq_kept"));
        }
        let page = Session::get_as(&self.app, refused.location(), Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        page.body
    }

    async fn audited(&self, action: &str) -> Vec<Option<String>> {
        let entries = audit::list_recent(&self.f.ctx.backend(), &self.f.ctx.cipher)
            .await
            .unwrap();
        entries
            .into_iter()
            .filter(|entry| entry.action == action)
            .map(|entry| entry.detail)
            .collect()
    }
}

#[tokio::test]
async fn totals_are_for_whoever_sees_the_issue_and_entries_for_who_may_read_them() {
    let s = setup().await;
    let estimated = s
        .post(&s.dev, "field", &[("field", "time_estimate"), ("time_estimate", "2h")])
        .await;
    assert_eq!(estimated.status, StatusCode::SEE_OTHER, "{}", estimated.body);
    let mine = s.log(&s.bob, "1h30m", "bobs secret note").await;
    let theirs = s.log(&s.dev, "1,5h", "devs secret note").await;

    let anonymous = s.anonymous().await;
    assert_eq!(anonymous.status, StatusCode::OK);
    for page in [anonymous.body, s.page(&s.eve).await, s.page(&s.rita).await] {
        let shown = block(&page);
        assert!(
            shown.contains("3 h") && shown.contains("2 h") && shown.contains("1 h"),
            "{shown}"
        );
        assert!(!page.contains("secret note"), "{page}");
        assert!(!page.contains("/_issues/time/"), "{page}");
        assert!(!shown.contains("<li"), "{shown}");
    }

    let bob = s.page(&s.bob).await;
    assert!(block(&bob).contains("bobs secret note"), "{bob}");
    assert!(!bob.contains("devs secret note"), "{bob}");
    assert!(!bob.contains(&theirs), "{bob}");
    // Saving another field with the script on keeps an entry being written.
    assert!(block(&bob).contains(r#"data-keep="time-log""#), "{bob}");
    for route in ["log", "edit", "delete"] {
        assert!(
            block(&bob).contains(&format!(r#"action="/_issues/time/{route}""#)),
            "{route}"
        );
    }

    let dev = s.page(&s.dev).await;
    assert!(
        block(&dev).contains("bobs secret note") && block(&dev).contains("devs secret note"),
        "{dev}"
    );
    // Somebody else's entry is deleted by a developer, never edited.
    let row = |id: &str| {
        let from = block(&dev).split_once(&format!(r#"id="time-{id}""#)).unwrap().1;
        from.split_once("</li>").unwrap().0.to_string()
    };
    assert!(!row(&mine).contains("/_issues/time/edit"), "{dev}");
    assert!(row(&mine).contains("/_issues/time/delete"), "{dev}");
    assert!(row(&theirs).contains("/_issues/time/edit"), "{dev}");
    assert_eq!(s.audited("issue.time.log").await.len(), 2);
}

#[tokio::test]
async fn an_entry_is_edited_by_its_own_and_deleted_by_them_or_a_developer() {
    let s = setup().await;
    let mine = s.log(&s.bob, "90m", "first").await;
    let edit = [
        ("time_id", mine.as_str()),
        ("duration", "2h"),
        ("day", DAY),
        ("note", "second"),
    ];
    for (session, status) in [(&s.dev, StatusCode::FORBIDDEN), (&s.rita, StatusCode::NOT_FOUND)] {
        assert_eq!(s.post(session, "time/edit", &edit).await.status, status);
    }
    let delete = [("time_id", mine.as_str())];
    assert_eq!(
        s.post(&s.rita, "time/delete", &delete).await.status,
        StatusCode::NOT_FOUND
    );

    let edited = s.post(&s.bob, "time/edit", &edit).await;
    assert_eq!(edited.status, StatusCode::SEE_OTHER, "{}", edited.body);
    let page = s.page(&s.bob).await;
    assert!(
        block(&page).contains("second") && block(&page).contains("2 h"),
        "{page}"
    );

    let deleted = s.post(&s.dev, "time/delete", &delete).await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER, "{}", deleted.body);
    assert!(!block(&s.page(&s.bob).await).contains("second"));
    assert_eq!(s.audited("issue.time.edit").await, [Some(format!("time {mine}"))]);
    let audited = s.audited("issue.time.delete").await;
    let detail = audited[0].as_deref().unwrap();
    assert!(detail.starts_with(&format!("time {mine} of bob (")), "{detail}");
}

#[tokio::test]
async fn a_damaged_entry_is_offered_to_a_developer_alone_to_delete() {
    let s = setup().await;
    let entries = Collection::new_owned(format!("repos/{}/issue-time", s.f.repo.uid)).without_history();
    let id = format!("{:032}-0123abcd", 5);
    let name = format!("1-{id}");
    let (backend, cipher) = (s.f.tracker.backend.as_ref(), &s.f.tracker.cipher);
    let put = entries.put(backend, cipher, &name, &"not an entry", None);
    assert_eq!(put.await.unwrap(), Cas::Ok);
    s.log(&s.bob, "1h", "readable").await;

    let delete = [("time_id", id.as_str())];
    for session in [&s.bob, &s.rita, &s.eve] {
        let page = s.page(session).await;
        assert!(block(&page).contains("1 entry can't be read"), "{page}");
        assert!(!page.contains(&id), "{page}");
        let refused = s.post(session, "time/delete", &delete).await;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.body);
    }
    let page = s.page(&s.dev).await;
    assert!(
        block(&page).contains(&id) && block(&page).contains("damaged entry"),
        "{page}"
    );

    let deleted = s.post(&s.dev, "time/delete", &delete).await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER, "{}", deleted.body);
    assert!(!block(&s.page(&s.dev).await).contains("can't be read"));
    assert_eq!(
        s.audited("issue.time.delete").await,
        [Some(format!("time {id}, damaged"))]
    );
}

#[tokio::test]
async fn what_cannot_be_logged_goes_back_to_the_form_as_typed() {
    let s = setup().await;
    for (duration, day, note) in [
        ("90", DAY, "no unit"),
        ("25h", DAY, "too long"),
        ("0m", DAY, "nothing"),
        ("1h", "2999-01-01", "not yet"),
    ] {
        let fields = [("duration", duration), ("day", day), ("note", note)];
        let refused = s.post(&s.bob, "time/log", &fields).await;
        let page = s.followed(&s.bob, &refused).await;
        let shown = block(&page);
        assert!(shown.contains(&format!(r#"value="{duration}""#)), "{shown}");
        assert!(shown.contains(note) && !shown.contains("<li"), "{shown}");
    }
    // Neither assigned nor a developer, however the request was made.
    let fields = [("duration", "1h"), ("day", DAY), ("note", "")];
    assert_eq!(s.post(&s.rita, "time/log", &fields).await.status, StatusCode::FORBIDDEN);
    assert!(s.audited("issue.time.log").await.is_empty());
}

#[tokio::test]
async fn the_estimate_is_changed_by_whoever_changes_the_points() {
    let s = setup().await;
    let set = |value| [("field", "time_estimate"), ("time_estimate", value)];
    assert_eq!(s.post(&s.bob, "field", &set("1h")).await.status, StatusCode::FORBIDDEN);
    for bad in ["soon", "0m", "10001h"] {
        let page = s.post(&s.rita, "field", &set(bad)).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(
        s.post(&s.rita, "field", &set("1h30m")).await.status,
        StatusCode::SEE_OTHER
    );
    let page = s.page(&s.rita).await;
    assert!(page.contains(r#"value="1 h 30 min""#), "{page}");
    assert!(block(&page).contains("<progress"), "{page}");
    assert_eq!(s.post(&s.rita, "field", &set("")).await.status, StatusCode::SEE_OTHER);
    assert!(!block(&s.page(&s.rita).await).contains("<progress"));
}

#[tokio::test]
async fn a_hidden_issue_is_missing_and_an_archived_repo_takes_no_time() {
    let s = setup().await;
    let mine = s.log(&s.bob, "1h", "kept").await;
    let log = [("duration", "1h"), ("day", DAY), ("note", "")];
    let edit = [
        ("time_id", mine.as_str()),
        ("duration", "2h"),
        ("day", DAY),
        ("note", ""),
    ];
    let delete = [("time_id", mine.as_str())];
    let routes: [(&str, &[(&str, &str)]); 3] = [("time/log", &log), ("time/edit", &edit), ("time/delete", &delete)];

    let hidden = s.post(&s.dev, "confidential", &[("enabled", "1")]).await;
    assert_eq!(hidden.status, StatusCode::SEE_OTHER, "{}", hidden.body);
    assert_eq!(s.anonymous().await.status, StatusCode::NOT_FOUND);
    for (route, fields) in routes {
        assert_eq!(
            s.post(&s.eve, route, fields).await.status,
            StatusCode::NOT_FOUND,
            "{route}"
        );
    }

    set_archived(&s.f.ctx, &s.f.repo, true).await;
    for (route, fields) in routes {
        let refused = s.post(&s.dev, route, fields).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{route}");
        assert!(refused.body.contains("archived"), "{}", refused.body);
    }
    let page = s.page(&s.dev).await;
    assert!(block(&page).contains("kept"), "{page}");
    assert!(!page.contains("/_issues/time/"), "{page}");
}

#[tokio::test]
async fn a_milestone_adds_up_time_for_signed_in_readers_only() {
    let s = setup().await;
    milestone::create(&s.f.tracker, &s.f.target, "1.0", "", "", "")
        .await
        .unwrap();
    issue::create(&s.f.tracker, &s.f.target, "Second", "", "rita")
        .await
        .unwrap();
    for number in ["1", "2"] {
        let fields = [
            ("repo", "team/proj"),
            ("number", number),
            ("field", "milestone"),
            ("milestone", "1"),
        ];
        let moved = s.dev.post(&s.app, "/_issues/field", &fields).await;
        assert_eq!(moved.status, StatusCode::SEE_OTHER, "{}", moved.body);
    }
    let view = "/team/proj?view=milestone&number=1";
    let shown = |page: &str| {
        let from = page.split_once(r#"id="milestone-time">"#)?.1;
        Some(from.split_once("</p>").unwrap().0.to_string())
    };
    // Nothing to add up yet.
    assert_eq!(shown(&s.dev.get(&s.app, view).await.body), None);

    let estimate = [("field", "time_estimate"), ("time_estimate", "2h")];
    assert_eq!(s.post(&s.dev, "field", &estimate).await.status, StatusCode::SEE_OTHER);
    s.log(&s.bob, "90m", "work").await;
    let total = shown(&s.eve.get(&s.app, view).await.body).expect("no totals");
    assert!(total.contains("1 h 30 min") && total.contains("2 h"), "{total}");
    // The second issue has none.
    assert!(total.contains("1 task has no time estimate"), "{total}");

    let anonymous = Session::get_as(&s.app, view, None).await;
    assert_eq!(anonymous.status, StatusCode::OK, "{}", anonymous.body);
    assert_eq!(shown(&anonymous.body), None);

    // A confidential issue leaves the sum of whoever doesn't see it, with no notice.
    let hidden = s.post(&s.dev, "confidential", &[("enabled", "1")]).await;
    assert_eq!(hidden.status, StatusCode::SEE_OTHER, "{}", hidden.body);
    assert_eq!(shown(&s.eve.get(&s.app, view).await.body), None);
    assert!(shown(&s.dev.get(&s.app, view).await.body).is_some());
}
