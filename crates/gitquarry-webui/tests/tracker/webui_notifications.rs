#![cfg(feature = "tracker")]
//! `/_notifications`, the count of it in the header of every page and the choice of
//! what an issue tells, all with plain forms and links.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::migrations::{CONFIDENTIAL_READER_FLOOR, raise_reader_floor};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{
    Page, Session, TrackerFixture, background_done, post_form, set_archived, tracker_fixture,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;

const ISSUE: &str = "/team/proj?view=issue&number=1";

/// The public `team/proj`, of which `dev` is a developer and `bob` a reporter.
struct Setup {
    f: TrackerFixture,
    app: Router,
    dev: Session,
    bob: Session,
}

async fn setup() -> Setup {
    let f = tracker_fixture(&[("README.md", "hi\n")]).await;
    raise_reader_floor(f.ctx.backend().as_ref(), &f.ctx.cipher, CONFIDENTIAL_READER_FLOOR)
        .await
        .unwrap();
    for (name, permission) in [("dev", Permission::Developer), ("bob", Permission::Reporter)] {
        gitquarry_test_support::user(&f.ctx, name, false).await;
        let _ = user::set_repo_perm(&f.ctx, name, "team/proj", Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let dev = Session::login(&app, "dev").await;
    let bob = Session::login(&app, "bob").await;
    Setup { f, app, dev, bob }
}

impl Setup {
    /// Sends a form about the repo, which has to be taken.
    async fn done(&self, session: &Session, route: &str, fields: &[(&str, &str)]) {
        let mut all = vec![("repo", "team/proj")];
        all.extend_from_slice(fields);
        let page = session.post(&self.app, route, &all).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{route}: {}", page.body);
        background_done(&self.f.tracker).await;
    }

    async fn file(&self, title: &str, body: &str) {
        self.done(&self.dev, "/_issues", &[("title", title), ("body", body)])
            .await;
    }

    async fn page(&self, session: &Session, path: &str) -> Page {
        let page = session.get(&self.app, path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        page
    }

    /// What the header of a page of bob's says is unread.
    async fn count(&self) -> String {
        count(&self.page(&self.bob, "/").await.body)
    }
}

/// Empty for a link without a number.
fn count(page: &str) -> String {
    let (_, link) = page.split_once("id=\"nav-notifications\"").expect("no link");
    let link = link.split_once("</a>").unwrap().0;
    link.split_once("<span class=\"badge accent\">")
        .map_or_else(String::new, |(_, badge)| badge.split_once('<').unwrap().0.to_string())
}

/// The values of the buttons and hidden fields that name a notice.
fn notices(page: &str) -> Vec<&str> {
    let values = page.split("name=\"notice\" value=\"").skip(1);
    values.map(|rest| rest.split_once('"').unwrap().0).collect()
}

/// The block of the issue page about what it tells its reader.
fn block(page: &str) -> Option<&str> {
    let (_, block) = page.split_once("id=\"sidebar-subscription\"")?;
    Some(block.split_once("</section>").unwrap().0)
}

#[tokio::test]
async fn a_mention_is_counted_on_every_page_listed_and_marked_as_read() {
    let s = setup().await;
    assert_eq!(s.count().await, "");
    let empty = s.page(&s.bob, "/_notifications").await.body;
    assert!(empty.contains("empty-state"), "{empty}");

    s.file("First <b>", "@bob").await;
    s.file("Second", "@bob").await;
    for path in ["/", ISSUE, "/_account/appearance", "/_notifications"] {
        assert_eq!(count(&s.page(&s.bob, path).await.body), "2", "{path}");
    }
    assert_eq!(count(&s.page(&s.dev, "/").await.body), "", "counted for who wrote it");

    let page = s.page(&s.bob, "/_notifications").await;
    assert_eq!(page.headers[header::CACHE_CONTROL], "private, no-store");
    let html = page.body;
    assert!(
        html.contains("First &lt;b&gt;") && !html.contains("First <b>"),
        "{html}"
    );
    assert!(html.contains("team/proj#2"), "{html}");
    assert!(html.contains("view=issue&amp;number=1"), "{html}");
    // All of them in one form, then each one's own button, the newest first.
    let named = notices(&html);
    assert_eq!(named.len(), 4, "{named:?}");
    assert_eq!(named[..2], named[2..]);

    s.done(&s.bob, "/_notifications/read", &[("notice", named[0])]).await;
    assert_eq!(s.count().await, "1");
    let left = s.page(&s.bob, "/_notifications").await.body;
    assert_eq!(notices(&left), [named[1]; 2]);
    assert!(left.contains("Second"), "what was read is gone: {left}");

    // What happened after the page was loaded isn't marked by it.
    let assigned = [("number", "1"), ("field", "assignees"), ("assignees", "bob")];
    s.done(&s.dev, "/_issues/field", &assigned).await;
    s.done(&s.bob, "/_notifications/read", &[("notice", named[1])]).await;
    assert_eq!(s.count().await, "1");
    let left = s.page(&s.bob, "/_notifications").await.body;
    s.done(&s.bob, "/_notifications/read", &[("notice", notices(&left)[0])])
        .await;
    assert_eq!(s.count().await, "");
}

#[tokio::test]
async fn a_notice_goes_with_the_access_to_its_issue() {
    let s = setup().await;
    s.file("zanahoria", "@bob").await;
    assert_eq!(s.count().await, "1");
    s.done(&s.dev, "/_issues/confidential", &[("number", "1"), ("enabled", "1")])
        .await;
    assert_eq!(s.count().await, "");
    let page = s.page(&s.bob, "/_notifications").await.body;
    assert!(!page.contains("zanahoria") && notices(&page).is_empty(), "{page}");

    // Of one that he can read it says that it is confidential.
    let assigned = [("number", "1"), ("field", "assignees"), ("assignees", "bob")];
    s.done(&s.dev, "/_issues/field", &assigned).await;
    let page = s.page(&s.bob, "/_notifications?locale=en").await.body;
    assert!(page.contains("zanahoria") && page.contains("confidential"), "{page}");
}

#[tokio::test]
async fn nobody_marks_for_another_nor_without_the_session_token() {
    let s = setup().await;
    s.file("one", "@bob").await;
    let page = s.page(&s.bob, "/_notifications").await.body;
    let notice = notices(&page)[0];
    for csrf in [None, Some("forged"), Some(s.dev.csrf.as_str())] {
        let mut fields = vec![("notice", notice)];
        fields.extend(csrf.map(|csrf| ("csrf", csrf)));
        let page = post_form(&s.app, "/_notifications/read", Some(&s.bob.cookie), &fields).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{csrf:?}: {}", page.body);
        let mut fields = vec![("repo", "team/proj"), ("number", "1"), ("state", "muted")];
        fields.extend(csrf.map(|csrf| ("csrf", csrf)));
        let page = post_form(&s.app, "/_issues/subscription", Some(&s.bob.cookie), &fields).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{csrf:?}: {}", page.body);
    }
    // Being mentioned subscribed him, and it stayed so.
    let issue = s.page(&s.bob, ISSUE).await.body;
    assert!(block(&issue).unwrap().contains("value=\"default\""), "{issue}");
    assert!(block(&issue).unwrap().contains("value=\"muted\""), "{issue}");
    s.done(&s.dev, "/_notifications/read", &[("notice", notice)]).await;
    assert_eq!(s.count().await, "1");

    for path in ["/_notifications", "/"] {
        let page = Session::get_as(&s.app, path, None).await;
        assert!(!page.body.contains("nav-notifications"), "{path}: {}", page.body);
        if path == "/_notifications" {
            assert_eq!(page.status, StatusCode::SEE_OTHER);
            assert_eq!(page.headers[header::LOCATION], "/_login?return_to=/_notifications");
        }
    }
    let page = post_form(&s.app, "/_notifications/read", None, &[("notice", notice)]).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);

    let many = vec![("notice", notice); 201];
    for fields in [many, vec![("notice", "x")], vec![("notice", "a 1 loud b")]] {
        let page = s.bob.post(&s.app, "/_notifications/read", &fields).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    }
    assert_eq!(s.count().await, "1");
}

#[tokio::test]
async fn an_issue_page_offers_to_subscribe_and_to_mute() {
    let s = setup().await;
    s.file("one", "").await;
    let choose = async |state: &str| {
        s.done(&s.bob, "/_issues/subscription", &[("number", "1"), ("state", state)])
            .await;
        s.page(&s.bob, ISSUE).await.body
    };
    let offered = |page: &str| -> Vec<String> {
        let values = block(page).unwrap().split("name=\"state\" value=\"").skip(1);
        values.map(|rest| rest.split_once('"').unwrap().0.to_string()).collect()
    };
    let comment = [("number", "1"), ("body", "news")];

    let page = s.page(&s.bob, ISSUE).await.body;
    assert_eq!(offered(&page), ["subscribed", "muted"]);
    assert_eq!(offered(&choose("subscribed").await), ["default", "muted"]);
    s.done(&s.dev, "/_issues/comment", &comment).await;
    assert_eq!(s.count().await, "1");
    assert_eq!(offered(&choose("muted").await), ["default", "subscribed"]);
    // Commenting subscribed them, whatever bob chose.
    let page = s.page(&s.dev, ISSUE).await.body;
    assert_eq!(offered(&page), ["default", "muted"]);

    let notice = s.page(&s.bob, "/_notifications").await.body;
    s.done(&s.bob, "/_notifications/read", &[("notice", notices(&notice)[0])])
        .await;
    s.done(&s.dev, "/_issues/comment", &comment).await;
    assert_eq!(s.count().await, "");

    let anonymous = Session::get_as(&s.app, ISSUE, None).await.body;
    assert!(block(&anonymous).is_none(), "{anonymous}");
    let missing = [("repo", "team/proj"), ("number", "9"), ("state", "muted")];
    let page = s.bob.post(&s.app, "/_issues/subscription", &missing).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    set_archived(&s.f.ctx, &s.f.repo, true).await;
    assert!(block(&s.page(&s.bob, ISSUE).await.body).is_none());
}

#[tokio::test]
async fn the_page_and_the_choice_are_in_both_languages() {
    let s = setup().await;
    s.file("one", "@bob").await;
    for (locale, title, reason, choice) in [
        (Locale::En, "notifications: 1 unread", "you were mentioned", "subscribe"),
        (Locale::Es, "avisos: 1 sin leer", "te han mencionado", "suscribirse"),
    ] {
        let cookie = format!("{}; locale={}", s.bob.cookie, locale.code());
        let page = Session::get_as(&s.app, "/_notifications", Some(&cookie)).await.body;
        assert!(page.contains(title) && page.contains(reason), "{page}");
        // Commenting subscribes him, which being mentioned already did.
        let issue = Session::get_as(&s.app, ISSUE, Some(&cookie)).await.body;
        let told = block(&issue).unwrap();
        let expected = match locale {
            Locale::En => "You are told of every new comment.",
            Locale::Es => "Te avisa de cada comentario nuevo.",
        };
        assert!(told.contains(expected), "{told}");
        let cookie = format!("{}; locale={}", s.dev.cookie, locale.code());
        let issue = Session::get_as(&s.app, ISSUE, Some(&cookie)).await.body;
        assert!(
            block(&issue).unwrap().contains(&format!(">{choice}</button>")),
            "{issue}"
        );
    }
}

/// The header is on every page: none waits long for it, nor fails with it.
#[tokio::test]
async fn a_tracker_that_does_not_answer_leaves_out_the_count_alone() {
    let s = setup().await;
    s.file("one", "@bob").await;
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cut = |base_url: String| {
        let mut link = s.f.ctx.tracker.clone().unwrap();
        link.base_url = base_url;
        gitquarry_webui::webui::router(Arc::new(AppContext {
            backend: s.f.ctx.backend(),
            cipher: Arc::clone(&s.f.ctx.cipher),
            tracker: Some(link),
            ..gitquarry_test_support::ctx(tempfile::tempdir().unwrap().path())
        }))
    };
    for base_url in [
        "http://127.0.0.1:1".to_string(),
        // It takes the connection and never answers.
        format!("http://{}", silent.local_addr().unwrap()),
    ] {
        let app = cut(base_url.clone());
        let bob = Session::login(&app, "bob").await;
        let page = bob.get(&app, "/_account/appearance").await;
        assert_eq!(page.status, StatusCode::OK, "{base_url}: {}", page.body);
        assert_eq!(count(&page.body), "", "{base_url}");
    }
    // The page of the notices doesn't pass for an empty one.
    let app = cut("http://127.0.0.1:1".to_string());
    let bob = Session::login(&app, "bob").await;
    let page = bob.get(&app, "/_notifications").await;
    assert!(page.status.is_server_error(), "{} {}", page.status, page.body);
}

#[tokio::test]
async fn the_count_costs_a_page_one_call_and_nothing_when_all_is_read() {
    let s = setup().await;
    let calls = async || {
        let before = s.f.tracker_calls.load(Ordering::SeqCst);
        s.page(&s.bob, "/_account/appearance").await;
        s.f.tracker_calls.load(Ordering::SeqCst) - before
    };
    assert_eq!(calls().await, 0);
    for _ in 0..10 {
        s.file("one", "@bob").await;
    }
    assert_eq!(calls().await, 1);
    assert_eq!(s.count().await, "9+");
    let page = s.page(&s.bob, "/_notifications").await.body;
    let all: Vec<_> = notices(&page)[..10].iter().map(|notice| ("notice", *notice)).collect();
    s.done(&s.bob, "/_notifications/read", &all).await;
    assert_eq!(calls().await, 0);
}

#[tokio::test]
async fn a_question_and_its_answer_say_what_they_are_in_both_languages() {
    let s = setup().await;
    s.file("one", "").await;
    let ask = [
        ("repo", "team/proj"),
        ("number", "1"),
        ("to", "bob"),
        ("body", "zanahoria?"),
    ];
    let asked = s.dev.post(&s.app, "/_issues/questions/ask", &ask).await;
    assert_eq!(asked.status, StatusCode::SEE_OTHER, "{}", asked.body);
    let id = asked.location().rsplit_once("#question-").unwrap().1;
    background_done(&s.f.tracker).await;
    let says = async |session: &Session, english: &str, spanish: &str| {
        for (locale, reason) in [(Locale::En, english), (Locale::Es, spanish)] {
            let cookie = format!("{}; locale={}", session.cookie, locale.code());
            let page = Session::get_as(&s.app, "/_notifications", Some(&cookie)).await.body;
            assert!(page.contains(&format!("· {reason} ·")), "{page}");
            assert!(!page.contains("zanahoria"), "{page}");
        }
    };
    assert_eq!(s.count().await, "1");
    says(&s.bob, "you were asked a question", "te han hecho una pregunta").await;

    let answer = [("number", "1"), ("question_id", id), ("body", "zanahoria")];
    s.done(&s.bob, "/_issues/questions/answer", &answer).await;
    says(&s.dev, "your question was answered", "han contestado a tu pregunta").await;

    // The form names the reason, which has to be read back.
    let page = s.page(&s.bob, "/_notifications").await.body;
    s.done(&s.bob, "/_notifications/read", &[("notice", notices(&page)[0])])
        .await;
    assert_eq!(s.count().await, "");
}
