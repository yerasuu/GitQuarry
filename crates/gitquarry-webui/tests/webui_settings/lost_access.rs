//! A save whose sender stops being an admin, or the owner of the group, once
//! they were let in: whichever read it happens before, nothing is stored.

use super::support::{Instance, Page, Session};
use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::storage::Backend;
use gitquarry_test_support::PASSWORD;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::{group_of, set_role, stored_group};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

struct Save {
    by: &'static str,
    path: &'static str,
    fields: &'static [(&'static str, &'static str)],
    writes: &'static str,
    /// The record that says that `by` may.
    lets: &'static str,
}

const SAVES: [Save; 6] = [
    Save {
        by: "root",
        path: "/_settings/footer",
        fields: &[("source_link", "https://taken.example")],
        writes: ".conf/global.json",
        lets: ".conf/users/root.json",
    },
    Save {
        by: "root",
        path: "/_users",
        fields: &[
            ("user_action", "set_storage_quota"),
            ("username", "alice"),
            ("storage_quota", "1G"),
        ],
        writes: ".conf/users/alice.json",
        lets: ".conf/users/root.json",
    },
    Save {
        by: "root",
        path: "/_users",
        fields: &[
            ("user_action", "toggle_admin"),
            ("username", "alice"),
            ("is_admin", "1"),
            ("reauth", PASSWORD),
        ],
        writes: ".conf/users/alice.json",
        lets: ".conf/users/root.json",
    },
    Save {
        by: "root",
        path: "/_groups",
        fields: &[
            ("group_action", "set_storage_quota"),
            ("name", "team/sub"),
            ("storage_quota", "1G"),
        ],
        writes: ".conf/groups/team/sub.json",
        lets: ".conf/users/root.json",
    },
    Save {
        by: "carol",
        path: "/_groups",
        fields: &[
            ("group_action", "set_description"),
            ("name", "team/sub"),
            ("description", "taken"),
        ],
        writes: ".conf/groups/team/sub.json",
        lets: ".conf/groups/team.json",
    },
    Save {
        by: "carol",
        path: "/_groups",
        fields: &[
            ("group_action", "set_member"),
            ("name", "team/sub"),
            ("username", "carol"),
            ("perm", "owner"),
            ("reauth", PASSWORD),
        ],
        writes: ".conf/groups/team/sub.json",
        lets: ".conf/groups/team.json",
    },
];

async fn bytes(ctx: &AppContext, key: &str) -> Vec<u8> {
    ctx.backend().get(key).await.unwrap_or_default().0
}

/// `root` is no longer an admin, nor does `carol` own `team` any more.
async fn demote_both(ctx: &AppContext) {
    let backend = ctx.backend();
    let (root, etag) = access::get_user(backend.as_ref(), &ctx.cipher, "root").await.unwrap();
    let mut root = root.unwrap();
    root.is_admin = false;
    let _ = access::put_user(backend.as_ref(), &ctx.cipher, &root, etag.as_deref())
        .await
        .unwrap();
    set_role(ctx, &stored_group(ctx, "team").await, "carol", Some("maintainer")).await;
}

/// The answer to `save` when its sender is demoted before the read of what lets
/// them that follows `skips` others, whether it had been stored by then and
/// whether it was afterwards. `None` if it is read fewer times.
async fn save_demoted(save: &Save, skips: usize) -> Option<(Page, bool, bool)> {
    let gq = Instance::new().await;
    gitquarry_test_support::user(&gq.ctx, "carol", false).await;
    let (root, _) = access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "root")
        .await
        .unwrap();
    let root = root.unwrap().uid;
    let team = group_of(&gq.ctx, &root, "team", None).await;
    set_role(&gq.ctx, &team, "carol", Some("owner")).await;
    group_of(&gq.ctx, &root, "sub", Some(&team)).await;

    let first = bytes(&gq.ctx, save.writes).await;
    let armed = Arc::new(AtomicBool::new(false));
    let then = Arc::new(OnceLock::new());
    let demoted = {
        let (ctx, then, key) = (Arc::clone(&gq.ctx), Arc::clone(&then), save.writes);
        async move {
            then.set(bytes(&ctx, key).await).unwrap();
            demote_both(&ctx).await;
        }
    };
    let racing = Interrupted::new(gq.ctx.backend(), Before::Get, save.lets, demoted)
        .skipping(skips)
        .when({
            let armed = Arc::clone(&armed);
            move || armed.load(Ordering::SeqCst)
        });
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(AppContext {
        backend: Arc::new(racing) as Arc<dyn Backend>,
        cipher: Arc::clone(&gq.ctx.cipher),
        ..gitquarry_test_support::ctx(dir.path())
    }));
    let session = Session::login(&app, save.by).await;
    armed.store(true, Ordering::SeqCst);

    let page = session.post(&app, save.path, save.fields).await;

    let last = bytes(&gq.ctx, save.writes).await;
    let then = then.get()?;
    Some((page, *then != first, last != *then))
}

#[tokio::test]
async fn a_change_is_saved_only_if_its_sender_still_may() {
    let mut wrong = Vec::new();
    for save in &SAVES {
        let what = format!("{} {:?}", save.path, save.fields[0]);
        let mut refused = 0;
        for skips in 0.. {
            let Some((page, false, saved)) = save_demoted(save, skips).await else {
                break;
            };
            if saved {
                wrong.push(format!("{what}: saved, demoted before read {skips}: {}", page.status));
            }
            if page.status == StatusCode::FORBIDDEN && page.body.contains("nothing was written") {
                refused += 1;
            }
        }
        if refused == 0 {
            wrong.push(format!("{what}: never refused as it was written"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
