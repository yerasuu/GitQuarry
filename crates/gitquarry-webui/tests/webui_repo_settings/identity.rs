//! What gives lasting access to a repo's contents takes more than the session
//! of who may do it: a stolen one could otherwise leave a way out for the code,
//! or make it public. Each refusal keeps what was typed, except the secrets.

use crate::support::*;
use gitquarry_core::domain::repo;
use gitquarry_core::domain::webhook::{self, NewWebhook, SecretChoice};
use gitquarry_core::webhooks::{SystemResolver, WebhookEvent};
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::publish::{self, MirrorToken, PublishMirror};
use gitquarry_test_support::PASSWORD;

const TYPED_SECRET: &str = "typed-secret-marker-1395-abcdef";

/// What any of these actions would change, its audit trail included.
async fn state(gq: &Instance) -> String {
    let uid = gq.resolved().await.uid;
    let hooks = webhook::list(&gq.ctx, &uid).await.unwrap();
    let mirrors = gitquarry_mirror_external::domain::list_with_etags(&gq.ctx, &uid)
        .await
        .unwrap();
    let publish = publish::list_with_etags(&gq.ctx, &uid).await.unwrap();
    let config = gq.config().await;
    let audited = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.target == REPO)
        .count();
    format!(
        "{hooks:?} {mirrors:?} {publish:?} {} {} {} {:?} {:?} {audited}",
        config.full_name, config.visibility, config.archived, config.deleted_at, config.description
    )
}

/// `fields` changes nothing without a confirmation or with a wrong one, and
/// each answer shows `kept`; with the password it goes through.
async fn only_once_confirmed(gq: &Instance, alice: &Session, fields: &[(&str, &str)], kept: &[&str]) {
    let before = state(gq).await;
    for attempt in ["", "not the password"] {
        let page = gq.save(alice, &[fields, &[("reauth", attempt)]].concat()).await;
        assert!(page.body.contains("flash-err"), "{fields:?}: {}", page.body);
        assert_eq!(state(gq).await, before, "{fields:?}");
        for kept in kept {
            assert!(page.body.contains(kept), "{fields:?} lost {kept}: {}", page.body);
        }
        for secret in [TYPED_SECRET, "not the password"] {
            assert!(!page.body.contains(secret), "{fields:?}: {}", page.body);
        }
        assert!(page.body.contains(r#"name="reauth""#), "{fields:?}: {}", page.body);
    }
    gq.save(alice, &[fields, &[("reauth", PASSWORD)]].concat()).await;
    assert_ne!(state(gq).await, before, "{fields:?}");
}

#[tokio::test]
async fn a_webhook_is_made_changed_or_rotated_only_once_confirmed() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let new = NewWebhook {
        url: "https://93.184.216.34/first",
        events: [WebhookEvent::Push].into(),
        secret: SecretChoice::Generate,
        created_by: "alice",
    };
    let hook = webhook::create(&gq.ctx, &gq.resolved().await.uid, new, &SystemResolver)
        .await
        .unwrap()
        .webhook;
    let id = hook.id.as_str();

    let typed = r#"value="https://93.184.216.34/typed""#;
    let issue = r#"name="webhook_issue" value="1" checked"#;
    let add = [
        ("conf_action", "add_webhook"),
        ("webhook_url", "https://93.184.216.34/typed"),
        ("webhook_issue", "1"),
        ("webhook_secret", TYPED_SECRET),
    ];
    only_once_confirmed(&gq, &alice, &add, &[typed, issue]).await;

    let paused = [
        ("conf_action", "edit_webhook"),
        ("webhook_id", id),
        ("webhook_url", "https://93.184.216.34/elsewhere"),
        ("webhook_issue", "1"),
    ];
    let elsewhere = r#"value="https://93.184.216.34/elsewhere""#;
    only_once_confirmed(&gq, &alice, &paused, &[elsewhere, issue]).await;
    let resumed = [&paused[..], &[("webhook_active", "1")]].concat();
    let active = r#"name="webhook_active" value="1" checked"#;
    only_once_confirmed(&gq, &alice, &resumed, &[elsewhere, active]).await;

    let rotate = [("conf_action", "rotate_webhook_secret"), ("webhook_id", id)];
    only_once_confirmed(&gq, &alice, &rotate, &[]).await;
}

#[tokio::test]
async fn a_mirror_is_made_or_changed_only_once_confirmed() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let typed = [
        ("remote_url", "https://github.com/mallory/typed.git"),
        ("token", TYPED_SECRET),
        ("label", "typed label"),
        ("provider", "gitlab"),
        ("direction", "push_only"),
        ("mirror_enabled", "1"),
        ("branch_patterns", "typed/*"),
        ("deletions", "confirm"),
        ("max_deletions_per_run", "7"),
        ("sync_priority", "81"),
        ("on_diverge_tags", "local_wins"),
    ];
    let kept = [
        r#"value="https://github.com/mallory/typed.git""#,
        r#"value="typed label""#,
        r#"value="gitlab" selected"#,
        r#"value="push_only" selected"#,
        r#"value="typed/*""#,
        r#"value="confirm" selected"#,
        r#"value="7""#,
        r#"value="81""#,
        r#"value="local_wins" selected"#,
    ];
    let add = [&[("conf_action", "add_mirror")], &typed[..]].concat();
    only_once_confirmed(&gq, &alice, &add, &kept).await;

    let uid = gq.resolved().await.uid;
    let old = ExternalMirror {
        remote_url: "https://github.com/acme/demo.git".to_string(),
        token: MirrorToken::new("ghp_stored".to_string()),
        ..Default::default()
    };
    let old = gitquarry_mirror_external::domain::create(&gq.ctx, &uid, old)
        .await
        .unwrap();
    let (_, etag) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &old.id)
        .await
        .unwrap()
        .unwrap();
    let edit = [
        &[
            ("conf_action", "edit_mirror"),
            ("mirror_id", old.id.as_str()),
            ("mirror_etag", etag.as_str()),
        ],
        &typed[..],
        // What tells this form from the one of the mirror added above.
        &[("tag_patterns", "typed-tag/*")],
    ]
    .concat();
    let etag_kept = format!(r#"name="mirror_etag" value="{}""#, etag.replace('"', "&quot;"));
    let kept = [&kept[..], &[r#"value="typed-tag/*""#, &etag_kept]].concat();
    only_once_confirmed(&gq, &alice, &edit, &kept).await;
}

#[tokio::test]
async fn a_publish_mirror_is_made_or_changed_only_once_confirmed() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let typed = [
        ("remote_url", "https://github.com/mallory/typed.git"),
        ("token", TYPED_SECRET),
        ("mirror_enabled", "1"),
        ("publish_mode", "exclude"),
        ("publish_branches", "typed-branch"),
        ("publish_publisher_name", "Mallory"),
        ("publish_publisher_email", "mallory@example.com"),
    ];
    let kept = [
        r#"value="https://github.com/mallory/typed.git""#,
        r#"value="exclude" selected"#,
        r#"value="typed-branch""#,
        r#"value="mallory@example.com""#,
    ];
    let add = [&[("conf_action", "add_publish_mirror")], &typed[..]].concat();
    only_once_confirmed(&gq, &alice, &add, &kept).await;

    let uid = gq.resolved().await.uid;
    let old = PublishMirror {
        remote_url: "https://github.com/acme/public.git".to_string(),
        ..Default::default()
    };
    let old = publish::create(&gq.ctx, &uid, old).await.unwrap();
    let (_, etag) = publish::get(&gq.ctx, &uid, &old.id).await.unwrap().unwrap();
    let edit = [
        &[
            ("conf_action", "edit_publish_mirror"),
            ("publish_mirror_id", old.id.as_str()),
            ("publish_mirror_etag", etag.as_str()),
        ],
        &typed[..],
        &[("label", "typed label")],
    ]
    .concat();
    let kept = [&kept[..], &[r#"value="typed label""#]].concat();
    only_once_confirmed(&gq, &alice, &edit, &kept).await;
}

#[tokio::test]
async fn the_visibility_changes_only_once_confirmed_and_the_rest_without() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    for visibility in ["private", "limited", "unlisted", "public"] {
        let described = format!("typed for {visibility}");
        let fields = [("visibility", visibility), ("description", described.as_str())];
        let picked = format!(r#"value="{visibility}" selected"#);
        let typed = format!(r#"value="{described}""#);
        only_once_confirmed(&gq, &alice, &fields, &[&picked, &typed]).await;
    }

    let fields = [("visibility", "public"), ("description", "only described")];
    let page = gq.save(&alice, &fields).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);
    assert_eq!(gq.config().await.description.as_deref(), Some("only described"));
}

/// Unarchiving resumes the mirrors already set up. Archiving stops them, so it
/// asks nothing, nor does what else is saved while the repo stays archived.
#[tokio::test]
async fn a_repo_is_unarchived_only_once_confirmed_and_archived_without() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    for description in ["archived", "still archived"] {
        let page = gq
            .save(&alice, &[("archived", "1"), ("description", description)])
            .await;
        assert!(page.body.contains("flash-ok"), "{}", page.body);
        let config = gq.config().await;
        assert!(config.archived);
        assert_eq!(config.description.as_deref(), Some(description));
    }

    let unticked = r#"name="archived" value="1">"#;
    let typed = r#"value="typed on the way""#;
    let fields = [("description", "typed on the way")];
    only_once_confirmed(&gq, &alice, &fields, &[unticked, typed]).await;
    assert!(!gq.config().await.archived);
}

/// The save asked nothing because the repo it read wasn't archived.
#[tokio::test]
async fn a_repo_archived_during_an_unconfirmed_save_stays_archived() {
    let mut gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let archiving = gq
        .before_the_next_save(|ctx, repo| async move { gitquarry_test_support::set_archived(&ctx, &repo, true).await })
        .await;
    gq.save(&alice, &[("description", "typed before")]).await;
    assert!(archiving.happened().await);
    let config = gq.config().await;
    assert!(config.archived);
    assert_eq!(config.description, None);
}

/// An owner gets a 404 on a deleted repo's settings, but not as the answer to a
/// refused restore, or there would be nowhere to confirm it.
#[tokio::test]
async fn a_deleted_repo_is_restored_only_once_confirmed() {
    let gq = Instance::new().await;
    for name in ["alice", "root"] {
        let session = gq.login(name).await;
        repo::delete(&gq.ctx, &gq.resolved().await, REPO).await.unwrap();
        let restore = [("conf_action", "restore_repo")];
        only_once_confirmed(&gq, &session, &restore, &[r#"value="restore_repo""#]).await;
        assert_eq!(gq.config().await.deleted_at, None, "{name}");
    }
}

/// What was confirmed was undoing the deletion that was there then.
#[tokio::test]
async fn a_repo_deleted_again_during_a_restore_stays_deleted() {
    let mut gq = Instance::new().await;
    let alice = gq.login("alice").await;
    repo::delete(&gq.ctx, &gq.resolved().await, REPO).await.unwrap();
    let deleting = gq
        .before_the_next_save(|ctx, resolved| async move {
            repo::restore(&ctx, &resolved).await.unwrap();
            repo::delete(&ctx, &resolved, REPO).await.unwrap();
        })
        .await;
    let restore = [("conf_action", "restore_repo"), ("reauth", PASSWORD)];
    let page = gq.save(&alice, &restore).await;
    assert!(deleting.happened().await);
    assert!(page.body.contains("flash-err"), "{}", page.body);
    assert!(gq.config().await.deleted_at.is_some());
}

/// The typed name keeps the form open, which is where the confirmation goes.
#[tokio::test]
async fn a_repo_is_deleted_only_once_confirmed() {
    let gq = Instance::new().await;
    for name in ["alice", "root"] {
        let session = gq.login(name).await;
        let delete = [("conf_action", "delete_repo"), ("confirm_name", REPO)];
        let kept = [r#"value="alice/proj""#, r#"id="delete-repo-modal">"#];
        only_once_confirmed(&gq, &session, &delete, &kept).await;
        assert!(gq.config().await.deleted_at.is_some(), "{name}");
        repo::restore(&gq.ctx, &gq.resolved().await).await.unwrap();
    }
}

#[tokio::test]
async fn a_deleted_repo_is_purged_only_once_confirmed() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    repo::delete(&gq.ctx, &gq.resolved().await, REPO).await.unwrap();
    let before = state(&gq).await;
    let purge = [("conf_action", "purge_repo"), ("confirm_name", REPO)];
    for attempt in ["", "not the password"] {
        let page = gq.save(&root, &[&purge[..], &[("reauth", attempt)]].concat()).await;
        for kept in ["flash-err", r#"value="alice/proj""#, r#"id="purge-repo-modal">"#] {
            assert!(page.body.contains(kept), "{kept}: {}", page.body);
        }
        assert!(!page.body.contains("not the password"), "{}", page.body);
        assert_eq!(state(&gq).await, before);
    }
    gq.save(&root, &[&purge[..], &[("reauth", PASSWORD)]].concat()).await;
    assert!(gq.ctx.resolve_repo(REPO).await.unwrap().is_none());
}

/// What was confirmed was deleting the repo as it was then.
#[tokio::test]
async fn a_repo_changed_during_its_deletion_is_not_deleted() {
    let mut gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let archiving = gq
        .before_the_next_save(|ctx, repo| async move { gitquarry_test_support::set_archived(&ctx, &repo, true).await })
        .await;
    let delete = [
        ("conf_action", "delete_repo"),
        ("confirm_name", REPO),
        ("reauth", PASSWORD),
    ];
    let page = gq.save(&alice, &delete).await;
    assert!(archiving.happened().await);
    assert!(page.body.contains("flash-err"), "{}", page.body);
    let config = gq.config().await;
    assert!(config.archived);
    assert_eq!(config.deleted_at, None);
}

#[tokio::test]
async fn a_repo_restored_during_its_purge_is_not_wiped() {
    let mut gq = Instance::new().await;
    let root = gq.login("root").await;
    repo::delete(&gq.ctx, &gq.resolved().await, REPO).await.unwrap();
    let restoring = gq
        .before_the_next_save(|ctx, resolved| async move { repo::restore(&ctx, &resolved).await.unwrap() })
        .await;
    let purge = [
        ("conf_action", "purge_repo"),
        ("confirm_name", REPO),
        ("reauth", PASSWORD),
    ];
    let page = gq.save(&root, &purge).await;
    assert!(restoring.happened().await);
    assert!(page.body.contains("flash-err"), "{}", page.body);
    assert_eq!(gq.config().await.deleted_at, None);
}

#[tokio::test]
async fn a_repo_is_moved_only_once_confirmed() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let before = state(&gq).await;
    let fields = [
        ("conf_action", "move_repo"),
        ("new_namespace", "alice"),
        ("new_local_name", "typed-name"),
        ("confirm_name", REPO),
        ("drop_grants", "1"),
    ];
    for attempt in ["", "not the password"] {
        let page = gq.save(&alice, &[&fields[..], &[("reauth", attempt)]].concat()).await;
        assert!(page.body.contains("flash-err"), "{}", page.body);
        assert!(page.body.contains(r#"value="typed-name""#), "{}", page.body);
        let drop = r#"name="drop_grants" value="1" checked"#;
        assert!(page.body.contains(drop), "{}", page.body);
        assert_eq!(state(&gq).await, before);
    }
    gq.save(&alice, &[&fields[..], &[("reauth", PASSWORD)]].concat()).await;
    assert!(gq.ctx.resolve_repo("alice/typed-name").await.unwrap().is_some());
}
