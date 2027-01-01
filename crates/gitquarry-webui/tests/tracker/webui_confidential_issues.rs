#![cfg(feature = "tracker")]
//! A confidential issue on the web UI, for whoever may not see it: the pages
//! are those of a repo that never had it, and the forms answer as for a number
//! that was never filed.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::auth::access::get_user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest};
use gitquarry_core::domain::repo;
use gitquarry_core::migrations::{CONFIDENTIAL_READER_FLOOR, raise_reader_floor};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, account, git, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::storage::issue_events::{IssueEvent, IssueEventKind, add_issue_event};
use gitquarry_tracker::storage::issue_links::{self, IssueLink, MergeLink};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, list_issue_comments, put_issue};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;
use std::sync::Arc;
use std::time::Duration;

pub(crate) const CANARY: &str = "zanahoria";
pub(crate) const HIDDEN: u64 = 2;
/// Of the same length, so nothing but the number tells their answers apart.
const MISSING: u64 = 9;
const PASSED_BY: [(&str, Option<Permission>); 2] = [("mallory", None), ("bob", Some(Permission::Reporter))];

pub(crate) struct Fixture {
    pub(crate) f: TrackerFixture,
    pub(crate) app: Router,
    /// Of the hidden issue, empty in a repo without it.
    comment: String,
}

async fn put(f: &TrackerFixture, issue: &IssueMeta) {
    let put = put_issue(f.tracker.backend.as_ref(), &f.tracker.cipher, &f.repo.uid, issue, None).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

/// Issues 1 and 3 of `team/proj` and, if `hidden`, a confidential one that
/// `ana` may see. `carol` is a developer, and [`PASSED_BY`] may not see it.
pub(crate) async fn fixture(hidden: bool) -> Fixture {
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
pub(crate) fn comparable(page: &Page, session: Option<&Session>, uid: &Uid) -> String {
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
            format!("/team/proj?view=issue&number={HIDDEN}&confidential=0"),
            format!("/team/proj?view=new_issue&parent={HIDDEN}"),
            "/team/proj?view=issue&number=1&confidential=1".to_string(),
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
        ["#", "%23", "=", "=\""]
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
    let question = "00000000000000000000000000000001-0000abcd";
    let forms: [(&str, &[(&str, &str)]); 23] = [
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
        ("/_issues/confidential", &[("enabled", "0")]),
        ("/_issues/confidential", &[("enabled", "1")]),
        ("/_issues/comment", &[("body", "x")]),
        ("/_issues/comment", &[("body", "")]),
        ("/_issues/questions/ask", &[("to", "carol"), ("body", "x")]),
        ("/_issues/questions/answer", &[("question_id", question), ("body", "x")]),
        ("/_issues/questions/withdraw", &[("question_id", question)]),
        (
            "/_issues/questions/reassign",
            &[("question_id", question), ("to", "carol")],
        ),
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

/// Merge request !1, which closes #3, and #1 blocking #3; if `hidden`, both
/// issues and the merge request linked to [`HIDDEN`] in every way besides, on
/// both sides.
async fn linked_fixture(hidden: bool) -> Fixture {
    let r = fixture(hidden).await;
    let f = &r.f;
    git(f.work.path(), &["checkout", "--quiet", "-b", "feature"]).await;
    f.work.commit(&[("a.txt", "a\nb\n")], "add b").await;
    f.work.push(&f.repo, "refs/heads/main").await;
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add b",
        description: "closes #3",
        author: "carol",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
    // It tells the tracker which issues the text names in the background.
    let told = async {
        while f.ctx.shutdown.in_flight().tasks > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), told).await.unwrap();
    let relink = async |number: u64, change: &dyn Fn(&mut IssueMeta)| {
        let backend = f.tracker.backend.as_ref();
        let (issue, etag) = get_issue_unfiltered(backend, &f.tracker.cipher, &f.repo.uid, number)
            .await
            .unwrap();
        let mut issue = issue.unwrap();
        change(&mut issue);
        let put = put_issue(backend, &f.tracker.cipher, &f.repo.uid, &issue, etag.as_deref()).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    };
    relink(1, &|issue| {
        issue.author = "mallory".to_string();
        issue.blocks = vec![3];
    })
    .await;
    relink(3, &|issue| {
        issue.author = "mallory".to_string();
        issue.blocked_by = vec![1];
    })
    .await;
    if hidden {
        relink(1, &|issue| {
            issue.parent = Some(HIDDEN);
            issue.blocks = vec![HIDDEN, 3];
        })
        .await;
        relink(HIDDEN, &|issue| {
            issue.parent = Some(3);
            issue.blocked_by = vec![1];
            issue.body = format!("{CANARY}, see #1 and !1");
        })
        .await;
        let (backend, cipher, uid) = (f.tracker.backend.as_ref(), &f.tracker.cipher, &f.repo.uid);
        let (actor, created_at) = ("carol".to_string(), "2026-01-01T00:00:00Z".to_string());
        let link = IssueLink {
            actor: actor.clone(),
            created_at: created_at.clone(),
        };
        let related = issue_links::add_related(backend, cipher, uid, 1, HIDDEN, &link).await;
        assert!(related.unwrap());
        let link = MergeLink {
            actor: actor.clone(),
            created_at: created_at.clone(),
            closes: true,
        };
        let linked = issue_links::set_merge_link(backend, cipher, uid, (1, HIDDEN), &link).await;
        assert!(linked.unwrap());
        let event = IssueEvent {
            actor: Some(actor),
            created_at,
            kind: IssueEventKind::BlocksAdded { issue: HIDDEN },
        };
        add_issue_event(backend, cipher, uid, 1, &event).await.unwrap();
    }
    r
}

/// `html` without the times the merge request was made at, how long ago anything
/// was, its commits and the ids of events.
fn undated(html: &str) -> String {
    // The two repos are made one after the other, so a minute can turn between them.
    let html: String = html
        .split_inclusive("</time>")
        .map(|part| {
            let text = part.strip_suffix("</time>").and_then(|before| {
                let at = before.rfind("<time ")?;
                Some(at + before[at..].find('>')? + 1)
            });
            match text {
                Some(text) => format!("{}_</time>", &part[..text]),
                None => part.to_string(),
            }
        })
        .collect();
    let mut out = String::with_capacity(html.len());
    let mut word = String::new();
    for c in html.chars().chain([' ']) {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | ':') {
            word.push(c);
            continue;
        }
        let hex = word.len() >= 7 && word.chars().all(|c| c.is_ascii_hexdigit());
        let date = word.starts_with("202") && word.contains(':');
        let event = word.starts_with("issue-event-0");
        out.push_str(if hex || date || event { "_" } else { &word });
        word.clear();
        out.push(c);
    }
    out
}

#[tokio::test]
async fn pages_of_what_is_linked_to_it_are_those_of_a_repo_without_it() {
    let (with, without) = (linked_fixture(true).await, linked_fixture(false).await);
    for name in [None, Some("mallory"), Some("bob")] {
        let (mut ours, mut theirs) = (None, None);
        if let Some(name) = name {
            ours = Some(Session::login(&with.app, name).await);
            theirs = Some(Session::login(&without.app, name).await);
        }
        for path in [
            "/team/proj?view=issue&number=1",
            "/team/proj?view=issue&number=1&edit=1",
            "/team/proj?view=issue&number=3",
            "/team/proj?view=merge&number=1",
        ] {
            let cookie = |session: &Option<Session>| session.as_ref().map(|s| s.cookie.clone());
            let shown = Session::get_as(&with.app, path, cookie(&ours).as_deref()).await;
            let plain = Session::get_as(&without.app, path, cookie(&theirs).as_deref()).await;
            assert_eq!(shown.status, plain.status, "{path} for {name:?}");
            assert_eq!(
                undated(&comparable(&shown, ours.as_ref(), &with.f.repo.uid)),
                undated(&comparable(&plain, theirs.as_ref(), &without.f.repo.uid)),
                "{path} for {name:?}"
            );
            assert!(!shown.body.contains(CANARY), "{path} for {name:?}: {}", shown.body);
        }
    }
    let carol = Session::login(&with.app, "carol").await;
    for number in ["view=issue&number=1", "view=issue&number=3", "view=merge&number=1"] {
        let page = carol.get(&with.app, &format!("/team/proj?{number}")).await;
        assert!(page.body.contains(CANARY), "{number}: {}", page.body);
    }
}

#[tokio::test]
async fn forms_that_name_it_answer_as_for_a_number_that_was_never_filed() {
    let r = linked_fixture(true).await;
    let uid = r.f.repo.uid.as_str();
    let session = Session::login(&r.app, "mallory").await;
    let mr_session = Session::login(&r.app, "carol").await;
    assert_ne!(session.cookie, mr_session.cookie);
    // `N` is the number.
    let forms: [(&str, &[(&str, &str)]); 11] = [
        ("/_issues", &[("title", "x"), ("body", ""), ("parent", "N")]),
        ("/_issues/subtasks/add", &[("number", "1"), ("child", "N")]),
        (
            "/_issues/relations/add",
            &[("number", "1"), ("kind", "parent"), ("other", "N")],
        ),
        (
            "/_issues/relations/add",
            &[("number", "1"), ("kind", "blocks"), ("other", "N")],
        ),
        (
            "/_issues/relations/add",
            &[("number", "1"), ("kind", "blocked_by"), ("other", "N")],
        ),
        (
            "/_issues/relations/add",
            &[("number", "1"), ("kind", "related"), ("other", "N")],
        ),
        (
            "/_issues/relations/remove",
            &[("number", "1"), ("kind", "parent"), ("other", "N")],
        ),
        (
            "/_issues/relations/remove",
            &[("number", "1"), ("kind", "blocks"), ("other", "N")],
        ),
        (
            "/_issues/relations/remove",
            &[("number", "1"), ("kind", "related"), ("other", "N")],
        ),
        ("/_merges/issues/team/proj", &[("number", "1"), ("link", "#N")]),
        ("/_merges/issues/team/proj", &[("number", "1"), ("unlink", "N")]),
    ];
    // Reads the repo and wrote the merge request, so its form is hers to send.
    let _ = repo::set_permission(&r.f.ctx, &r.f.repo.uid, "carol", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    for (route, fields) in forms {
        let session = if route.starts_with("/_merges") {
            &mr_session
        } else {
            &session
        };
        let send = async |number: u64| {
            let number = number.to_string();
            let mut all = vec![
                ("repo".to_string(), "team/proj".to_string()),
                ("repo_uid".to_string(), uid.to_string()),
            ];
            all.extend(
                fields
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.replace('N', &number))),
            );
            let all: Vec<(&str, &str)> = all
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            session.post(&r.app, route, &all).await
        };
        let (hidden, missing) = (send(HIDDEN).await, send(MISSING).await);
        assert_ne!(
            hidden.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{route}: {}",
            hidden.body
        );
        assert_eq!(answered(&hidden), answered(&missing), "{route} {fields:?}");
        assert!(!hidden.body.contains(CANARY), "{route}: {}", hidden.body);
    }
    let (backend, cipher) = (r.f.tracker.backend.as_ref(), &r.f.tracker.cipher);
    let (issue, _) = get_issue_unfiltered(backend, cipher, &r.f.repo.uid, 1).await.unwrap();
    let issue = issue.unwrap();
    assert_eq!((issue.parent, issue.blocks), (Some(HIDDEN), vec![HIDDEN, 3]));
    let related = issue_links::list_related(backend, &r.f.repo.uid).await.unwrap();
    assert_eq!(related, [(1, HIDDEN)]);
    let linked = issue_links::list_merge_links(backend, &r.f.repo.uid).await.unwrap();
    assert_eq!(linked, [(1, HIDDEN)]);
}

#[tokio::test]
async fn a_form_saved_on_a_linked_issue_keeps_what_it_did_not_show() {
    let r = linked_fixture(true).await;
    let session = Session::login(&r.app, "mallory").await;
    for (route, fields) in [
        ("/_issues/edit", &[("title", "renamed"), ("body", "x")][..]),
        ("/_issues/relations/remove", &[("kind", "blocks"), ("other", "3")][..]),
    ] {
        let mut all = vec![("repo", "team/proj"), ("number", "1")];
        all.extend_from_slice(fields);
        let page = session.post(&r.app, route, &all).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{route}: {}", page.body);
    }
    let (backend, cipher) = (r.f.tracker.backend.as_ref(), &r.f.tracker.cipher);
    let (issue, _) = get_issue_unfiltered(backend, cipher, &r.f.repo.uid, 1).await.unwrap();
    let issue = issue.unwrap();
    assert_eq!(issue.title, "renamed");
    assert_eq!(issue.parent, Some(HIDDEN));
    assert!(issue.blocks.contains(&HIDDEN), "{:?}", issue.blocks);
}

#[tokio::test]
async fn whoever_may_see_it_finds_it_marked_wherever_it_is_named() {
    let r = linked_fixture(true).await;
    let carol = Session::login(&r.app, "carol").await;
    let hint = gitquarry_i18n::web::repo::issues::confidential_hint(Locale::En);
    let badge = format!(r#" <span class="badge warn" title="{hint}">"#);
    let named = format!("{CANARY} title</a>");
    // Where each page names it, by the markup that opens the place.
    for (path, places) in [
        ("view=issues", &[r#"id="issue-pinned""#][..]),
        (
            "view=issue&number=1",
            &[r#"class="breadcrumb""#, r#"class="relations""#, r#"id="mentioned-in""#],
        ),
        ("view=issue&number=3", &[r#"id="issue-subtasks""#]),
        ("view=merge&number=1", &[r#"id="mentioned-in""#, r#"id="mr-issues""#]),
    ] {
        let page = carol.get(&r.app, &format!("/team/proj?{path}")).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        for place in places {
            let (_, after) = page.body.split_once(place).unwrap_or_else(|| panic!("{path} {place}"));
            let (_, after) = after.split_once(&named).unwrap_or_else(|| panic!("{path} {place}"));
            assert!(after.starts_with(&badge), "{path} {place}: {}", page.body);
        }
        for after in page.body.split(&named).skip(1) {
            assert!(after.starts_with(&badge), "{path}: {}", page.body);
        }
        assert!(
            !page.body.contains(&format!("Issue 3</a>{badge}")),
            "{path}: {}",
            page.body
        );
    }
    let page = carol.get(&r.app, "/team/proj?view=merge&number=1").await;
    let (_, closing) = page.body.split_once(r#"id="mr-will-close""#).unwrap();
    assert!(closing.contains(&format!("#{HIDDEN}</a>{badge}")), "{}", page.body);
}
