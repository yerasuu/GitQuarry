//! A save whose sender loses what lets them once they were let in: another
//! process demotes them or closes their session, and nothing is stored.

use super::support::{Instance, Page, REPO, Session};
use axum::http::StatusCode;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, list_all_keys};
use gitquarry_i18n::Locale;
use gitquarry_test_support::PASSWORD;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::{group_of, owned_repo, set_role, stored_group};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

type Fields = &'static [(&'static str, &'static str)];

/// Read by every save, for the accounts a repo may go to, after everything its
/// sender is checked for.
const BYSTANDER: &str = ".conf/users/zoe.json";

const SAVES: &[Fields] = &[
    &[("conf_action", "set_topics"), ("topics", "taken")],
    &[("conf_action", "set_labels"), ("labels", "taken:#ff0000")],
    &[("description", "taken"), ("visibility", "public"), ("reauth", PASSWORD)],
    &[
        ("conf_action", "set_perm"),
        ("username", "zoe"),
        ("perm", "reporter"),
        ("reauth", PASSWORD),
    ],
    &[
        ("conf_action", "add_webhook"),
        ("webhook_url", "https://93.184.216.34/hooks/in"),
        ("webhook_push", "1"),
        ("reauth", PASSWORD),
    ],
    &[
        ("conf_action", "add_mirror"),
        ("remote_url", "https://github.com/acme/demo.git"),
        ("token", "a-token-of-the-other-side"),
        ("label", "backup"),
        ("reauth", PASSWORD),
    ],
    &[
        ("conf_action", "add_publish_mirror"),
        ("label", "public"),
        ("remote_url", "https://github.com/acme/public.git"),
        ("publish_mode", "allowlist"),
        ("publish_include", "LICENSE\n"),
        ("publish_branches", "main"),
        ("reauth", PASSWORD),
    ],
    &[
        ("conf_action", "move_repo"),
        ("new_namespace", "alice"),
        ("new_local_name", "taken"),
        ("confirm_name", REPO),
        ("reauth", PASSWORD),
    ],
    &[
        ("conf_action", "delete_repo"),
        ("confirm_name", REPO),
        ("reauth", PASSWORD),
    ],
];

type Bucket = BTreeMap<String, Vec<u8>>;

async fn bucket(ctx: &AppContext) -> Bucket {
    let backend = ctx.backend();
    let mut all = Bucket::new();
    for key in list_all_keys(backend.as_ref(), "").await.unwrap() {
        let (bytes, _etag) = backend.get(&key).await.unwrap();
        all.insert(key, bytes);
    }
    all
}

fn changed(before: &Bucket, after: &Bucket) -> Vec<String> {
    let keys = before.keys().chain(after.keys());
    let mut changed: Vec<_> = keys
        .filter(|key| before.get(*key) != after.get(*key))
        .cloned()
        .collect();
    changed.dedup();
    changed
}

/// `alice/proj` that carol owns by a grant of `tier`, and the account `zoe`.
async fn world(tier: Permission) -> (Instance, Arc<AppContext>, Arc<ResolvedRepo>) {
    let gq = Instance::new().await;
    gq.user("zoe", false).await;
    gq.user_with_perm("carol", tier).await;
    let proj = Arc::new(gq.resolved().await);
    let elsewhere = Arc::clone(&gq.ctx);
    (gq, elsewhere, proj)
}

/// A server over `backend`, which has the bucket of `ctx`.
fn server_over(ctx: &AppContext, dir: &Path, backend: Arc<dyn Backend>) -> axum::Router {
    gitquarry_webui::webui::router(Arc::new(AppContext {
        backend,
        cipher: Arc::clone(&ctx.cipher),
        ..gitquarry_test_support::ctx(dir)
    }))
}

/// `fields` saved by `username` on another server over the same bucket, where `loses`
/// happens right before the first read of `key`. Answers
/// with what had changed in the bucket since; `None` if it wasn't read.
async fn save_losing(
    ctx: &Arc<AppContext>,
    username: &str,
    key: &str,
    fields: &[(&str, &str)],
    loses: impl Future<Output = ()> + Send + 'static,
) -> (Page, Option<Vec<String>>) {
    let dir = tempfile::tempdir().unwrap();
    let before = Arc::new(OnceLock::new());
    let action = {
        let (ctx, before) = (Arc::clone(ctx), Arc::clone(&before));
        async move {
            loses.await;
            before.set(bucket(&ctx).await).unwrap();
        }
    };
    let racing = Interrupted::new(ctx.backend(), Before::Get, key, action);
    let app = server_over(ctx, dir.path(), Arc::new(racing));
    let session = Session::login(&app, username).await;
    let page = session.post(&app, &format!("/{REPO}"), fields).await;
    let after = bucket(ctx).await;
    (page, before.get().map(|before| changed(before, &after)))
}

fn is_refusal(page: &Page) -> bool {
    page.status == StatusCode::FORBIDDEN && page.body.contains("nothing was written")
}

#[track_caller]
fn assert_refused(page: &Page, changed: &[String], what: &str) {
    assert!(
        changed.is_empty(),
        "{what}: {changed:?} written, {}: {}",
        page.status,
        page.body
    );
    assert!(is_refusal(page), "{what}: {}: {}", page.status, page.body);
}

async fn demote(ctx: &AppContext, proj: &ResolvedRepo) {
    let developer = Some(Permission::Developer);
    let _ = repo::set_permission(ctx, &proj.uid, "carol", developer, Locale::En)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_setting_is_saved_only_if_its_sender_still_may() {
    let mut wrong = Vec::new();
    for fields in SAVES {
        let what = format!("{:?}", fields[0]);
        let (_gq, ctx, _) = world(Permission::Owner).await;
        let (page, changed) = save_losing(&ctx, "carol", BYSTANDER, fields, async {}).await;
        let changed = changed.expect("the accounts are read");
        assert!(!changed.is_empty(), "{what}: {}: {}", page.status, page.body);

        let (_gq, ctx, proj) = world(Permission::Owner).await;
        let elsewhere = Arc::clone(&ctx);
        let demoted = async move { demote(&elsewhere, &proj).await };
        let (page, changed) = save_losing(&ctx, "carol", BYSTANDER, fields, demoted).await;
        if !changed.expect("the accounts are read").is_empty() || !is_refusal(&page) {
            wrong.push(format!("{what}: {}", page.status));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A deleted repo takes these two, and only an admin purges one.
#[tokio::test]
async fn a_deleted_repo_is_restored_or_purged_only_if_its_admin_still_is_one() {
    for action in ["restore_repo", "purge_repo"] {
        for is_admin in [true, false] {
            let (_gq, ctx, proj) = world(Permission::Owner).await;
            repo::delete(&ctx, &proj, REPO).await.unwrap();
            let elsewhere = Arc::clone(&ctx);
            let demoted = async move {
                let (root, etag) = access::get_user(elsewhere.backend().as_ref(), &elsewhere.cipher, "root")
                    .await
                    .unwrap();
                let mut root = root.unwrap();
                root.is_admin = is_admin;
                let _ = access::put_user(elsewhere.backend().as_ref(), &elsewhere.cipher, &root, etag.as_deref())
                    .await
                    .unwrap();
            };
            let fields = [("conf_action", action), ("confirm_name", REPO), ("reauth", PASSWORD)];
            let (page, _) = save_losing(&ctx, "root", BYSTANDER, &fields, demoted).await;

            let config = proj.remote.find_repo_config().await.unwrap();
            let still_deleted = config.is_some_and(|(config, _etag)| config.deleted_at.is_some());
            assert_eq!(still_deleted, !is_admin, "{action}: {}: {}", page.status, page.body);
            assert_eq!(is_refusal(&page), !is_admin, "{action}: {}: {}", page.status, page.body);
        }
    }
}

/// Without a confirmation, which would already miss the session.
#[tokio::test]
async fn a_setting_is_not_saved_for_a_session_that_ended() {
    let (_gq, ctx, _) = world(Permission::Owner).await;
    let elsewhere = Arc::clone(&ctx);
    let closed = async move {
        let _ = accounts::set_password(&elsewhere, "carol", Some("another long password"), Locale::En)
            .await
            .unwrap();
    };
    let (page, changed) = save_losing(&ctx, "carol", BYSTANDER, SAVES[0], closed).await;
    assert_refused(&page, &changed.expect("the accounts are read"), "a closed session");
}

/// By a role in the repo's group, which leaves the account that the grant is
/// written to as it was. Whichever read of carol's account it happens before,
/// down to the last one, made as the grant is written.
#[tokio::test]
async fn a_maintainer_never_changes_the_grant_of_who_has_just_become_one() {
    let fields = [
        ("conf_action", "set_perm"),
        ("username", "dave"),
        ("perm", "guest"),
        ("reauth", PASSWORD),
    ];
    let mut refused_as_written = false;
    for skips in 0.. {
        let (gq, ctx, _) = world(Permission::Maintainer).await;
        gq.user("dave", false).await;
        let own = group_of(&ctx, &stored_uid(&ctx, "alice").await, "own", None).await;
        let shared = owned_repo(&ctx, "own/proj").await;
        let _ = repo::set_permission(&ctx, &shared.uid, "carol", Some(Permission::Maintainer), Locale::En)
            .await
            .unwrap();
        let too_late = Arc::new(AtomicBool::new(true));
        let promoted = {
            let (elsewhere, too_late, uid) = (Arc::clone(&ctx), Arc::clone(&too_late), shared.uid.clone());
            async move {
                if !holds_a_grant(&elsewhere, "dave", &uid).await {
                    set_role(&elsewhere, &own, "dave", Some("maintainer")).await;
                    too_late.store(false, Ordering::SeqCst);
                }
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let racing = Interrupted::new(ctx.backend(), Before::Get, ".conf/users/carol.json", promoted).skipping(skips);
        let app = server_over(&ctx, dir.path(), Arc::new(racing));
        let session = Session::login(&app, "carol").await;

        let page = session.post(&app, "/own/proj", &fields).await;

        let granted = holds_a_grant(&ctx, "dave", &shared.uid).await;
        if too_late.load(Ordering::SeqCst) {
            assert!(granted, "{}: {}", page.status, page.body);
            break;
        }
        assert!(!granted, "before read {skips}: {}: {}", page.status, page.body);
        refused_as_written |= is_refusal(&page);
    }
    assert!(refused_as_written);
}

async fn holds_a_grant(ctx: &AppContext, username: &str, repo: &Uid) -> bool {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    user.unwrap().repos.contains_key(repo)
}

async fn stored_uid(ctx: &AppContext, username: &str) -> Uid {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    user.unwrap().uid
}

/// Whichever read of the group's record it happens before, down to the last one,
/// made as the repo is moved.
#[tokio::test]
async fn a_repo_is_not_moved_to_or_from_a_group_its_mover_no_longer_owns() {
    let fields = [
        ("conf_action", "move_repo"),
        ("new_namespace", "team"),
        ("new_local_name", "proj"),
        ("confirm_name", "own/proj"),
        ("reauth", PASSWORD),
    ];
    for group in ["own", "team"] {
        let mut refused_as_written = false;
        for skips in 0.. {
            let (_gq, ctx, _) = world(Permission::Owner).await;
            let carol = stored_uid(&ctx, "carol").await;
            for name in ["own", "team"] {
                group_of(&ctx, &carol, name, None).await;
            }
            owned_repo(&ctx, "own/proj").await;
            let too_late = Arc::new(AtomicBool::new(true));
            let demoted = {
                let (elsewhere, too_late) = (Arc::clone(&ctx), Arc::clone(&too_late));
                async move {
                    if elsewhere.resolve_repo("own/proj").await.unwrap().is_some() {
                        let group = stored_group(&elsewhere, group).await;
                        set_role(&elsewhere, &group, "carol", Some("maintainer")).await;
                        too_late.store(false, Ordering::SeqCst);
                    }
                }
            };
            let dir = tempfile::tempdir().unwrap();
            let key = format!(".conf/groups/{group}.json");
            let racing = Interrupted::new(ctx.backend(), Before::Get, key, demoted).skipping(skips);
            let app = server_over(&ctx, dir.path(), Arc::new(racing));
            let session = Session::login(&app, "carol").await;

            let page = session.post(&app, "/own/proj", &fields).await;

            let moved = ctx.resolve_repo("team/proj").await.unwrap().is_some();
            if too_late.load(Ordering::SeqCst) {
                assert!(moved, "{group}: {}: {}", page.status, page.body);
                break;
            }
            assert!(!moved, "{group}, before read {skips}: {}", page.status);
            refused_as_written |= is_refusal(&page);
        }
        assert!(refused_as_written, "{group}");
    }
}
