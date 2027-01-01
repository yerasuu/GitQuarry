#![cfg(feature = "tracker")]
//! Filing a confidential issue from the web forms, marking one and taking the
//! mark off, each with plain forms and links alone: nothing here runs a script.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest};
use gitquarry_core::storage::audit;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_test_support::{Page, Session, TrackerFixture, blank_board, tracker_fixture};
use gitquarry_tracker::domain::{board, issue, milestone};
use gitquarry_tracker::storage::issues::IssueMeta;
use std::sync::Arc;

const CANARY: &str = "remolacha";
const BADGE: &str = ">confidential</span>";

/// `team/proj` in a bucket that has never held a confidential issue, with a
/// developer and two reporters signed in.
struct Setup {
    f: TrackerFixture,
    app: Router,
    dev: Session,
    rita: Session,
    bob: Session,
}

async fn setup() -> Setup {
    let f = tracker_fixture(&[]).await;
    for (name, permission) in [
        ("dev", Permission::Developer),
        ("rita", Permission::Reporter),
        ("bob", Permission::Reporter),
    ] {
        gitquarry_test_support::user(&f.ctx, name, false).await;
        let _ = user::set_repo_perm(&f.ctx, name, "team/proj", Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let (dev, rita, bob) = (
        Session::login(&app, "dev").await,
        Session::login(&app, "rita").await,
        Session::login(&app, "bob").await,
    );
    Setup { f, app, dev, rita, bob }
}

impl Setup {
    async fn get(&self, session: &Session, query: &str) -> Page {
        session.get(&self.app, &format!("/team/proj?{query}")).await
    }

    async fn post(&self, session: &Session, route: &str, fields: &[(&str, &str)]) -> Page {
        let mut all = vec![("repo", "team/proj")];
        all.extend_from_slice(fields);
        session.post(&self.app, route, &all).await
    }

    async fn stored(&self, number: u64) -> Option<IssueMeta> {
        issue::get_unfiltered(&self.f.tracker, &self.f.target, number)
            .await
            .unwrap()
    }

    /// Issue `number` as filed.
    async fn filed(&self, number: u64) -> IssueMeta {
        self.stored(number).await.unwrap()
    }

    /// Files a confidential issue of `dev`'s and returns its number.
    async fn confidential(&self, title: &str) -> u64 {
        let page = self
            .post(&self.dev, "/_issues", &[("title", title), ("confidential", "1")])
            .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        page.location().rsplit_once("number=").unwrap().1.parse().unwrap()
    }

    async fn audited(&self, action: &str) -> Vec<(String, Option<String>)> {
        let entries = audit::list_recent(&self.f.ctx.backend(), &self.f.ctx.cipher)
            .await
            .unwrap();
        assert!(!format!("{entries:?}").contains(CANARY), "{entries:?}");
        entries
            .into_iter()
            .filter(|entry| entry.action == action)
            .map(|entry| (entry.target, entry.detail))
            .collect()
    }
}

/// The `<input>` called `name` of `page`.
fn input<'a>(page: &'a Page, name: &str) -> Option<&'a str> {
    let at = page.body.find(&format!(r#"name="{name}""#))?;
    let start = page.body[..at].rfind('<')?;
    page.body[start..].split('>').next()
}

fn ticked(page: &Page) -> bool {
    input(page, "confidential").unwrap().contains(" checked")
}

/// The value of the hidden field `name` of the form that posts to `action`.
fn hidden<'a>(page: &'a Page, action: &str, name: &str) -> &'a str {
    let form = page.body.split(&format!(r#"action="{action}""#)).nth(1).unwrap();
    let value = form.split(&format!(r#"name="{name}" value=""#)).nth(1).unwrap();
    value.split('"').next().unwrap()
}

#[tokio::test]
async fn the_box_files_it_confidential_in_a_bucket_that_had_none() {
    let s = setup().await;
    for query in ["view=new_issue", "view=issues"] {
        assert!(!ticked(&s.get(&s.dev, query).await), "{query}");
    }
    assert!(ticked(&s.get(&s.dev, "view=new_issue&confidential=1").await));

    let number = s.confidential(CANARY).await;
    assert!(s.filed(number).await.confidential);
    let detail = Some("confidential".to_string());
    assert_eq!(
        s.audited("issue.create").await,
        [(format!("team/proj#{number}"), detail)]
    );

    let plain = s.post(&s.dev, "/_issues", &[("title", "plain")]).await;
    assert_eq!(plain.status, StatusCode::SEE_OTHER, "{}", plain.body);
    assert!(!s.filed(number + 1).await.confidential);

    let hidden = s.get(&s.bob, &format!("view=issue&number={number}")).await;
    assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{}", hidden.body);
    assert!(!s.get(&s.bob, "view=issues").await.body.contains(CANARY));
}

#[tokio::test]
async fn the_dialog_and_creating_another_keep_the_box() {
    let s = setup().await;
    let fields = [("title", "x"), ("dialog", "1"), ("confidential", "1")];
    let page = s.post(&s.dev, "/_issues", &fields).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(s.filed(1).await.confidential);

    let editor = s
        .post(
            &s.dev,
            "/_issues",
            &[("title", "x"), ("editor", "1"), ("confidential", "1")],
        )
        .await;
    assert!(ticked(&editor), "{}", editor.body);

    let another = [("title", "x"), ("another", "1"), ("confidential", "1")];
    let page = s.post(&s.dev, "/_issues", &another).await;
    assert!(page.location().contains("&confidential=1"), "{}", page.location());
}

#[tokio::test]
async fn whoever_sees_it_is_told_it_is_confidential_wherever_it_is_listed() {
    let s = setup().await;
    let (tracker, target) = (&s.f.tracker, &s.f.target);
    milestone::create(tracker, target, "v1", "", "", "").await.unwrap();
    blank_board(&s.f.ctx, &target.uid).await;
    let _ = board::add_column(tracker, target, "Backlog").await.unwrap();
    for (title, confidential) in [("plain", &[][..]), (CANARY, &[("confidential", "1")][..])] {
        let mut fields = vec![
            ("title", title),
            ("milestone", "1"),
            ("column", "0"),
            ("column_name", "Backlog"),
        ];
        fields.extend_from_slice(confidential);
        let page = s.post(&s.dev, "/_issues", &fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    }
    for query in [
        "view=issue&number=2",
        "view=issue&number=2&edit=1",
        "view=issues",
        "view=board",
        "view=milestone&number=1",
    ] {
        let page = s.get(&s.dev, query).await;
        assert!(page.body.contains(CANARY), "{query}: {}", page.body);
        assert_eq!(page.body.matches(BADGE).count(), 1, "{query}: {}", page.body);
        let cache = page.headers[header::CACHE_CONTROL].to_str().unwrap();
        assert!(cache.contains("no-store"), "{query}: {cache}");
        let other = s.get(&s.bob, query).await;
        assert!(!other.body.contains(BADGE), "{query}: {}", other.body);
    }
    let plain = s.get(&s.dev, "view=issue&number=1").await;
    assert!(!plain.body.contains(BADGE), "{}", plain.body);
}

#[tokio::test]
async fn a_reporter_files_one_but_decides_nothing_else_about_who_sees_it() {
    let s = setup().await;
    let refused = [("title", CANARY), ("assignees", "bob"), ("confidential", "1")];
    let page = s.post(&s.rita, "/_issues", &refused).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(r#"role="alert""#), "{}", page.body);
    assert!(ticked(&page) && page.body.contains(CANARY), "{}", page.body);
    assert!(s.stored(1).await.is_none());

    let page = s
        .post(&s.rita, "/_issues", &[("title", CANARY), ("confidential", "1")])
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let page = s.get(&s.rita, "view=issue&number=1&confidential=0").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(&t::confidential_hint(Locale::En)), "{}", page.body);
    for offered in [
        "issue-visibility-link",
        "/_issues/confidential",
        r#"name="field" value="assignees""#,
    ] {
        assert!(!page.body.contains(offered), "{offered}: {}", page.body);
    }
    assert!(page.body.contains(r#"name="field" value="priority""#), "{}", page.body);

    for enabled in ["0", "1"] {
        let page = s
            .post(
                &s.rita,
                "/_issues/confidential",
                &[("number", "1"), ("enabled", enabled)],
            )
            .await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{enabled}: {}", page.body);
    }
    assert!(s.filed(1).await.confidential);
}

#[tokio::test]
async fn what_is_filed_under_a_confidential_one_is_confidential_unless_told_otherwise() {
    let s = setup().await;
    let parent = s.confidential("parent").await.to_string();
    let offered = s
        .get(&s.dev, &format!("view=new_issue&parent={parent}&kind=task"))
        .await;
    assert!(ticked(&offered), "{}", offered.body);

    // Typed by hand: the form never said that the parent is confidential.
    let typed = [("title", CANARY), ("parent", parent.as_str())];
    let asked = s.post(&s.dev, "/_issues", &typed).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
    assert!(ticked(&asked), "{}", asked.body);
    let notice = t::confidential_parent_notice(Locale::En, 1).replace('"', "&quot;");
    assert!(asked.body.contains(&notice), "{}", asked.body);
    assert!(s.stored(2).await.is_none());

    for page in [&offered, &asked] {
        let told = hidden(page, "/_issues", "confidential_parent");
        assert_eq!(told, parent, "{}", page.body);
    }
    let unticked = [&typed[..], &[("confidential_parent", parent.as_str())]].concat();
    let page = s.post(&s.dev, "/_issues", &unticked).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(!s.filed(2).await.confidential);

    let page = s.get(&s.dev, &format!("view=issue&number={parent}")).await;
    assert!(ticked(&page), "{}", page.body);
    let quick: [(&[(&str, &str)], bool); 3] = [
        (&[("confidential_offered", "1"), ("confidential", "1")], true),
        (&[("confidential_offered", "1")], false),
        (&[], true),
    ];
    for (number, (fields, confidential)) in (3..).zip(quick) {
        let all = [&[("number", parent.as_str()), ("title", "x")], fields].concat();
        let page = s.post(&s.dev, "/_issues/subtasks", &all).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        assert_eq!(s.filed(number).await.confidential, confidential, "{fields:?}");
    }
}

#[tokio::test]
async fn a_confidential_subtask_may_be_the_first_of_the_bucket() {
    let s = setup().await;
    issue::create(&s.f.tracker, &s.f.target, "parent", "", "rita")
        .await
        .unwrap();
    let fields = [("number", "1"), ("title", CANARY), ("confidential", "1")];
    let page = s.post(&s.dev, "/_issues/subtasks", &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(s.filed(2).await.confidential);
}

#[tokio::test]
async fn each_change_is_confirmed_on_a_page_that_says_what_it_shows_or_hides() {
    let s = setup().await;
    issue::create(&s.f.tracker, &s.f.target, CANARY, "body", "rita")
        .await
        .unwrap();
    let issue_page = s.get(&s.dev, "view=issue&number=1").await;
    let link = "/team/proj?view=issue&amp;number=1&amp;confidential=1";
    assert!(issue_page.body.contains(link), "{}", issue_page.body);

    let asked = s.get(&s.dev, "view=issue&number=1&confidential=1").await;
    assert!(
        asked.body.contains("webhooks and notices already sent"),
        "{}",
        asked.body
    );
    assert_eq!(hidden(&asked, "/_issues/confidential", "enabled"), "1");
    assert!(!s.filed(1).await.confidential);
    let mark = [("number", "1"), ("enabled", "1")];
    let page = s.post(&s.dev, "/_issues/confidential", &mark).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(s.filed(1).await.confidential);
    let gone = s.get(&s.bob, "view=issue&number=1").await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.body);
    // Already so: the page of the issue, and nothing to do or to record.
    let again = s.get(&s.dev, "view=issue&number=1&confidential=1").await;
    assert!(again.body.contains("issue-activity"), "{}", again.body);
    let page = s.post(&s.dev, "/_issues/confidential", &mark).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);

    let asked = s.get(&s.dev, "view=issue&number=1&confidential=0").await;
    assert!(
        asked.body.contains("the titles it had while it was confidential"),
        "{}",
        asked.body
    );
    let version = hidden(&asked, "/_issues/confidential", "version").to_string();
    let renamed = [("title", "renamed"), ("body", "what nobody confirmed")];
    let page = s
        .post(&s.dev, "/_issues/edit", &[&[("number", "1")], &renamed[..]].concat())
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    for stale in [version.as_str(), ""] {
        let fields = [("number", "1"), ("enabled", "0"), ("version", stale)];
        let page = s.post(&s.dev, "/_issues/confidential", &fields).await;
        assert!(page.location().ends_with("&confidential=0"), "{}", page.body);
        assert!(s.filed(1).await.confidential, "{stale:?}");
    }

    let asked = s.get(&s.dev, "view=issue&number=1&confidential=0").await;
    let version = hidden(&asked, "/_issues/confidential", "version");
    let comment = [("number", "1"), ("body", "what nobody confirmed")];
    let page = s.post(&s.dev, "/_issues/comment", &comment).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let fields = [("number", "1"), ("enabled", "0"), ("version", version)];
    let page = s.post(&s.dev, "/_issues/confidential", &fields).await;
    assert!(page.location().ends_with("&confidential=0"), "{}", page.body);
    assert!(s.filed(1).await.confidential, "a comment came after the page");

    let asked = s.get(&s.dev, "view=issue&number=1&confidential=0").await;
    let version = hidden(&asked, "/_issues/confidential", "version");
    let fields = [("number", "1"), ("enabled", "0"), ("version", version)];
    let page = s.post(&s.dev, "/_issues/confidential", &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(!s.filed(1).await.confidential);
    let shown = s.get(&s.bob, "view=issue&number=1").await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.body);

    for action in ["issue.make_confidential", "issue.make_public"] {
        assert_eq!(s.audited(action).await, [("team/proj#1".to_string(), None)], "{action}");
    }
}

#[tokio::test]
async fn a_form_that_lost_what_it_asks_for_changes_nothing() {
    let s = setup().await;
    let number = s.confidential(CANARY).await.to_string();
    for enabled in [&[][..], &[("enabled", "")][..], &[("enabled", "no")][..]] {
        let fields = [&[("number", number.as_str())], enabled].concat();
        let page = s.post(&s.dev, "/_issues/confidential", &fields).await;
        assert!(page.status.is_client_error(), "{enabled:?}: {}", page.body);
    }
    assert!(s.filed(1).await.confidential);
}

/// Public today, an issue may be confidential tomorrow, and a proxy would go on
/// serving the page it stored.
#[tokio::test]
async fn no_page_that_shows_issues_is_left_in_a_cache_for_anybody() {
    let s = setup().await;
    milestone::create(&s.f.tracker, &s.f.target, "v1", "", "", "")
        .await
        .unwrap();
    issue::create(&s.f.tracker, &s.f.target, CANARY, "body", "rita")
        .await
        .unwrap();
    s.f.work.commit(&[("readme.txt", "r\n")], "add the readme").await;
    gitquarry_test_support::git(s.f.work.path(), &["checkout", "--quiet", "-b", "feature"]).await;
    s.f.work.commit(&[("a.txt", "a\n")], "add a").await;
    s.f.work.push(&s.f.repo, "refs/heads/main").await;
    let new = NewMergeRequest {
        source_repo: &s.f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add a",
        description: "closes #1",
        author: "dev",
    };
    merge_request::create(&s.f.ctx, &s.f.repo, new, Locale::En)
        .await
        .unwrap();
    for (query, status) in [
        ("view=issues", StatusCode::OK),
        ("view=issue&number=1", StatusCode::OK),
        ("view=issue&number=9", StatusCode::NOT_FOUND),
        ("view=board", StatusCode::OK),
        ("view=milestones", StatusCode::OK),
        ("view=milestone&number=1", StatusCode::OK),
        ("view=milestone&number=9", StatusCode::NOT_FOUND),
        ("view=merge&number=1", StatusCode::OK),
    ] {
        let page = Session::get_as(&s.app, &format!("/team/proj?{query}"), None).await;
        assert_eq!(page.status, status, "{query}: {}", page.body);
        let cache = page.headers.get(header::CACHE_CONTROL);
        assert_eq!(cache.map(|v| v.to_str().unwrap()), Some("no-store"), "{query}");
    }
    let code = Session::get_as(&s.app, "/team/proj?view=log", None).await;
    assert_eq!(code.status, StatusCode::OK, "{}", code.body);
    assert!(!code.headers.contains_key(header::CACHE_CONTROL));
}
