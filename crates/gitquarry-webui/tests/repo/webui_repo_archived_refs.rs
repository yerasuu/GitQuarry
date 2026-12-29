//! An archived repo on the refs tab and in the default branch setting: neither
//! its tags, its branches nor its default branch change from the web.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{PASSWORD, Page, Session, Work, ctx, git};
use std::sync::Arc;

const REFUSAL: &str = "the repo is archived and read-only: unarchive it first";

struct Repo {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    resolved: ResolvedRepo,
    app: axum::Router,
}

/// Public `team/proj`: the branches `main` (the default one) and `side`, the tag `v1`.
async fn repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "hi\n")], "init").await;
    git(work.path(), &["branch", "side"]).await;
    git(work.path(), &["tag", "v1"]).await;
    work.push(&resolved, "refs/heads/main").await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    Repo {
        _dir: dir,
        ctx,
        resolved,
        app,
    }
}

impl Repo {
    async fn member(&self, name: &str, permission: Permission) -> Session {
        gitquarry_test_support::user(&self.ctx, name, false).await;
        let _ = repo::set_permission(&self.ctx, &self.resolved.uid, name, Some(permission), Locale::En)
            .await
            .unwrap();
        Session::login(&self.app, name).await
    }

    /// As `style/app.js` sends a `data-async` form.
    async fn post_async(&self, session: &Session, path: &str, fields: &[(&str, &str)]) -> Page {
        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("csrf", &session.csrf)
            .extend_pairs(fields)
            .finish();
        let request = Request::post(path)
            .header(header::COOKIE, &session.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("x-gq-async", "1")
            .body(Body::from(form))
            .unwrap();
        gitquarry_test_support::send(&self.app, request).await
    }
}

/// Each form that changes a ref, valid or not: an archived repo refuses it
/// before anything else about it is looked at.
const FORMS: [(&str, &[(&str, &str)]); 7] = [
    ("/_tags/create/team/proj", &[("tag", "v2"), ("source", "main")]),
    ("/_tags/create/team/proj", &[("tag", "v1"), ("source", "main")]),
    ("/_tags/delete/team/proj", &[("tag", "v1")]),
    ("/_tags/delete/team/proj", &[("tag", "missing")]),
    ("/_branches/delete/team/proj", &[("branch", "side")]),
    ("/_branches/delete/team/proj", &[("branch", "main")]),
    (
        "/team/proj",
        &[("conf_action", "set_default_branch"), ("branch", "side")],
    ),
];

#[tokio::test]
async fn an_archived_repo_refuses_every_change_to_its_refs_from_the_web() {
    let r = repo().await;
    let alice = r.member("alice", Permission::Owner).await;
    let reporter = r.member("rita", Permission::Reporter).await;
    let before = r.resolved.remote.get_manifest().await.unwrap().0;
    gitquarry_test_support::set_archived(&r.ctx, &r.resolved, true).await;

    let mut wrong = Vec::new();
    for (path, fields) in FORMS {
        for page in [
            alice.post(&r.app, path, fields).await,
            r.post_async(&alice, path, fields).await,
        ] {
            if page.status != StatusCode::FORBIDDEN || !page.body.contains(REFUSAL) {
                wrong.push(format!("{path} {fields:?}: {}", page.status));
            }
        }
        let page = reporter.post(&r.app, path, fields).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{path}: {}", page.body);
    }
    assert!(wrong.is_empty(), "not refused as archived: {wrong:#?}");
    let after = r.resolved.remote.get_manifest().await.unwrap().0;
    assert_eq!((after.refs, after.head), (before.refs, before.head));
}

#[tokio::test]
async fn an_archived_repo_shows_no_form_that_changes_its_refs() {
    let r = repo().await;
    let alice = r.member("alice", Permission::Owner).await;
    // Only an instance admin opens the page of the setting.
    gitquarry_test_support::user(&r.ctx, "root", true).await;
    let root = Session::login(&r.app, "root").await;
    let pages = async || {
        let refs = alice.get(&r.app, "/team/proj?view=refs").await.body;
        let setting = root.get(&r.app, "/team/proj?view=settings_default_branch").await.body;
        (refs, setting)
    };
    let offered = |(refs, setting): &(String, String)| {
        [
            refs.contains(r#"action="/_tags/create/"#),
            refs.contains(r#"action="/_tags/delete/"#),
            refs.contains(r#"action="/_branches/delete/"#),
            setting.contains(r#"value="set_default_branch""#),
        ]
    };
    assert_eq!(offered(&pages().await), [true; 4]);

    gitquarry_test_support::set_archived(&r.ctx, &r.resolved, true).await;
    let shown = pages().await;
    assert_eq!(offered(&shown), [false; 4]);
    let (refs, setting) = shown;
    assert!(refs.contains("side") && refs.contains("v1"), "{refs}");
    assert!(setting.contains("<code>main</code>"), "{setting}");
    assert!(setting.contains(REFUSAL), "{setting}");
}

#[tokio::test]
async fn an_unarchived_repo_takes_changes_to_its_refs_again() {
    let r = repo().await;
    let alice = r.member("alice", Permission::Owner).await;
    gitquarry_test_support::set_archived(&r.ctx, &r.resolved, true).await;
    let unarchive = [("visibility", "public"), ("reauth", PASSWORD)];
    let saved = alice.post(&r.app, "/team/proj", &unarchive).await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert!(!r.resolved.remote.get_repo_config().await.unwrap().0.archived);

    for (path, fields) in [
        ("/_tags/create/team/proj", &[("tag", "v2"), ("source", "main")][..]),
        ("/_tags/delete/team/proj", &[("tag", "v1")]),
        (
            "/team/proj",
            &[("conf_action", "set_default_branch"), ("branch", "side")],
        ),
        ("/_branches/delete/team/proj", &[("branch", "main")]),
    ] {
        let page = alice.post(&r.app, path, fields).await;
        assert!(!page.status.is_client_error(), "{path}: {}", page.body);
    }
    let manifest = r.resolved.remote.get_manifest().await.unwrap().0;
    let names: Vec<_> = manifest.refs.keys().map(String::as_str).collect();
    assert_eq!(names, ["refs/heads/side", "refs/tags/v2"]);
    assert_eq!(manifest.head.as_deref(), Some("refs/heads/side"));
}
