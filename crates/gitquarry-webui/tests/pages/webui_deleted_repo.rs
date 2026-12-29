//! A soft-deleted repo on the web: gone for everyone, its owner included, as
//! it is over git and the API, except for the admin who may still restore it
//! and the section of its settings an owner restores it from.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::{merge_request, repo};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{PASSWORD, Page, Session, Work, ctx};
use std::sync::Arc;

struct Instance {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    app: axum::Router,
    repo: ResolvedRepo,
}

impl Instance {
    /// `alice/proj`, public, with the open merge request 1, and an admin `root`.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(ctx(dir.path()));
        gitquarry_test_support::user(&ctx, "alice", false).await;
        gitquarry_test_support::user(&ctx, "root", true).await;
        let repo = repo::create(
            &ctx,
            "alice/proj",
            None,
            Some(owner(&ctx, "alice").await),
            Some("a described repo".to_string()),
            Visibility::Public,
        )
        .await
        .unwrap()
        .unwrap();
        let work = Work::new().await;
        work.commit(&[("README.md", "# Readme of the repo\n")], "first").await;
        gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
        work.commit(&[("key.txt", "new\n")], "second").await;
        work.push(&repo, "refs/heads/main").await;
        let new = merge_request::NewMergeRequest {
            source_repo: &repo.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "Rotate the signing key",
            description: "",
            author: "alice",
        };
        merge_request::create(&ctx, &repo, new, Locale::En).await.unwrap();
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        Self {
            _dir: dir,
            ctx,
            app,
            repo,
        }
    }

    async fn delete(&self) {
        repo::delete(&self.ctx, &self.repo, "alice/proj").await.unwrap();
    }

    /// Logs in a new user `name` holding `permission` on the repo.
    async fn member(&self, name: &str, permission: Permission) -> Session {
        gitquarry_test_support::user(&self.ctx, name, false).await;
        let _ = repo::set_permission(&self.ctx, &self.repo.uid, name, Some(permission), Locale::En)
            .await
            .unwrap();
        Session::login(&self.app, name).await
    }

    async fn upload_asset(&self, session: &Session, tag: &str) -> Page {
        let boundary = "gq-test-boundary";
        let field = |name: &str, value: &str| {
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
        };
        let body = [
            field("csrf", &session.csrf),
            field("tag", tag),
            field("file\"; filename=\"a.bin", "bytes"),
            format!("--{boundary}--\r\n"),
        ]
        .concat();
        let request = Request::post("/_releases/asset_upload/alice/proj")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header(header::COOKIE, &session.cookie)
            .body(Body::from(body))
            .unwrap();
        gitquarry_test_support::send(&self.app, request).await
    }
}

async fn owner(ctx: &AppContext, username: &str) -> OwnerRef {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    OwnerRef::User(user.unwrap().uid)
}

#[tokio::test]
async fn a_deleted_public_repo_answers_404_on_every_read() {
    let gq = Instance::new().await;
    let paths = [
        "/alice/proj",
        "/alice/proj?view=tree",
        "/alice/proj?view=log",
        "/alice/proj?view=merges",
        "/alice/proj?view=merge&number=1",
        "/alice/proj/blob/main/README.md",
        "/_raw/plain/alice/proj?path=README.md",
        "/_raw/plain/alice/proj/refs/heads/main/README.md",
        "/_raw/snapshot/alice/proj",
        "/_raw/atom/alice/proj",
    ];
    for path in paths {
        let page = Session::get_as(&gq.app, path, None).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}: {}", page.body);
    }

    gq.delete().await;
    let alice = Session::login(&gq.app, "alice").await;
    for cookie in [None, Some(alice.cookie.as_str())] {
        for path in paths {
            let page = Session::get_as(&gq.app, path, cookie).await;
            assert_eq!(page.status, StatusCode::NOT_FOUND, "GET {path}: {}", page.body);
        }
    }
    // A login redirect would tell it from a repo that was never there.
    let settings = Session::get_as(&gq.app, "/alice/proj?view=settings", None).await;
    assert_eq!(settings.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_admin_still_reaches_a_deleted_repo_to_restore_it() {
    let gq = Instance::new().await;
    gq.delete().await;
    let root = Session::login(&gq.app, "root").await;
    for path in ["/alice/proj", "/alice/proj?view=settings_danger_zone"] {
        let page = root.get(&gq.app, path).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}: {}", page.body);
    }
}

#[tokio::test]
async fn no_listing_names_a_deleted_repo() {
    let gq = Instance::new().await;
    let alice = Session::login(&gq.app, "alice").await;
    let starred = alice
        .post(
            &gq.app,
            "/_account/favorites",
            &[("star_action", "toggle_star"), ("repo", "alice/proj")],
        )
        .await;
    assert!(starred.status.is_success(), "{}", starred.body);
    let (mut user, etag) = access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "alice")
        .await
        .map(|(user, etag)| (user.unwrap(), etag))
        .unwrap();
    user.favorites_public = true;
    let _ = access::put_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();

    // The index caches its candidates, so reading it first is what leaves the
    // repo named there after the deletion.
    let paths = ["/", "/_profile/alice", "/_profile/alice/favorites"];
    for path in paths {
        let page = Session::get_as(&gq.app, path, None).await;
        assert!(page.body.contains("alice/proj"), "GET {path}: {}", page.body);
    }
    gq.delete().await;
    for path in paths {
        let page = Session::get_as(&gq.app, path, None).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}");
        assert!(!page.body.contains("alice/proj"), "GET {path}: {}", page.body);
    }
    for path in ["/_repos", "/_account/favorites"] {
        let own = alice.get(&gq.app, path).await;
        assert_eq!(own.status, StatusCode::OK, "GET {path}");
        assert!(!own.body.contains("alice/proj"), "GET {path}: {}", own.body);
    }

    repo::restore(&gq.ctx, &gq.repo).await.unwrap();
    let favorites = alice.get(&gq.app, "/_account/favorites").await;
    assert!(favorites.body.contains("alice/proj"), "{}", favorites.body);
}

#[tokio::test]
async fn a_fork_stops_naming_its_deleted_source() {
    let gq = Instance::new().await;
    let root = owner(&gq.ctx, "root").await;
    repo::fork(&gq.ctx, &gq.repo, "root/copy", None, root, "root", Locale::En)
        .await
        .unwrap()
        .unwrap();
    let page = Session::get_as(&gq.app, "/root/copy", None).await;
    assert!(page.body.contains("alice/proj"), "{}", page.body);

    gq.delete().await;
    let page = Session::get_as(&gq.app, "/root/copy", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("alice/proj"), "{}", page.body);
}

/// Every form but the asset upload that a `Developer` may submit on a live
/// repo, by route. `v1` has a release with the asset `a.bin`, `v2` is a bare
/// tag.
fn developer_writes(uid: &str) -> Vec<(&'static str, Vec<(&'static str, &str)>)> {
    let repo_uid = ("repo_uid", uid);
    let number = ("number", "1");
    vec![
        ("/_tags/create", vec![("tag", "v3"), ("source", "main")]),
        ("/_tags/delete", vec![("tag", "v2")]),
        ("/_branches/delete", vec![("branch", "feature")]),
        ("/_releases/create", vec![("tag", "v2"), ("title", "Second")]),
        ("/_releases/generate_notes", vec![("tag", "v2")]),
        ("/_releases/edit", vec![("tag", "v1"), ("title", "Renamed")]),
        ("/_releases/asset_delete", vec![("tag", "v1"), ("filename", "a.bin")]),
        ("/_releases/delete", vec![("tag", "v1")]),
        (
            "/_merges/create",
            vec![
                repo_uid,
                ("source_branch", "feature"),
                ("target_branch", "main"),
                ("title", "Again"),
            ],
        ),
        ("/_merges/comment", vec![repo_uid, number, ("body", "hi")]),
        ("/_merges/edit_metadata", vec![repo_uid, number, ("title", "Renamed")]),
        ("/_merges/close", vec![repo_uid, number]),
        ("/_merges/merge", vec![repo_uid, number]),
    ]
}

#[tokio::test]
async fn a_developer_cannot_write_to_a_deleted_repo() {
    let gq = Instance::new().await;
    let bob = gq.member("bob", Permission::Developer).await;
    let uid = gq.repo.uid.to_string();
    let setup: &[(&str, &[(&str, &str)])] = &[
        ("/_tags/create", &[("tag", "v1"), ("source", "main")]),
        ("/_tags/create", &[("tag", "v2"), ("source", "main")]),
        ("/_releases/create", &[("tag", "v1"), ("title", "First")]),
    ];
    for (route, fields) in setup {
        let page = bob.post(&gq.app, &format!("{route}/alice/proj"), fields).await;
        assert!(!page.status.is_client_error(), "POST {route}: {}", page.body);
    }
    let asset = gq.upload_asset(&bob, "v1").await;
    assert_eq!(asset.status, StatusCode::SEE_OTHER, "{}", asset.body);
    let (before, _etag) = gq.repo.remote.get_manifest().await.unwrap();
    assert!(before.refs.contains_key("refs/tags/v2"));

    gq.delete().await;
    for (route, fields) in developer_writes(&uid) {
        let page = bob.post(&gq.app, &format!("{route}/alice/proj"), &fields).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "POST {route}: {}", page.body);
    }
    let asset = gq.upload_asset(&bob, "v1").await;
    assert_eq!(asset.status, StatusCode::NOT_FOUND, "{}", asset.body);

    let (after, _etag) = gq.repo.remote.get_manifest().await.unwrap();
    assert_eq!(after.refs, before.refs);
    repo::restore(&gq.ctx, &gq.repo).await.unwrap();
    let release = bob.get(&gq.app, "/alice/proj?view=release&tag=v1").await;
    assert_eq!(release.status, StatusCode::OK, "{}", release.body);
    assert!(
        release.body.contains("First") && release.body.contains("a.bin"),
        "{}",
        release.body
    );
    let tag = bob.post(&gq.app, "/_tags/delete/alice/proj", &[("tag", "v2")]).await;
    assert!(!tag.status.is_client_error(), "{}", tag.body);
    let (restored, _etag) = gq.repo.remote.get_manifest().await.unwrap();
    assert!(!restored.refs.contains_key("refs/tags/v2"));
}

#[tokio::test]
async fn an_owner_can_only_restore_a_deleted_repo_from_its_settings() {
    let gq = Instance::new().await;
    let carol = gq.member("carol", Permission::Owner).await;
    let maria = gq.member("maria", Permission::Maintainer).await;
    let mallory = gq.member("mallory", Permission::Guest).await;
    gq.delete().await;

    let saves: &[&[(&str, &str)]] = &[
        &[("conf_action", "set_topics"), ("topics", "changed")],
        &[("visibility", "private"), ("description", "changed")],
        &[("conf_action", "set_perm"), ("username", "root"), ("perm", "reporter")],
        &[("conf_action", "delete_repo"), ("confirm_name", "alice/proj")],
    ];
    for fields in saves {
        let page = carol.post(&gq.app, "/alice/proj", fields).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{fields:?}: {}", page.body);
    }
    let (config, _etag) = gq.repo.remote.get_repo_config().await.unwrap();
    assert!(config.topics.is_empty());
    assert_eq!(config.description.as_deref(), Some("a described repo"));
    let webhooks = carol.get(&gq.app, "/alice/proj?view=settings_webhooks").await;
    assert_eq!(webhooks.status, StatusCode::NOT_FOUND, "{}", webhooks.body);

    // Where the restore is confirmed, with nothing on it that only an admin may
    // do, before a refused restore and after it.
    let refused = carol
        .post(&gq.app, "/alice/proj", &[("conf_action", "restore_repo")])
        .await;
    assert!(refused.body.contains("flash-err"), "{}", refused.body);
    let mut pages = vec![refused];
    for view in ["settings", "settings_danger_zone"] {
        let path = format!("/alice/proj?view={view}");
        pages.push(carol.get(&gq.app, &path).await);
        for cookie in [None, Some(mallory.cookie.as_str()), Some(maria.cookie.as_str())] {
            let page = Session::get_as(&gq.app, &path, cookie).await;
            assert_eq!(page.status, StatusCode::NOT_FOUND, "GET {path}: {}", page.body);
        }
    }
    for page in pages {
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(page.body.contains(r#"value="restore_repo""#), "{}", page.body);
        assert!(!page.body.contains(r#"value="purge_repo""#), "{}", page.body);
    }

    let restored = carol
        .post(
            &gq.app,
            "/alice/proj",
            &[("conf_action", "restore_repo"), ("reauth", PASSWORD)],
        )
        .await;
    assert_eq!(restored.status, StatusCode::SEE_OTHER, "{}", restored.body);
    for path in [restored.location(), "/alice/proj?view=settings_webhooks"] {
        let page = carol.get(&gq.app, path).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}: {}", page.body);
    }
}

/// Nothing else names it to them once it is gone.
#[tokio::test]
async fn an_owner_finds_the_repo_they_may_restore_and_nobody_else_does() {
    const LINK: &str = r#"href="/alice/proj?view=settings_danger_zone""#;
    let gq = Instance::new().await;
    let alice = Session::login(&gq.app, "alice").await;
    let carol = gq.member("carol", Permission::Owner).await;
    let maria = gq.member("maria", Permission::Maintainer).await;
    gitquarry_test_support::user(&gq.ctx, "mallory", false).await;
    let mallory = Session::login(&gq.app, "mallory").await;
    let dashboard = alice.get(&gq.app, "/_repos").await;
    assert!(
        dashboard.body.contains(r#"href="/_repos?tab=deleted""#),
        "{}",
        dashboard.body
    );
    let deleted = async |session: &Session| session.get(&gq.app, "/_repos?tab=deleted").await.body;
    assert!(!deleted(&alice).await.contains(LINK));

    gq.delete().await;
    for owner in [&alice, &carol] {
        let html = deleted(owner).await;
        assert!(html.contains(LINK) && html.contains("purged in 30 days"), "{html}");
        let page = owner.get(&gq.app, "/alice/proj?view=settings_danger_zone").await;
        assert!(page.body.contains(r#"value="restore_repo""#), "{}", page.body);
    }
    for other in [&maria, &mallory] {
        let html = deleted(other).await;
        assert!(!html.contains("alice/proj"), "{html}");
    }

    repo::restore(&gq.ctx, &gq.repo).await.unwrap();
    assert!(!deleted(&alice).await.contains(LINK));
}

#[tokio::test]
async fn an_admin_restores_a_deleted_repo() {
    let gq = Instance::new().await;
    gq.delete().await;
    let root = Session::login(&gq.app, "root").await;
    let restored = root
        .post(
            &gq.app,
            "/alice/proj",
            &[("conf_action", "restore_repo"), ("reauth", PASSWORD)],
        )
        .await;
    assert_eq!(restored.status, StatusCode::SEE_OTHER, "{}", restored.body);
    let page = Session::get_as(&gq.app, "/alice/proj", None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

const DELETED: &str = "is deleted: restore it first";

/// An admin sees the repo's page, so they are told why instead of a 404.
#[tokio::test]
async fn an_admin_cannot_write_to_a_deleted_repo_either() {
    let gq = Instance::new().await;
    // Being an admin gives no write permission, and without it every write
    // would be refused for that instead.
    let _ = repo::set_permission(&gq.ctx, &gq.repo.uid, "root", Some(Permission::Owner), Locale::En)
        .await
        .unwrap();
    let root = Session::login(&gq.app, "root").await;
    for tag in ["v1", "v2"] {
        let page = root
            .post(&gq.app, "/_tags/create/alice/proj", &[("tag", tag), ("source", "main")])
            .await;
        assert!(!page.status.is_client_error(), "{}", page.body);
    }
    gq.delete().await;
    let (refs, _etag) = gq.repo.remote.get_manifest().await.unwrap();
    let (config, _etag) = gq.repo.remote.get_repo_config().await.unwrap();

    let uid = gq.repo.uid.to_string();
    let mut writes = developer_writes(&uid);
    writes.push(("/_watch", vec![]));
    writes.push(("/_fork", vec![("namespace", "root"), ("name", "copy")]));
    for (route, fields) in writes {
        let page = root.post(&gq.app, &format!("{route}/alice/proj"), &fields).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "POST {route}: {}", page.body);
        assert!(page.body.contains(DELETED), "POST {route}: {}", page.body);
    }
    let asset = gq.upload_asset(&root, "v1").await;
    assert_eq!(asset.status, StatusCode::BAD_REQUEST, "{}", asset.body);
    let star = [("star_action", "toggle_star"), ("repo", "alice/proj")];
    let starred = root.post(&gq.app, "/_account/favorites", &star).await;
    assert_eq!(starred.status, StatusCode::BAD_REQUEST, "{}", starred.body);

    let saves: &[&[(&str, &str)]] = &[
        &[("conf_action", "set_topics"), ("topics", "changed")],
        &[("visibility", "private"), ("description", "changed")],
        &[("conf_action", "set_perm"), ("username", "alice"), ("perm", "reporter")],
        &[("conf_action", "delete_repo"), ("confirm_name", "alice/proj")],
    ];
    for fields in saves {
        let page = root.post(&gq.app, "/alice/proj", fields).await;
        assert!(page.body.contains(DELETED), "{fields:?}: {}", page.body);
    }

    let (refs_after, _etag) = gq.repo.remote.get_manifest().await.unwrap();
    assert_eq!(refs_after.refs, refs.refs);
    let (after, _etag) = gq.repo.remote.get_repo_config().await.unwrap();
    assert_eq!(after.description, config.description);
    assert_eq!(after.topics, config.topics);
    assert_eq!(after.deleted_at, config.deleted_at);
    assert_eq!(
        (after.star_count, after.watcher_count, after.fork_count),
        (config.star_count, config.watcher_count, config.fork_count)
    );
    assert!(gq.ctx.resolve_repo("root/copy").await.unwrap().is_none());
}

#[tokio::test]
async fn a_deleted_template_cannot_be_copied() {
    let gq = Instance::new().await;
    let (mut config, etag) = gq.repo.remote.get_repo_config().await.unwrap();
    config.is_template = true;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        gq.ctx.backend().as_ref(),
        gq.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &gq.ctx.cipher,
    )
    .await
    .unwrap();
    let root = Session::login(&gq.app, "root").await;
    let form = [("namespace", "root"), ("name", "copy"), ("template", "alice/proj")];

    gq.delete().await;
    let page = root.post(&gq.app, "/_new", &form).await;
    assert!(page.body.contains(DELETED), "{}", page.body);
    assert!(gq.ctx.resolve_repo("root/copy").await.unwrap().is_none());

    repo::restore(&gq.ctx, &gq.repo).await.unwrap();
    let page = root.post(&gq.app, "/_new", &form).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
}

/// The only write left to an admin besides the restore.
#[tokio::test]
async fn an_admin_still_purges_a_deleted_repo() {
    let gq = Instance::new().await;
    gq.delete().await;
    let root = Session::login(&gq.app, "root").await;
    let purge = [
        ("conf_action", "purge_repo"),
        ("confirm_name", "alice/proj"),
        ("reauth", PASSWORD),
    ];
    let page = root.post(&gq.app, "/alice/proj", &purge).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("alice/proj").await.unwrap().is_none());
}

/// The list is the user's own, but the repo has to come back as it was.
#[tokio::test]
async fn dropping_a_star_or_a_watch_leaves_a_deleted_repo_untouched() {
    let gq = Instance::new().await;
    let alice = Session::login(&gq.app, "alice").await;
    let star = [("star_action", "toggle_star"), ("repo", "alice/proj")];
    let toggle = async || {
        let starred = alice.post(&gq.app, "/_account/favorites", &star).await;
        assert!(!starred.status.is_client_error(), "{}", starred.body);
        let watched = alice.post(&gq.app, "/_watch/alice/proj", &[]).await;
        assert!(!watched.status.is_client_error(), "{}", watched.body);
        let (user, _etag) = access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "alice")
            .await
            .unwrap();
        let user = user.unwrap();
        (user.starred.len(), user.watched.len())
    };
    assert_eq!(toggle().await, (1, 1));
    gq.delete().await;
    let (before, etag) = gq.repo.remote.get_repo_config().await.unwrap();
    assert_eq!((before.star_count, before.watcher_count), (1, 1));

    assert_eq!(toggle().await, (0, 0));
    let (after, etag_after) = gq.repo.remote.get_repo_config().await.unwrap();
    assert_eq!((after.star_count, after.watcher_count), (1, 1));
    assert_eq!(etag_after, etag);
}
