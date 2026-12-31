#![cfg(feature = "tracker")]
//! A confidential issue on the web UI, for whoever may not see it: the pages
//! are those of a repo that never had it, and the forms answer as for a number
//! that was never filed.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::auth::access::get_user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::migrations::{CONFIDENTIAL_READER_FLOOR, raise_reader_floor};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, account, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, list_issue_comments, put_issue};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;
use std::sync::Arc;

const CANARY: &str = "zanahoria";
const HIDDEN: u64 = 2;
/// Of the same length, so nothing but the number tells their answers apart.
const MISSING: u64 = 9;
const PASSED_BY: [(&str, Option<Permission>); 2] = [("mallory", None), ("bob", Some(Permission::Reporter))];

struct Fixture {
    f: TrackerFixture,
    app: Router,
    /// Of the hidden issue, empty in a repo without it.
    comment: String,
}

async fn put(f: &TrackerFixture, issue: &IssueMeta) {
    let put = put_issue(f.tracker.backend.as_ref(), &f.tracker.cipher, &f.repo.uid, issue, None).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

/// Issues 1 and 3 of `team/proj` and, if `hidden`, a confidential one that
/// `ana` may see. `carol` is a developer, and [`PASSED_BY`] may not see it.
async fn fixture(hidden: bool) -> Fixture {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    for (name, permission) in PASSED_BY
        .into_iter()
        .chain([("ana", None), ("carol", Some(Permission::Developer))])
    {
        gitquarry_test_support::user(&f.ctx, name, false).await;
        if permission.is_some() {
            let _ = repo::set_permission(&f.ctx, &f.repo.uid, name, permission, Locale::En)
                .await
                .unwrap();
        }
    }
    let author = account(&f.ctx, &format!("{CANARY}-author"), None).await;
    let public = |number: u64| IssueMeta {
        number,
        title: format!("Issue {number}"),
        author: "alice".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        ..IssueMeta::default()
    };
    for number in [1, 3] {
        put(&f, &public(number)).await;
    }
    let mut comment = String::new();
    if hidden {
        raise_reader_floor(f.ctx.backend().as_ref(), &f.ctx.cipher, CONFIDENTIAL_READER_FLOOR)
            .await
            .unwrap();
        let (ana, _) = get_user(f.ctx.backend().as_ref(), &f.ctx.cipher, "ana").await.unwrap();
        let marked = IssueMeta {
            title: format!("{CANARY} title"),
            body: format!("{CANARY} body\n\n- [ ] task"),
            author: author.username,
            pinned: true,
            confidential: true,
            readers: vec![author.uid, ana.unwrap().uid],
            ..public(HIDDEN)
        };
        put(&f, &marked).await;
        let sees = Viewer::account(Uid::new(), true);
        let text = format!("{CANARY} comment");
        issue::add_comment(&f.tracker, &f.target, &sees, HIDDEN, "ana", &text, Locale::En)
            .await
            .unwrap();
        let thread = issue::list_readable_comments(&f.tracker, &f.target, &sees, HIDDEN)
            .await
            .unwrap()
            .unwrap();
        comment.clone_from(&thread.items[0].0);
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    Fixture { f, app, comment }
}

/// `body` without what differs between two sessions or two instances.
fn comparable(page: &Page, session: Option<&Session>, uid: &Uid) -> String {
    let body = page.body.replace(uid.as_str(), "UID");
    match session {
        Some(session) => body.replace(&session.csrf, "CSRF"),
        None => body,
    }
}

#[tokio::test]
async fn pages_are_those_of_a_repo_without_it() {
    let (with, without) = (fixture(true).await, fixture(false).await);
    for name in [None, Some("mallory"), Some("bob")] {
        let (mut ours, mut theirs) = (None, None);
        if let Some(name) = name {
            ours = Some(Session::login(&with.app, name).await);
            theirs = Some(Session::login(&without.app, name).await);
        }
        for path in [
            "/team/proj?view=issues".to_string(),
            "/team/proj?view=issues&status=all".to_string(),
            "/team/proj?view=issues&status=closed".to_string(),
            "/team/proj?view=issues&page=9".to_string(),
            format!("/team/proj?view=issues&q={CANARY}"),
            format!("/team/proj?view=issues&author={CANARY}-author"),
            format!("/team/proj?view=issue&number={HIDDEN}"),
            format!("/team/proj?view=issue&number={HIDDEN}&edit=1"),
            "/_issues/suggest?repo=team/proj&q=".to_string(),
            "/_issues/suggest?repo=team/proj&q=2".to_string(),
            format!("/_issues/suggest?repo=team/proj&q={CANARY}"),
        ] {
            let cookie = |session: &Option<Session>| session.as_ref().map(|s| s.cookie.clone());
            let shown = Session::get_as(&with.app, &path, cookie(&ours).as_deref()).await;
            let plain = Session::get_as(&without.app, &path, cookie(&theirs).as_deref()).await;
            assert_eq!(shown.status, plain.status, "{path} for {name:?}");
            assert_eq!(
                comparable(&shown, ours.as_ref(), &with.f.repo.uid),
                comparable(&plain, theirs.as_ref(), &without.f.repo.uid),
                "{path} for {name:?}"
            );
            // The page repeats what was typed into its search box.
            if !path.contains(CANARY) {
                assert!(!shown.body.contains(CANARY), "{path} for {name:?}: {}", shown.body);
            }
        }
    }
}

#[tokio::test]
async fn its_page_is_not_found_except_for_who_may_see_it() {
    let r = fixture(true).await;
    let path = format!("/team/proj?view=issue&number={HIDDEN}");
    let anonymous = Session::get_as(&r.app, &path, None).await;
    assert_eq!(anonymous.status, StatusCode::NOT_FOUND, "{}", anonymous.body);
    for (name, status) in [
        ("mallory", StatusCode::NOT_FOUND),
        ("bob", StatusCode::NOT_FOUND),
        ("ana", StatusCode::OK),
        ("carol", StatusCode::OK),
    ] {
        let session = Session::login(&r.app, name).await;
        let page = session.get(&r.app, &path).await;
        assert_eq!(page.status, status, "{name}: {}", page.body);
        let sees = status == StatusCode::OK;
        assert_eq!(page.body.contains(&format!("{CANARY} comment")), sees, "{name}");
        let list = session.get(&r.app, "/team/proj?view=issues").await;
        assert_eq!(list.body.contains(&format!("{CANARY} title")), sees, "{name}");
    }
}

/// What a form answered, with [`HIDDEN`] turned into [`MISSING`].
fn answered(page: &Page) -> (StatusCode, String, String, Vec<String>) {
    let turned = |text: &str| {
        ["#", "%23", "number="]
            .into_iter()
            .fold(text.to_string(), |text, before| {
                text.replace(&format!("{before}{HIDDEN}"), &format!("{before}{MISSING}"))
            })
    };
    let cookies = page
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|cookie| turned(cookie.to_str().unwrap()))
        .collect();
    (page.status, turned(page.location()), turned(&page.body), cookies)
}

#[tokio::test]
async fn forms_answer_as_for_a_number_that_was_never_filed() {
    let r = fixture(true).await;
    let (backend, cipher) = (&r.f.tracker.backend, &r.f.tracker.cipher);
    let stored = async || {
        let (_, etag) = get_issue_unfiltered(backend.as_ref(), cipher, &r.f.repo.uid, HIDDEN)
            .await
            .unwrap();
        let comments = list_issue_comments(backend, cipher, &r.f.repo.uid, HIDDEN)
            .await
            .unwrap();
        (etag, comments.len())
    };
    let before = stored().await;
    let comment = r.comment.as_str();
    let forms: [(&str, &[(&str, &str)]); 17] = [
        ("/_issues/edit", &[("title", "x"), ("body", "x")]),
        ("/_issues/task", &[("index", "0")]),
        ("/_issues/field", &[("field", "labels")]),
        ("/_issues/relations/add", &[("kind", "blocks"), ("other", "1")]),
        ("/_issues/relations/remove", &[("kind", "blocks"), ("other", "1")]),
        ("/_issues/relations/add", &[("kind", "related"), ("other", "1")]),
        ("/_issues/subtasks", &[("title", "x")]),
        ("/_issues/subtasks/add", &[("child", "1")]),
        ("/_issues/close", &[]),
        ("/_issues/reopen", &[]),
        ("/_issues/transition", &[("state", "closed")]),
        ("/_issues/lock", &[("enabled", "true")]),
        ("/_issues/pin", &[("enabled", "false")]),
        ("/_issues/comment", &[("body", "x")]),
        ("/_issues/comment", &[("body", "")]),
        ("/_issues/comment/edit", &[("comment_id", comment), ("body", "x")]),
        ("/_issues/comment/delete", &[("comment_id", comment)]),
    ];
    for (name, _) in PASSED_BY {
        let session = Session::login(&r.app, name).await;
        for (route, fields) in forms {
            let send = async |number: u64| {
                let number = number.to_string();
                let mut all = vec![("repo", "team/proj"), ("number", number.as_str())];
                all.extend_from_slice(fields);
                session.post(&r.app, route, &all).await
            };
            let (hidden, missing) = (send(HIDDEN).await, send(MISSING).await);
            assert!(!hidden.status.is_success(), "{name} {route}: {}", hidden.body);
            assert_ne!(
                hidden.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{route}: {}",
                hidden.body
            );
            assert_eq!(answered(&hidden), answered(&missing), "{name} {route} {fields:?}");
            assert!(!hidden.body.contains(CANARY), "{name} {route}: {}", hidden.body);
        }
    }
    assert_eq!(stored().await, before);
}
