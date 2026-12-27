//! The release trash block of the mirrors tab: the list with cause and time,
//! restore at the settings tier, purge at the Owner tier behind a typed
//! confirmation, CSRF on both, in-flight records without buttons, the audit
//! trail and the refusals as messages.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::remote::{ReleaseMeta, TrashCause, TrashId, TrashStatus};

const CAUSE: TrashCause<'static> = TrashCause {
    deleted_by: "mirror:m1",
    reason: "gone from the forge",
    origin: "mirror:m1",
};

async fn put_release(gq: &Instance, tag: &str) {
    let remote = gq.resolved().await.remote;
    let release = ReleaseMeta {
        tag: tag.to_string(),
        title: format!("Release {tag}"),
        ..Default::default()
    };
    let _ = remote.put_release(&release, None).await.unwrap();
}

async fn trash(gq: &Instance, tag: &str) -> TrashId {
    put_release(gq, tag).await;
    gq.resolved().await.remote.trash_release(tag, CAUSE).await.unwrap()
}

async fn status(gq: &Instance, id: &TrashId) -> Option<TrashStatus> {
    let entries = gq.resolved().await.remote.list_release_trash(None).await.unwrap();
    entries.iter().find(|e| &e.id == id).map(|e| e.record.status)
}

async fn page(gq: &Instance) -> String {
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_mirrors"), Some(&root)).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

#[tokio::test]
async fn a_trashed_release_lists_with_its_cause_and_both_buttons() {
    let gq = Instance::new().await;
    let id = trash(&gq, "v1.0").await;

    let html = page(&gq).await;
    assert!(html.contains("release trash"), "{html}");
    assert!(html.contains("<code>v1.0</code>"), "{html}");
    assert!(html.contains("mirror:m1: gone from the forge"), "{html}");
    assert!(html.contains(r#"value="restore_release_trash""#), "{html}");
    assert!(html.contains(r#"value="purge_release_trash""#), "{html}");
    assert!(html.contains(&format!(r#"name="trash_id" value="{id}""#)), "{html}");
}

#[tokio::test]
async fn restoring_puts_the_release_back_and_audits_it() {
    let gq = Instance::new().await;
    let id = trash(&gq, "v1.0").await;
    gq.user_with_perm("maint", Permission::Maintainer).await;

    let maint = gq.login("maint").await;
    let done = gq
        .save(
            &maint,
            &[("conf_action", "restore_release_trash"), ("trash_id", id.as_str())],
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(done.body.contains("v1.0 restored."), "{}", done.body);

    let remote = gq.resolved().await.remote;
    assert!(remote.get_release("v1.0").await.unwrap().1.is_some());
    assert_eq!(status(&gq, &id).await, Some(TrashStatus::Restored));
    let audit = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap();
    let entry = audit.iter().find(|e| e.action == "release.trash.restore").unwrap();
    assert_eq!(entry.actor, "maint");
    assert_eq!(entry.target, REPO);
}

#[tokio::test]
async fn a_restore_over_a_live_release_is_refused_with_a_message() {
    let gq = Instance::new().await;
    let id = trash(&gq, "v1.0").await;
    put_release(&gq, "v1.0").await;

    let alice = gq.login("alice").await;
    let done = gq
        .save(
            &alice,
            &[("conf_action", "restore_release_trash"), ("trash_id", id.as_str())],
        )
        .await;
    assert!(
        done.body.contains("not restored: tag v1.0 has a release again"),
        "{}",
        done.body
    );
    assert_eq!(status(&gq, &id).await, Some(TrashStatus::Trashed));

    let again = gq
        .save(
            &alice,
            &[("conf_action", "restore_release_trash"), ("trash_id", "7631-1")],
        )
        .await;
    assert!(again.body.contains("no longer in the trash"), "{}", again.body);
}

#[tokio::test]
async fn purging_needs_the_owner_tier_and_the_typed_id() {
    let gq = Instance::new().await;
    let id = trash(&gq, "v1.0").await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    let purge = [
        ("conf_action", "purge_release_trash"),
        ("trash_id", id.as_str()),
        ("trash_confirm", id.as_str()),
    ];

    let maint = gq.login("maint").await;
    assert_eq!(gq.save(&maint, &purge).await.status, StatusCode::FORBIDDEN);

    let alice = gq.login("alice").await;
    for confirm in ["", "7631-1"] {
        let refused = gq
            .save(
                &alice,
                &[
                    ("conf_action", "purge_release_trash"),
                    ("trash_id", id.as_str()),
                    ("trash_confirm", confirm),
                ],
            )
            .await;
        assert!(refused.body.contains("nothing was purged"), "{}", refused.body);
    }
    assert_eq!(status(&gq, &id).await, Some(TrashStatus::Trashed));

    let done = gq.save(&alice, &purge).await;
    assert!(done.body.contains("v1.0 purged"), "{}", done.body);
    assert_eq!(status(&gq, &id).await, None);
    let audit = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.action == "release.trash.purge" && e.actor == "alice")
    );
}

#[tokio::test]
async fn both_actions_need_the_csrf_token_and_a_post() {
    let gq = Instance::new().await;
    let id = trash(&gq, "v1.0").await;
    let alice = gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    for action in ["restore_release_trash", "purge_release_trash"] {
        let fields = [
            ("conf_action", action),
            ("trash_id", id.as_str()),
            ("trash_confirm", id.as_str()),
        ];
        assert_eq!(
            gq.save(&forged, &fields).await.status,
            StatusCode::BAD_REQUEST,
            "{action}"
        );
    }
    let query = format!("/{REPO}?conf_action=purge_release_trash&trash_id={id}&trash_confirm={id}");
    gq.get(&query, Some(&alice)).await;
    assert_eq!(status(&gq, &id).await, Some(TrashStatus::Trashed));
}

#[tokio::test]
async fn an_id_that_is_not_a_record_name_is_refused() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    for bad in ["../x", "zz-1", ""] {
        let done = gq
            .save(
                &alice,
                &[
                    ("conf_action", "restore_release_trash"),
                    ("trash_id", bad),
                    ("trash_confirm", bad),
                ],
            )
            .await;
        assert!(done.body.contains("not valid"), "{bad}: {}", done.body);
    }
}

/// A restore puts a release back, which an archived repo takes from nobody
/// (#1167); a purge only touches the trash.
#[tokio::test]
async fn an_archived_repo_restores_nothing_and_still_purges() {
    let gq = Instance::new().await;
    let id = trash(&gq, "v1.0").await;
    gitquarry_test_support::set_archived(&gq.ctx, &gq.resolved().await, true).await;

    let alice = gq.login("alice").await;
    let restore = [("conf_action", "restore_release_trash"), ("trash_id", id.as_str())];
    let refused = gq.save(&alice, &restore).await;
    assert_eq!(status(&gq, &id).await, Some(TrashStatus::Trashed), "{}", refused.body);
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert!(refused.body.contains("unarchive it first"), "{}", refused.body);
    assert!(
        gq.resolved()
            .await
            .remote
            .get_release("v1.0")
            .await
            .unwrap()
            .1
            .is_none()
    );
    let html = page(&gq).await;
    assert!(!html.contains(r#"value="restore_release_trash""#), "{html}");
    assert!(html.contains(r#"value="purge_release_trash""#), "{html}");

    gitquarry_test_support::set_archived(&gq.ctx, &gq.resolved().await, false).await;
    let done = gq.save(&alice, &restore).await;
    assert!(done.body.contains("v1.0 restored."), "{}", done.body);

    let id = gq.resolved().await.remote.trash_release("v1.0", CAUSE).await.unwrap();
    gitquarry_test_support::set_archived(&gq.ctx, &gq.resolved().await, true).await;
    let purge = [
        ("conf_action", "purge_release_trash"),
        ("trash_id", id.as_str()),
        ("trash_confirm", id.as_str()),
    ];
    let purged = gq.save(&alice, &purge).await;
    assert_eq!(status(&gq, &id).await, None, "{}", purged.body);
}
