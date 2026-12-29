//! A write of the web UI whose upload takes long, with what lets it through
//! taken away by another process after every check of it: nothing of it is
//! published.

use super::webui_api_late_body::{World, world};
use super::webui_late_upload::{Loss, lose, new_carol};
use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::domain::{merge_request, repo};
use gitquarry_core::storage::remote::{TrashCause, TrashStatus};
use gitquarry_core::storage::{Backend, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::leaving_client::HeldWrite;
use gitquarry_test_support::namespaces::{group_of, set_role};
use gitquarry_test_support::{Page, Session, ctx};
use std::path::Path;
use std::sync::Arc;

const LOSSES: [Loss; 5] = [
    Loss::Nothing,
    Loss::Session,
    Loss::Account,
    Loss::Successor,
    Loss::Grant,
];

/// The web UI of a server with its caches over `backend`, which has the bucket of `w`.
fn app_over(w: &World, dir: &Path, backend: Arc<dyn Backend>) -> axum::Router {
    gitquarry_webui::webui::router(Arc::new(AppContext {
        backend: Arc::new(s3db::CachedBackend::new(backend, s3db::CacheConfig::default())),
        cipher: Arc::clone(&w.elsewhere.cipher),
        ..ctx(dir)
    }))
}

/// `fields` posted by `username`, with `first` done while the pack they need is stored.
async fn post_while_storing(
    w: &World,
    username: &str,
    path: &str,
    fields: &[(&str, &str)],
    first: impl Future<Output = ()>,
) -> Page {
    let dir = tempfile::tempdir().unwrap();
    let held = HeldWrite::over(w.elsewhere.backend());
    let app = app_over(w, dir.path(), held.clone());
    let session = Session::login(&app, username).await;
    held.arm(".idx");
    let mut post = std::pin::pin!(session.post(&app, path, fields));
    tokio::select! {
        page = &mut post => panic!("answered before its pack was stored: {}: {}", page.status, page.body),
        () = held.reached() => {}
    }
    first.await;
    held.let_go();
    post.await
}

/// `fields` posted by carol, who loses `loss` right before the refs are first
/// looked at, which is after everything she is checked for.
async fn post_before_refs(w: &Arc<World>, path: &str, fields: &[(&str, &str)], loss: Loss) -> Page {
    let world = Arc::clone(w);
    let refs = format!("repos/{}/refs.json", w.proj.uid);
    post_until(
        w,
        (Before::Get, refs),
        path,
        fields,
        async move { lose(&world, loss).await },
    )
    .await
}

/// `fields` posted by carol, with `first` done right before `call` on the key.
async fn post_until(
    w: &World,
    (call, key): (Before, String),
    path: &str,
    fields: &[(&str, &str)],
    first: impl Future<Output = ()> + Send + 'static,
) -> Page {
    let dir = tempfile::tempdir().unwrap();
    let racing = Arc::new(Interrupted::new(w.elsewhere.backend(), call, key, first));
    let app = app_over(w, dir.path(), racing.clone());
    let session = Session::login(&app, "carol").await;
    let page = session.post(&app, path, fields).await;
    assert!(racing.happened().await);
    page
}

fn assert_judged(page: &Page, loss: Loss, published: bool) {
    let allowed = loss == Loss::Nothing;
    assert_eq!(published, allowed, "{loss:?}: {}: {}", page.status, page.body);
    let expected = if allowed {
        StatusCode::SEE_OTHER
    } else {
        StatusCode::FORBIDDEN
    };
    assert_eq!(page.status, expected, "{loss:?}: {}", page.body);
    assert_eq!(
        page.body.contains("nothing was written"),
        !allowed,
        "{loss:?}: {}",
        page.body
    );
}

async fn reference(w: &World, name: &str) -> Option<String> {
    let (manifest, _) = w.proj.remote.get_manifest().await.unwrap();
    manifest.refs.get(name).cloned()
}

#[tokio::test]
async fn a_merge_lands_only_if_it_still_may_once_its_pack_is_stored() {
    for loss in LOSSES {
        let w = world().await;
        new_carol(&w).await;
        let new = merge_request::NewMergeRequest {
            source_repo: &w.proj.uid,
            source_branch: "topic",
            target_branch: "main",
            title: "Land it",
            description: "",
            author: "carol",
        };
        merge_request::create(&w.elsewhere, &w.proj, new, Locale::En)
            .await
            .unwrap();
        let main = reference(&w, "refs/heads/main").await;

        let fields = [
            ("repo_uid", w.proj.uid.as_str()),
            ("number", "1"),
            ("strategy", "Merge"),
        ];
        let page = post_while_storing(&w, "carol", "/_merges/merge/alice/proj", &fields, lose(&w, loss)).await;

        assert_judged(&page, loss, reference(&w, "refs/heads/main").await != main);
    }
}

#[tokio::test]
async fn a_tag_is_made_only_if_it_still_may() {
    for loss in LOSSES {
        let w = Arc::new(world().await);
        new_carol(&w).await;

        let fields = [("tag", "v2"), ("source", "main")];
        let page = post_before_refs(&w, "/_tags/create/alice/proj", &fields, loss).await;

        assert_judged(&page, loss, reference(&w, "refs/tags/v2").await.is_some());
    }
}

#[tokio::test]
async fn a_branch_is_deleted_only_if_it_still_may_be() {
    for loss in LOSSES {
        let w = Arc::new(world().await);
        new_carol(&w).await;

        let page = post_before_refs(&w, "/_branches/delete/alice/proj", &[("branch", "topic")], loss).await;

        assert_judged(&page, loss, reference(&w, "refs/heads/topic").await.is_none());
    }
}

#[tokio::test]
async fn a_fork_appears_only_if_it_still_may_once_it_is_copied() {
    for loss in [Loss::Nothing, Loss::Session, Loss::Account, Loss::Successor] {
        let w = world().await;
        new_carol(&w).await;

        let fields = [("namespace", "carol"), ("name", "copy")];
        let page = post_while_storing(&w, "carol", "/_fork/alice/proj", &fields, lose(&w, loss)).await;

        let made = w.elsewhere.resolve_repo("carol/copy").await.unwrap();
        assert_judged(&page, loss, made.is_some());
    }
}

#[tokio::test]
async fn a_repo_from_a_template_appears_only_if_it_still_may_once_it_is_copied() {
    for loss in [Loss::Nothing, Loss::Session] {
        let w = world().await;
        let (mut config, etag) = w.proj.remote.get_repo_config().await.unwrap();
        config.is_template = true;
        let backend = w.elsewhere.backend();
        let _ = settings::put_repo_config(
            backend.as_ref(),
            w.proj.uid.as_str(),
            &config,
            etag.as_deref(),
            &w.elsewhere.cipher,
        )
        .await
        .unwrap();
        let lose = async {
            if loss == Loss::Session {
                let _ = accounts::set_password(&w.elsewhere, "root", Some("another long password"), Locale::En)
                    .await
                    .unwrap();
            }
        };

        let fields = [("namespace", "alice"), ("name", "made"), ("template", "alice/proj")];
        let page = post_while_storing(&w, "root", "/_new", &fields, lose).await;

        let made = w.elsewhere.resolve_repo("alice/made").await.unwrap();
        assert_judged(&page, loss, made.is_some());
    }
}

/// As a fork: the copy shows a repo carol may no longer see, or in a group she no
/// longer owns.
#[tokio::test]
async fn a_template_copy_appears_only_if_its_maker_still_sees_it_and_owns_the_group() {
    for loses in ["nothing", "the repo", "the group"] {
        let w = world().await;
        new_carol(&w).await;
        let ctx = &w.elsewhere;
        let (mut config, etag) = w.proj.remote.get_repo_config().await.unwrap();
        config.is_template = true;
        let backend = ctx.backend();
        let stored = settings::put_repo_config(
            backend.as_ref(),
            w.proj.uid.as_str(),
            &config,
            etag.as_deref(),
            &ctx.cipher,
        );
        let _ = stored.await.unwrap();
        let (alice, _) = gitquarry_core::auth::access::get_user(backend.as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap();
        let team = group_of(ctx, &alice.unwrap().uid, "team", None).await;
        set_role(ctx, &team, "carol", Some("owner")).await;
        let lose = async {
            match loses {
                "the repo" => {
                    let guest = Some(gitquarry_core::auth::entities::Permission::Guest);
                    let _ = repo::set_permission(ctx, &w.proj.uid, "carol", guest, Locale::En)
                        .await
                        .unwrap();
                }
                "the group" => set_role(ctx, &team, "carol", Some("maintainer")).await,
                _ => {}
            }
        };

        let fields = [("namespace", "team"), ("name", "made"), ("template", "alice/proj")];
        let page = post_while_storing(&w, "carol", "/_new", &fields, lose).await;

        let made = ctx.resolve_repo("team/made").await.unwrap().is_some();
        assert_eq!(made, loses == "nothing", "{loses}: {}: {}", page.status, page.body);
        assert_eq!(page.status.is_redirection(), made, "{loses}: {}", page.body);
    }
}

/// A setting that moves a ref, for which carol has to be a maintainer.
#[tokio::test]
async fn the_default_branch_changes_only_if_it_still_may() {
    for loss in [Loss::Nothing, Loss::Session, Loss::Grant] {
        let w = Arc::new(world().await);
        new_carol(&w).await;
        let maintainer = Some(gitquarry_core::auth::entities::Permission::Maintainer);
        let _ = repo::set_permission(&w.elsewhere, &w.proj.uid, "carol", maintainer, Locale::En)
            .await
            .unwrap();

        let fields = [("conf_action", "set_default_branch"), ("branch", "topic")];
        let page = post_before_refs(&w, "/alice/proj", &fields, loss).await;

        let (manifest, _) = w.proj.remote.get_manifest().await.unwrap();
        let changed = manifest.head.as_deref() == Some("refs/heads/topic");
        assert_eq!(changed, loss == Loss::Nothing, "{loss:?}");
        let refused = page.status == StatusCode::FORBIDDEN && page.body.contains("nothing was written");
        assert_eq!(refused, !changed, "{loss:?}: {}: {}", page.status, page.body);
    }
}

async fn archive(w: &World) {
    let (mut config, etag) = w.proj.remote.get_repo_config().await.unwrap();
    config.archived = true;
    let backend = w.elsewhere.backend();
    let _ = settings::put_repo_config(
        backend.as_ref(),
        w.proj.uid.as_str(),
        &config,
        etag.as_deref(),
        &w.elsewhere.cipher,
    )
    .await
    .unwrap();
}

/// The answer is the one for a repo that was archived from the start.
#[tokio::test]
async fn a_repo_archived_during_a_write_refuses_it_as_one_archived_before() {
    let writes: [(&str, &[(&str, &str)]); 4] = [
        ("/_tags/create/alice/proj", &[("tag", "v2"), ("source", "main")]),
        ("/_tags/delete/alice/proj", &[("tag", "bare")]),
        ("/_branches/delete/alice/proj", &[("branch", "topic")]),
        (
            "/alice/proj",
            &[("conf_action", "set_default_branch"), ("branch", "topic")],
        ),
    ];
    for (path, fields) in writes {
        let w = Arc::new(world().await);
        new_carol(&w).await;
        let maintainer = Some(gitquarry_core::auth::entities::Permission::Maintainer);
        let _ = repo::set_permission(&w.elsewhere, &w.proj.uid, "carol", maintainer, Locale::En)
            .await
            .unwrap();
        // `v1` has a release, which keeps it by itself.
        let (mut stored, etag) = w.proj.remote.get_manifest().await.unwrap();
        let main = stored.refs["refs/heads/main"].clone();
        stored.refs.insert("refs/tags/bare".to_string(), main);
        let _ = w.proj.remote.put_manifest(&stored, etag.as_deref()).await.unwrap();
        let world = Arc::clone(&w);
        let refs = format!("repos/{}/refs.json", w.proj.uid);
        let during = post_until(
            &w,
            (Before::Get, refs),
            path,
            fields,
            async move { archive(&world).await },
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let app = app_over(&w, dir.path(), w.elsewhere.backend());
        let after = Session::login(&app, "carol").await.post(&app, path, fields).await;

        for page in [during, after] {
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{path}: {}", page.body);
            let told = page.body.contains("the repo is archived and read-only");
            assert!(told, "{path}: {}", page.body);
        }
        let (left, _) = w.proj.remote.get_manifest().await.unwrap();
        assert_eq!((left.refs, left.head), (stored.refs, stored.head), "{path}");
    }
}

/// A record left `Restoring` could not be purged.
#[tokio::test]
async fn a_trashed_release_stays_in_the_trash_if_its_repo_is_archived_during_the_restore() {
    let w = Arc::new(world().await);
    new_carol(&w).await;
    let maintainer = Some(gitquarry_core::auth::entities::Permission::Maintainer);
    let _ = repo::set_permission(&w.elsewhere, &w.proj.uid, "carol", maintainer, Locale::En)
        .await
        .unwrap();
    let cause = TrashCause {
        deleted_by: "alice",
        reason: "test",
        origin: "",
    };
    let id = w.proj.remote.trash_release("v1", cause).await.unwrap();
    let keys = s3db::list_all_keys(w.elsewhere.backend().as_ref(), "").await.unwrap();
    let record = keys
        .into_iter()
        .find(|key| key.contains("/release-trash/") && key.contains(id.as_str()))
        .unwrap();

    let world = Arc::clone(&w);
    let fields = [("conf_action", "restore_release_trash"), ("trash_id", id.as_str())];
    let page = post_until(&w, (Before::Put, record), "/alice/proj", &fields, async move {
        archive(&world).await
    })
    .await;

    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(
        page.body.contains("the repo is archived and read-only"),
        "{}",
        page.body
    );
    assert!(w.proj.remote.get_release("v1").await.unwrap().1.is_none());
    let trash = w.proj.remote.list_release_trash(None).await.unwrap();
    assert_eq!(trash[0].record.status, TrashStatus::Trashed);
}
