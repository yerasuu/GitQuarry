#![cfg(feature = "tracker")]
//! Asking, answering, withdrawing and passing on a question from the issue page,
//! and where the open ones show, with plain forms and links alone.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::questions as t;
use gitquarry_test_support::{Page, Session, TrackerFixture, blank_board, tracker_fixture};
use gitquarry_tracker::domain::{board, issue};
use std::sync::Arc;

const SCRIPT: &str = "<script>alert('zanahoria')</script>";

/// `team/proj`, public, with issue 1 filed by `rita`, a reporter like `bob`;
/// `dev` is a developer and `eve` has no role.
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
    configure(&f, |config| config.visibility = Visibility::Public).await;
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
    Setup {
        f,
        app,
        dev,
        rita,
        bob,
        eve,
    }
}

async fn configure(f: &TrackerFixture, change: impl FnOnce(&mut gitquarry_core::storage::entities::RepoConfig)) {
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    change(&mut config);
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
}

impl Setup {
    async fn get(&self, session: &Session, query: &str) -> Page {
        let page = session.get(&self.app, &format!("/team/proj?{query}")).await;
        assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
        page
    }

    async fn page(&self, session: &Session) -> String {
        self.get(session, "view=issue&number=1").await.body
    }

    async fn post(&self, session: &Session, action: &str, fields: &[(&str, &str)]) -> Page {
        let mut all = vec![("repo", "team/proj"), ("number", "1")];
        all.extend_from_slice(fields);
        let route = format!("/_issues/questions/{action}");
        session.post(&self.app, &route, &all).await
    }

    /// Asks `to` as `session` and returns the new question's id.
    async fn ask(&self, session: &Session, to: &str, body: &str) -> String {
        let page = self.post(session, "ask", &[("to", to), ("body", body)]).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        page.location().rsplit_once("#question-").unwrap().1.to_string()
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

    async fn audited(&self, action: &str) -> Vec<(String, Option<String>)> {
        let entries = audit::list_recent(&self.f.ctx.backend(), &self.f.ctx.cipher)
            .await
            .unwrap();
        entries
            .into_iter()
            .filter(|entry| entry.action == action)
            .map(|entry| (entry.target, entry.detail))
            .collect()
    }
}

/// Whether `page` offers to act on question `id` through `action`.
fn offers(page: &str, action: &str, id: &str) -> bool {
    page.split(&format!(r#"action="/_issues/questions/{action}""#))
        .skip(1)
        .any(|form| form.split("</form>").next().unwrap().contains(id))
}

fn asks(page: &str) -> bool {
    page.contains(r#"action="/_issues/questions/ask""#)
}

#[tokio::test]
async fn a_question_is_asked_answered_and_read_in_the_thread() {
    let s = setup().await;
    assert!(asks(&s.page(&s.rita).await), "the author may ask");
    assert!(asks(&s.page(&s.dev).await), "a developer may ask");
    assert!(!asks(&s.page(&s.bob).await), "bob takes no part");
    assert!(!asks(&s.page(&s.eve).await));

    let id = s.ask(&s.rita, "bob", SCRIPT).await;
    let bobs = s.page(&s.bob).await;
    assert!(bobs.contains(r#"id="issue-questions""#), "{bobs}");
    assert!(bobs.find(r#"id="issue-questions""#) < bobs.find(r#"id="issue-activity""#));
    assert!(bobs.contains("&lt;script&gt;alert"), "{bobs}");
    assert!(!bobs.contains(SCRIPT), "{bobs}");
    assert!(offers(&bobs, "answer", &id));
    assert!(!offers(&bobs, "withdraw", &id) && !offers(&bobs, "reassign", &id));
    let ritas = s.page(&s.rita).await;
    assert!(offers(&ritas, "withdraw", &id));
    assert!(!offers(&ritas, "answer", &id) && !offers(&ritas, "reassign", &id));
    let devs = s.page(&s.dev).await;
    assert!(offers(&devs, "withdraw", &id) && offers(&devs, "reassign", &id));
    assert!(!offers(&devs, "answer", &id));

    let refused = s.post(&s.dev, "answer", &[("question_id", &id), ("body", "me")]).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let answered = s
        .post(
            &s.bob,
            "answer",
            &[("question_id", &id), ("body", "line one\r\n<b>two</b>")],
        )
        .await;
    assert_eq!(answered.status, StatusCode::SEE_OTHER, "{}", answered.body);
    let page = s.page(&s.eve).await;
    assert!(!page.contains(r#"id="issue-questions""#), "{page}");
    let thread = page.split(r#"id="issue-activity""#).nth(1).unwrap();
    assert!(thread.contains(&format!(r#"id="question-{id}""#)), "{thread}");
    assert!(thread.contains("line one\n&lt;b&gt;two&lt;/b&gt;"), "{thread}");
    assert!(thread.contains("&lt;script&gt;"), "{thread}");

    let target = "team/proj#1".to_string();
    assert_eq!(
        s.audited("issue.question.ask").await,
        [(target.clone(), Some(format!("question {id} to bob")))]
    );
    assert_eq!(
        s.audited("issue.question.answer").await,
        [(target, Some(format!("question {id}")))]
    );
}

#[tokio::test]
async fn whoever_is_assigned_may_ask() {
    let s = setup().await;
    let assign = [
        ("repo", "team/proj"),
        ("number", "1"),
        ("field", "assignees"),
        ("assignees", "bob"),
    ];
    let assigned = s.dev.post(&s.app, "/_issues/field", &assign).await;
    assert_eq!(assigned.status, StatusCode::SEE_OTHER, "{}", assigned.body);
    assert!(asks(&s.page(&s.bob).await));
    s.ask(&s.bob, "rita", "mine to ask?").await;
}

#[tokio::test]
async fn a_question_is_passed_on_and_withdrawn() {
    let s = setup().await;
    let id = s.ask(&s.dev, "bob", "which one?").await;
    let pass = [("question_id", id.as_str()), ("to", "rita")];
    let refused = s.post(&s.rita, "reassign", &pass).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let passed = s.post(&s.dev, "reassign", &pass).await;
    assert_eq!(passed.status, StatusCode::SEE_OTHER, "{}", passed.body);
    assert!(offers(&s.page(&s.rita).await, "answer", &id));
    assert!(!offers(&s.page(&s.bob).await, "answer", &id));
    assert_eq!(s.audited("issue.question.reassign").await.len(), 1);

    let refused = s.post(&s.bob, "withdraw", &[("question_id", &id)]).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let withdrawn = s.post(&s.dev, "withdraw", &[("question_id", &id)]).await;
    assert_eq!(withdrawn.status, StatusCode::SEE_OTHER, "{}", withdrawn.body);
    let page = s.page(&s.rita).await;
    assert!(page.contains(&t::withdrew(Locale::En)), "{page}");
    assert!(!offers(&page, "answer", &id));
    assert_eq!(s.audited("issue.question.withdraw").await.len(), 1);

    let late = s
        .post(&s.rita, "answer", &[("question_id", &id), ("body", "late")])
        .await;
    let back = s.followed(&s.rita, &late).await;
    assert!(back.contains(&t::no_longer_open(Locale::En)), "{back}");
}

#[tokio::test]
async fn what_is_wrong_with_a_form_is_said_on_the_issue() {
    let s = setup().await;
    for (to, body, told) in [
        ("eve", "hi", t::invalid_recipient(Locale::En, "eve")),
        ("nobody", "hi", t::invalid_recipient(Locale::En, "nobody")),
        ("bob", "  \r\n ", t::empty_text(Locale::En)),
    ] {
        let refused = s.post(&s.dev, "ask", &[("to", to), ("body", body)]).await;
        let page = s.followed(&s.dev, &refused).await;
        let told = told.replace('"', "&quot;");
        assert!(page.contains(&told), "{to}: {page}");
        assert!(page.contains(&format!(r#"value="{to}""#)), "{to}: {page}");
    }
    assert!(s.audited("issue.question.ask").await.is_empty());
    let refused = s
        .post(&s.dev, "answer", &[("question_id", "nonsense"), ("body", "x")])
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
}

#[tokio::test]
async fn a_locked_issue_is_for_moderators_and_an_archived_repo_for_nobody() {
    let s = setup().await;
    let id = s.ask(&s.dev, "bob", "before").await;
    let lock = [("repo", "team/proj"), ("number", "1"), ("enabled", "1")];
    let locked = s.dev.post(&s.app, "/_issues/lock", &lock).await;
    assert_eq!(locked.status, StatusCode::SEE_OTHER, "{}", locked.body);
    let bobs = s.page(&s.bob).await;
    assert!(bobs.contains("before") && !offers(&bobs, "answer", &id), "{bobs}");
    assert!(!asks(&s.page(&s.rita).await));
    assert!(asks(&s.page(&s.dev).await));
    let refused = s.post(&s.bob, "answer", &[("question_id", &id), ("body", "x")]).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let refused = s.post(&s.rita, "ask", &[("to", "bob"), ("body", "x")]).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);

    configure(&s.f, |config| config.archived = true).await;
    let devs = s.page(&s.dev).await;
    assert!(devs.contains("before"), "{devs}");
    assert!(!devs.contains("/_issues/questions/"), "{devs}");
    for (action, fields) in [
        ("ask", &[("to", "bob"), ("body", "x")][..]),
        ("answer", &[("question_id", id.as_str()), ("body", "x")][..]),
        ("withdraw", &[("question_id", id.as_str())][..]),
        ("reassign", &[("question_id", id.as_str()), ("to", "rita")][..]),
    ] {
        let refused = s.post(&s.dev, action, fields).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{action}: {}", refused.body);
    }
}

#[tokio::test]
async fn whoever_moderates_is_told_that_the_person_asked_lost_access() {
    let s = setup().await;
    configure(&s.f, |config| config.visibility = Visibility::Private).await;
    s.ask(&s.dev, "bob", "still there?").await;
    let badge = t::no_access_badge(Locale::En);
    assert!(!s.page(&s.dev).await.contains(&badge));
    let _ = user::set_repo_perm(&s.f.ctx, "bob", "team/proj", None, Locale::En)
        .await
        .unwrap();
    assert!(s.page(&s.dev).await.contains(&badge));
    assert!(!s.page(&s.rita).await.contains(&badge));
}

#[tokio::test]
async fn open_questions_mark_the_list_and_the_board_and_filter_the_list() {
    let s = setup().await;
    blank_board(&s.f.ctx, &s.f.target.uid).await;
    let _ = board::add_column(&s.f.tracker, &s.f.target, "Backlog").await.unwrap();
    issue::create(&s.f.tracker, &s.f.target, "Quiet", "", "rita")
        .await
        .unwrap();
    let card = [
        ("repo", "team/proj"),
        ("column", "0"),
        ("column_name", "Backlog"),
        ("kind", "issue"),
        ("value", "1"),
    ];
    let placed = s.dev.post(&s.app, "/_board/add_card", &card).await;
    assert_eq!(placed.status, StatusCode::SEE_OTHER, "{}", placed.body);

    let mine = t::for_you_badge(Locale::En);
    let pending = t::pending_badge(Locale::En, 1);
    let quiet = s.get(&s.bob, "view=issues").await.body;
    assert!(!quiet.contains(&pending) && !quiet.contains(&mine), "{quiet}");
    let empty = s.get(&s.bob, "view=issues&asked=me").await.body;
    assert!(!empty.contains(">Title<") && !empty.contains(">Quiet<"), "{empty}");

    let id = s.ask(&s.dev, "bob", "which?").await;
    for view in ["view=issues", "view=board"] {
        let bobs = s.get(&s.bob, view).await.body;
        assert!(bobs.contains(&mine) && !bobs.contains(&pending), "{view}: {bobs}");
        let ritas = s.get(&s.rita, view).await.body;
        assert!(ritas.contains(&pending) && !ritas.contains(&mine), "{view}: {ritas}");
        let anonymous = Session::get_as(&s.app, &format!("/team/proj?{view}"), None).await;
        assert!(anonymous.body.contains(&pending), "{view}: {}", anonymous.body);
        assert_eq!(anonymous.headers[header::CACHE_CONTROL], "no-store", "{view}");
    }

    let filtered = s.get(&s.bob, "view=issues&asked=me").await.body;
    assert!(
        filtered.contains(">Title<") && !filtered.contains(">Quiet<"),
        "{filtered}"
    );
    assert!(filtered.contains(r#"name="asked" value="me""#), "{filtered}");
    assert!(filtered.contains(&t::filter_for_me_active(Locale::En)), "{filtered}");
    let ritas = s.get(&s.rita, "view=issues&asked=me").await.body;
    assert!(!ritas.contains(">Title<"), "{ritas}");
    let anonymous = Session::get_as(&s.app, "/team/proj?view=issues&asked=me", None).await;
    assert!(
        anonymous.body.contains(r#"id="issue-query-error""#),
        "{}",
        anonymous.body
    );
    assert!(!anonymous.body.contains(">Title<"), "{}", anonymous.body);

    let answered = s
        .post(&s.bob, "answer", &[("question_id", &id), ("body", "this")])
        .await;
    assert_eq!(answered.status, StatusCode::SEE_OTHER, "{}", answered.body);
    let after = s.get(&s.bob, "view=issues").await.body;
    assert!(!after.contains(&mine) && !after.contains(&pending), "{after}");
}
