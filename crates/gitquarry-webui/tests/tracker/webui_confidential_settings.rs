#![cfg(feature = "tracker")]
//! A repo's states, priorities and kinds, changed by someone who may change its
//! settings but isn't shown its confidential issues: whether one can be dropped
//! doesn't tell that a hidden issue has it.

use crate::webui_confidential_issues::{CANARY, Fixture, HIDDEN, comparable, fixture};
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{IssueChoice, RepoConfig, WorkflowState};
use gitquarry_core::storage::settings::put_repo_config;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session};
use gitquarry_tracker::storage::issues::{get_issue_unfiltered, put_issue};

/// Each form, its field, and a text that drops what only [`HIDDEN`] has.
const DROPS: [(&str, &str, &str); 3] = [
    (
        "set_workflow_states",
        "workflow_states",
        "open | Open\nclosed | Closed | terminal",
    ),
    ("set_issue_priorities", "issue_priorities", "high | High"),
    ("set_issue_kinds", "issue_kinds", "bug | Bug"),
];

fn choice(id: &str) -> IssueChoice {
    IssueChoice {
        id: id.to_string(),
        name: id.to_string(),
        level: None,
    }
}

/// [`fixture`] with a state, a priority and a kind that no issue has, or only
/// [`HIDDEN`]. `root` is an instance administrator without a role in the repo.
async fn with_catalogues(hidden: bool) -> Fixture {
    let r = fixture(hidden).await;
    let f = &r.f;
    let (config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    let state = |id: &str, terminal: bool| WorkflowState {
        id: id.to_string(),
        name: id.to_string(),
        terminal,
    };
    let config = RepoConfig {
        workflow_states: vec![state("open", false), state("doing", false), state("closed", true)],
        issue_priorities: vec![choice("high"), choice("rare")],
        issue_kinds: vec![choice("bug"), choice("odd")],
        ..config
    };
    let (backend, uid) = (f.ctx.backend(), f.repo.uid.as_str());
    let stored = put_repo_config(backend.as_ref(), uid, &config, etag.as_deref(), &f.ctx.cipher).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
    if hidden {
        let (backend, cipher) = (f.tracker.backend.as_ref(), &f.tracker.cipher);
        let (issue, etag) = get_issue_unfiltered(backend, cipher, &f.repo.uid, HIDDEN)
            .await
            .unwrap();
        let mut issue = issue.unwrap();
        issue.state = "doing".to_string();
        issue.priority = Some("rare".to_string());
        issue.kind = Some("odd".to_string());
        let put = put_issue(backend, cipher, &f.repo.uid, &issue, etag.as_deref()).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }
    gitquarry_test_support::user(&f.ctx, "root", true).await;
    r
}

async fn save(r: &Fixture, session: &Session, (action, field, text): (&str, &str, &str)) -> Page {
    session
        .post(&r.app, "/team/proj", &[("conf_action", action), (field, text)])
        .await
}

#[tokio::test]
async fn an_administrator_without_a_role_is_answered_as_if_it_did_not_exist() {
    let (with, without) = (with_catalogues(true).await, with_catalogues(false).await);
    let ours = Session::login(&with.app, "root").await;
    let theirs = Session::login(&without.app, "root").await;
    for form in DROPS {
        let (shown, plain) = (save(&with, &ours, form).await, save(&without, &theirs, form).await);
        assert_eq!(shown.status, plain.status, "{form:?}");
        assert_eq!(
            comparable(&shown, Some(&ours), &with.f.repo.uid),
            comparable(&plain, Some(&theirs), &without.f.repo.uid),
            "{form:?}"
        );
        assert!(!shown.body.contains(CANARY), "{form:?}: {}", shown.body);
    }
    let stored = async |r: &Fixture| r.f.repo.remote.get_repo_config().await.unwrap().0;
    let (ours, theirs) = (stored(&with).await, stored(&without).await);
    assert_eq!(ours.workflow_states, theirs.workflow_states);
    assert_eq!(ours.issue_priorities, theirs.issue_priorities);
    assert_eq!(ours.issue_kinds, theirs.issue_kinds);
}

/// Nothing else is taken from that administrator.
#[tokio::test]
async fn an_administrator_without_a_role_still_adds_and_renames() {
    let r = with_catalogues(true).await;
    let root = Session::login(&r.app, "root").await;
    for form in [
        (
            "set_workflow_states",
            "workflow_states",
            "open | To do\ndoing | Doing\nreview | Review\nclosed | Closed | terminal",
        ),
        (
            "set_issue_priorities",
            "issue_priorities",
            "high | Top\nrare | Rare\nlow | Low",
        ),
        ("set_issue_kinds", "issue_kinds", "bug | Defect\nodd | Odd\ntask | Task"),
    ] {
        let page = save(&r, &root, form).await;
        assert_eq!(page.status, StatusCode::OK, "{form:?}: {}", page.body);
    }
    let (config, _) = r.f.repo.remote.get_repo_config().await.unwrap();
    assert_eq!(config.workflow_states.len(), 4);
    assert_eq!(config.issue_priorities.len(), 3);
    assert_eq!(config.issue_kinds.len(), 3);
}

#[tokio::test]
async fn whoever_is_shown_every_issue_is_told_which_ones_are_taken() {
    let (with, without) = (with_catalogues(true).await, with_catalogues(false).await);
    for (r, dropped) in [(&with, false), (&without, true)] {
        let maintainer = Some(Permission::Maintainer);
        let _ = repo::set_permission(&r.f.ctx, &r.f.repo.uid, "carol", maintainer, Locale::En)
            .await
            .unwrap();
        let carol = Session::login(&r.app, "carol").await;
        for form in DROPS {
            save(r, &carol, form).await;
        }
        let (config, _) = r.f.repo.remote.get_repo_config().await.unwrap();
        assert_eq!(config.workflow_states.len() == 2, dropped);
        assert_eq!(config.issue_priorities.len() == 1, dropped);
        assert_eq!(config.issue_kinds.len() == 1, dropped);
    }
}
