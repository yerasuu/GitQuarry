//! The tasks of a merge request page, the form that edits them, and the merge
//! requests of an issue page.

use axum::Router;
use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::CloseIssuesOn;
use gitquarry_core::storage::merge_requests::MergeStrategy;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, git, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;
use std::time::Duration;

const FORM: &str = "/_merges/issues/team/proj";

struct Lab {
    f: TrackerFixture,
    app: Router,
    /// The merge request's author, who can only read the repo.
    alice: Session,
    dev: Session,
    /// Reads the repo and opened nothing.
    other: Session,
}

/// Issues #1 to #4, and merge request !1 of `alice` from `feature` into
/// `main`, whose description is `text`.
async fn lab(text: &str) -> Lab {
    let f = tracker_fixture(&[("f.txt", "hello\n")]).await;
    git(f.work.path(), &["checkout", "--quiet", "-b", "feature"]).await;
    f.work.commit(&[("f.txt", "hello\nworld\n")], "add world").await;
    f.work.push(&f.repo, "refs/heads/main").await;
    for title in ["one", "two", "three", "four"] {
        issue::create(&f.tracker, &f.target, title, "", "alice").await.unwrap();
    }
    for (name, permission) in [
        ("alice", Permission::Reporter),
        ("dev", Permission::Developer),
        ("other", Permission::Reporter),
    ] {
        gitquarry_test_support::user(&f.ctx, name, false).await;
        let _ = user::set_repo_perm(&f.ctx, name, "team/proj", Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: text,
        author: "alice",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let (alice, dev, other) = (
        Session::login(&app, "alice").await,
        Session::login(&app, "dev").await,
        Session::login(&app, "other").await,
    );
    Lab {
        f,
        app,
        alice,
        dev,
        other,
    }
}

impl Lab {
    async fn page(&self, session: &Session, view: &str, number: u64) -> String {
        let uri = format!("/team/proj?view={view}&number={number}");
        let cookie = format!("{}; locale=en", session.cookie);
        let page = Session::get_as(&self.app, &uri, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        page.body
    }

    async fn post(&self, session: &Session, fields: &[(&str, &str)]) -> Page {
        let mut all = vec![("repo_uid", self.f.repo.uid.as_str()), ("number", "1")];
        all.extend_from_slice(fields);
        session.post(&self.app, FORM, &all).await
    }

    /// Number and whether it closes, of each issue of the merge request.
    async fn stored(&self) -> Vec<(u64, bool)> {
        let found = issue::merge_request_issues(&self.f.tracker, &self.f.target, &Viewer::public(), 1)
            .await
            .unwrap()
            .unwrap();
        found.issues.iter().map(|e| (e.issue.number, e.closes)).collect()
    }

    async fn settle(&self) {
        let idle = async {
            while self.f.ctx.shutdown.in_flight().tasks > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), idle).await.unwrap();
    }
}

/// The element of `html` with `id`, up to the `end` tag.
fn element<'a>(html: &'a str, id: &str, end: &str) -> &'a str {
    let start = html
        .find(&format!(r#"id="{id}""#))
        .unwrap_or_else(|| panic!("no #{id}: {html}"));
    let rest = &html[start..];
    &rest[..rest.find(end).unwrap()]
}

#[tokio::test]
async fn the_author_links_tasks_and_chooses_which_ones_close() {
    let lab = lab("closes #3").await;
    let html = lab.page(&lab.alice, "merge", 1).await;
    let section = element(&html, "mr-issues", "</section>");
    assert!(section.contains("&quot;closes #3&quot; (text)"), "{section}");
    assert!(section.contains(r#"name="was" value="3""#), "{section}");
    assert!(!section.contains(r#"name="unlink""#), "{section}");

    let page = lab
        .post(
            &lab.alice,
            &[("shown", "3"), ("was", "3"), ("closes", "3"), ("link", "#1, 2")],
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(lab.stored().await, [(1, true), (2, true), (3, true)]);

    // Unticks the one linked and the one only the text closes.
    let shown = [("shown", "1,2,3"), ("was", "1,2,3"), ("closes", "2")];
    let page = lab.post(&lab.alice, &shown).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(lab.stored().await, [(1, false), (2, true), (3, false)]);

    let html = lab.page(&lab.alice, "merge", 1).await;
    let outcome = element(&html, "mr-will-close", "</p>");
    assert!(
        outcome.contains("#2") && !outcome.contains("#1") && !outcome.contains("#3"),
        "{outcome}"
    );
    let html = lab.page(&lab.other, "issue", 2).await;
    let section = element(&html, "issue-merges", "</section>");
    assert!(section.contains("!1 Add widget"), "{section}");
    assert!(section.contains("will close it: yes"), "{section}");
    let html = lab.page(&lab.other, "issue", 1).await;
    assert!(element(&html, "issue-merges", "</section>").contains("will close it: no"));
    assert!(html.contains("linked it to"), "{html}");

    let page = lab.post(&lab.dev, &[("unlink", "2")]).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(lab.stored().await, [(1, false), (3, false)]);
    assert!(!lab.page(&lab.other, "issue", 2).await.contains(r#"id="issue-merges""#));
}

/// The form posts what its reader saw, so an edit made meanwhile stays.
#[tokio::test]
async fn saving_leaves_alone_what_somebody_else_changed() {
    let lab = lab("").await;
    let _ = lab.post(&lab.alice, &[("link", "1, 2")]).await;
    let _ = lab
        .post(
            &lab.dev,
            &[("shown", "1,2"), ("was", "1,2"), ("closes", "2"), ("link", "4")],
        )
        .await;
    assert_eq!(lab.stored().await, [(1, false), (2, true), (4, true)]);

    let stale = [("shown", "1,2"), ("was", "1,2"), ("closes", "1")];
    let page = lab.post(&lab.alice, &stale).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(lab.stored().await, [(1, false), (2, false), (4, true)]);
}

#[tokio::test]
async fn only_the_author_or_a_developer_gets_the_form() {
    let lab = lab("closes #3").await;
    let html = lab.page(&lab.other, "merge", 1).await;
    let section = element(&html, "mr-issues", "</section>");
    assert!(section.contains("three") && !section.contains("<form"), "{section}");

    let page = lab.post(&lab.other, &[("link", "1")]).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let anonymous = [("repo_uid", lab.f.repo.uid.as_str()), ("number", "1"), ("link", "1")];
    let page = gitquarry_test_support::post_form(&lab.app, FORM, None, &anonymous).await;
    assert_ne!(page.status, StatusCode::OK);
    assert_eq!(lab.stored().await, [(3, true)]);

    let page = lab.post(&lab.alice, &[("link", "99")]).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let page = lab.post(&lab.alice, &[("link", "one")]).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(lab.stored().await, [(3, true)]);
}

#[tokio::test]
async fn merging_closes_the_ticked_tasks_and_freezes_the_links() {
    let lab = lab("closes #3").await;
    let link = [("shown", "3"), ("was", "3"), ("link", "1")];
    let _ = lab.post(&lab.alice, &link).await;
    assert_eq!(lab.stored().await, [(1, true), (3, false)]);

    let _ = merge_request::merge(&lab.f.ctx, &lab.f.repo, 1, "dev", MergeStrategy::Merge, Locale::En)
        .await
        .unwrap();
    lab.settle().await;
    for (number, closed) in [(1, "yes"), (3, "no")] {
        let html = lab.page(&lab.other, "issue", number).await;
        let section = element(&html, "issue-merges", "</section>");
        assert!(section.contains(&format!("closed this task: {closed}")), "{section}");
    }

    let html = lab.page(&lab.dev, "merge", 1).await;
    let section = element(&html, "mr-issues", "</section>");
    assert!(
        !section.contains("<form") && !section.contains("mr-will-close"),
        "{section}"
    );
    let _ = lab.post(&lab.dev, &[("unlink", "1")]).await;
    assert_eq!(lab.stored().await, [(1, true), (3, false)]);
}

#[tokio::test]
async fn the_page_says_when_the_branch_closes_nothing() {
    let lab = lab("").await;
    git(lab.f.work.path(), &["branch", "release", "main"]).await;
    lab.f.work.push(&lab.f.repo, "refs/heads/main").await;
    let new = NewMergeRequest {
        source_repo: &lab.f.repo.uid,
        source_branch: "feature",
        target_branch: "release",
        title: "Backport",
        description: "closes #1",
        author: "alice",
    };
    merge_request::create(&lab.f.ctx, &lab.f.repo, new, Locale::En)
        .await
        .unwrap();
    let html = lab.page(&lab.alice, "merge", 2).await;
    assert!(element(&html, "mr-will-close", "</p>").contains("only merging into the default branch"));

    let _ = repo::set_close_issues_on(&lab.f.ctx, &lab.f.repo, CloseIssuesOn::AnyBranch)
        .await
        .unwrap();
    let html = lab.page(&lab.alice, "merge", 2).await;
    assert!(element(&html, "mr-will-close", "</p>").contains("#1"));
}
