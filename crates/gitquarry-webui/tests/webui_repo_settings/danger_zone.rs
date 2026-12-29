use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_test_support::PASSWORD;

const DELETE: (&str, &str) = ("conf_action", "delete_repo");
const PURGE: (&str, &str) = ("conf_action", "purge_repo");
const NAMED: (&str, &str) = ("confirm_name", REPO);
const CONFIRMED: (&str, &str) = ("reauth", PASSWORD);

#[tokio::test]
async fn delete_repo_form_placeholders_the_full_name() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_danger_zone"), Some(&root)).await.body;
    assert!(html.contains(r#"placeholder="alice/proj""#), "{html}");
    assert!(html.contains(r#"value="delete_repo""#), "{html}");
}

/// The settings tab of the repo's own page leads an owner there; the other
/// sections stay the admins'.
#[tokio::test]
async fn an_owner_who_is_no_admin_reaches_the_delete_form() {
    let gq = Instance::new().await;
    gq.user_with_perm("carol", Permission::Owner).await;
    gq.user_with_perm("maria", Permission::Maintainer).await;
    let tab = r#"href="/alice/proj?view=settings""#;
    for owner in ["alice", "carol"] {
        let owner = gq.login(owner).await;
        let repo = gq.get("/alice/proj", Some(&owner)).await;
        assert!(repo.body.contains(tab), "{}", repo.body);
        for section in ["settings", "settings_danger_zone"] {
            let page = gq.get(&settings_url(section), Some(&owner)).await;
            assert_eq!(page.status, StatusCode::OK, "{section}: {}", page.body);
            assert!(page.body.contains(r#"value="delete_repo""#), "{section}: {}", page.body);
            assert!(!page.body.contains(r#"name="visibility""#), "{section}: {}", page.body);
        }
        let mirrors = gq.get(&settings_url("settings_mirrors"), Some(&owner)).await;
        assert_eq!(mirrors.status, StatusCode::FORBIDDEN, "{}", mirrors.body);
    }
    let maria = gq.login("maria").await;
    for section in ["settings", "settings_danger_zone"] {
        let page = gq.get(&settings_url(section), Some(&maria)).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{section}: {}", page.body);
    }

    let alice = gq.login("alice").await;
    let deleted = gq.save(&alice, &[DELETE, NAMED, CONFIRMED]).await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER, "{}", deleted.body);
}

#[tokio::test]
async fn a_delete_without_the_matching_name_is_refused() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(&root, &[("conf_action", "delete_repo"), ("confirm_name", "alice/pro")])
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(gq.config().await.deleted_at.is_none());
}

/// A soft-deleted repo offers restore and a forced purge instead of
/// another delete.
#[tokio::test]
async fn a_deleted_repo_shows_restore_and_purge_instead() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let deleted = gq.save(&root, &[DELETE, NAMED, CONFIRMED]).await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER);
    assert_eq!(deleted.location(), "/");

    let html = gq.get(&settings_url("settings_danger_zone"), Some(&root)).await.body;
    assert!(html.contains(r#"value="restore_repo""#), "{html}");
    assert!(!html.contains(r#"value="delete_repo""#), "{html}");
    assert!(html.contains(r#"value="purge_repo""#), "{html}");
    assert!(html.contains(r#"placeholder="alice/proj""#), "{html}");
}

/// Archived means read-only for what is in the repo (#1167), not for the repo
/// itself: its owner still unarchives and deletes it.
#[tokio::test]
async fn an_archived_repo_can_be_unarchived_and_deleted() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    for (archived, reauth) in [("1", ""), ("", PASSWORD), ("1", "")] {
        let saved = gq.save(&alice, &[("archived", archived), ("reauth", reauth)]).await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        assert_eq!(gq.config().await.archived, archived == "1");
    }
    let deleted = gq.save(&alice, &[DELETE, NAMED, CONFIRMED]).await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER, "{}", deleted.body);
    assert!(gq.config().await.deleted_at.is_some());
}

async fn purge_actions(gq: &Instance) -> Vec<String> {
    gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.target == REPO && e.action.starts_with("repo.purge"))
        .map(|e| e.action)
        .collect()
}

#[tokio::test]
async fn a_force_purge_audits_its_start_and_its_success() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    gq.save(&root, &[DELETE, NAMED, CONFIRMED]).await;
    let purged = gq.save(&root, &[PURGE, NAMED, CONFIRMED]).await;
    assert_eq!(purged.status, StatusCode::SEE_OTHER, "{}", purged.body);

    let mut actions = purge_actions(&gq).await;
    actions.sort();
    assert_eq!(actions, ["repo.purge", "repo.purge.start"]);
}

/// A repo that was never deleted, or that somebody restored meanwhile.
#[tokio::test]
async fn a_repo_that_is_not_deleted_is_not_purged() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let refused = gq.save(&root, &[PURGE, NAMED, CONFIRMED]).await;
    assert!(refused.body.contains("isn't deleted"), "{}", refused.body);
    assert!(gq.ctx.resolve_repo(REPO).await.unwrap().is_some());
    assert!(purge_actions(&gq).await.is_empty());
}

/// A wipe that fails half-way leaves the start entry and a failed one carrying
/// the error.
#[tokio::test]
async fn a_failed_force_purge_audits_the_failure() {
    let mut gq = Instance::new().await;
    let root = gq.login("root").await;
    gq.save(&root, &[DELETE, NAMED, CONFIRMED]).await;
    gq.refuse_deletes(&format!("repos/{}/", gq.resolved().await.uid));
    let purged = gq.save(&root, &[PURGE, NAMED, CONFIRMED]).await;
    assert_eq!(purged.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", purged.body);

    let mut actions = purge_actions(&gq).await;
    actions.sort();
    assert_eq!(actions, ["repo.purge.failed", "repo.purge.start"]);
    let failed = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.action == "repo.purge.failed")
        .and_then(|e| e.detail)
        .unwrap();
    assert!(failed.contains(" error="), "{failed}");
}
