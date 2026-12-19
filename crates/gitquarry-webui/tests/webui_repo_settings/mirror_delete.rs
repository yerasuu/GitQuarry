//! Deleting a mirror from the mirrors tab (#333): a mirror whose records can
//! still restore a ref asks first, the confirmed deletion purges them and is
//! audited with the count, Owner tier and CSRF like every action on the tab.

use crate::support::*;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::REPOS_PREFIX;
use gitquarry_core::storage::audit::{AuditEntry, format_unix_secs};
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::deletion::{DeletionClass, DeletionSide, PendingDeletion, PendingStatus, list_pending};
use gitquarry_mirror_external::divergence::Side;
use gitquarry_mirror_external::force::{ForcedOverwrite, ForcedStatus, list_forced};

const SENTINEL: &str = "ghp_SENTINEL_DELETE_TOKEN_333";
const SHA: &str = "1111111111111111111111111111111111111111";

async fn seed(gq: &Instance) -> ExternalMirror {
    let uid = gq.resolved().await.uid;
    gitquarry_mirror_external::domain::create(
        &gq.ctx,
        &uid,
        ExternalMirror {
            remote_url: "https://github.com/acme/demo.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            enabled: true,
            label: "backup".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

fn now() -> String {
    format_unix_secs(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
}

/// One restorable applied deletion and one restorable forced overwrite,
/// written the way the sync and a force write them.
async fn restorable_records(gq: &Instance, mirror: &ExternalMirror) {
    let uid = gq.resolved().await.uid;
    let collection =
        |name: &str| s3db::Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/mirrors/{}/{name}", mirror.id));
    let deletion = PendingDeletion {
        ref_name: "refs/tags/v1".to_string(),
        side: DeletionSide::Local,
        expected_sha: SHA.to_string(),
        class: DeletionClass::Tag,
        created_at: now(),
        status: PendingStatus::Applied,
        decided_by: Some(format!("mirror:{}", mirror.id)),
        decided_at: Some(now()),
        ..Default::default()
    };
    collection("pending-deletions")
        .put(
            gq.ctx.backend().as_ref(),
            &gq.ctx.cipher,
            "applied-one",
            &deletion,
            None,
        )
        .await
        .unwrap();
    let forced = ForcedOverwrite {
        ref_name: "refs/heads/main".to_string(),
        side: Side::Local,
        overwritten_sha: SHA.to_string(),
        written_sha: "2222222222222222222222222222222222222222".to_string(),
        created_at: now(),
        forced_by: "alice".to_string(),
        policy: None,
        status: ForcedStatus::Applied,
        restored_by: None,
        restored_at: None,
    };
    collection("forced-overwrites")
        .put(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "local-forced", &forced, None)
        .await
        .unwrap();
}

/// The delete as `style/app.js` sends a `data-async` submit.
async fn delete_async(gq: &Instance, session: &Session, mirror: &ExternalMirror, confirm: bool) -> Page {
    let mut fields = vec![
        ("csrf", session.csrf.as_str()),
        ("conf_action", "delete_mirror"),
        ("mirror_id", mirror.id.as_str()),
    ];
    if confirm {
        fields.push(("confirm_purge", "1"));
    }
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&fields)
        .finish();
    let request = Request::post(format!("/{REPO}"))
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(body))
        .unwrap();
    gitquarry_test_support::send(&gq.app, request).await
}

async fn exists(gq: &Instance, mirror: &ExternalMirror) -> bool {
    let uid = gq.resolved().await.uid;
    gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .is_some()
}

async fn record_count(gq: &Instance, mirror: &ExternalMirror) -> usize {
    let uid = gq.resolved().await.uid;
    list_pending(&gq.ctx, &uid, &mirror.id).await.unwrap().len()
        + list_forced(&gq.ctx, &uid, &mirror.id).await.unwrap().len()
}

async fn deletions_audited(gq: &Instance) -> Vec<AuditEntry> {
    gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action == "mirror.delete")
        .collect()
}

#[tokio::test]
async fn a_mirror_without_records_is_deleted_and_audited() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    let alice = gq.login("alice").await;

    let page = delete_async(&gq, &alice, &mirror, false).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.starts_with(r#"<div id="mirrors-section">"#), "{}", page.body);
    assert!(!exists(&gq, &mirror).await);
    let audited = deletions_audited(&gq).await;
    assert_eq!(audited.len(), 1, "{audited:?}");
    assert!(
        audited[0]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("purged 0 record(s)"),
        "{audited:?}"
    );
}

#[tokio::test]
async fn restorable_records_ask_for_confirmation_and_delete_nothing() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    restorable_records(&gq, &mirror).await;
    let alice = gq.login("alice").await;

    let page = delete_async(&gq, &alice, &mirror, false).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.starts_with(r#"<div id="mirrors-section">"#), "{}", page.body);
    assert!(page.body.contains(r#"name="confirm_purge" value="1""#), "{}", page.body);
    assert!(
        page.body
            .contains("1 applied deletion(s) and 1 forced overwrite(s) that can be restored"),
        "{}",
        page.body
    );
    assert!(!page.body.contains(SENTINEL));
    assert!(exists(&gq, &mirror).await);
    assert_eq!(record_count(&gq, &mirror).await, 2);
    assert!(deletions_audited(&gq).await.is_empty());

    let plain = gq
        .save(&alice, &[("conf_action", "delete_mirror"), ("mirror_id", &mirror.id)])
        .await;
    assert_eq!(plain.status, StatusCode::OK, "{}", plain.body);
    assert!(plain.body.contains("confirm below to delete it"), "{}", plain.body);
    assert!(
        plain.body.contains(r#"name="confirm_purge" value="1""#),
        "{}",
        plain.body
    );
    assert!(exists(&gq, &mirror).await);
}

#[tokio::test]
async fn the_confirmed_deletion_purges_the_records_and_audits_the_counts() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    restorable_records(&gq, &mirror).await;
    let alice = gq.login("alice").await;

    let page = delete_async(&gq, &alice, &mirror, true).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(!page.body.contains("confirm_purge"), "{}", page.body);
    assert!(!exists(&gq, &mirror).await);
    assert_eq!(record_count(&gq, &mirror).await, 0);
    let uid = gq.resolved().await.uid;
    let left = gitquarry_core::storage::list_all_keys(
        gq.ctx.backend().as_ref(),
        &format!("{REPOS_PREFIX}/{uid}/mirrors/{}/", mirror.id),
    )
    .await
    .unwrap();
    assert!(left.is_empty(), "{left:?}");
    let audited = deletions_audited(&gq).await;
    assert_eq!(audited.len(), 1, "{audited:?}");
    let detail = audited[0].detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains(
            "purged 2 record(s) (1 restorable deletion(s), 1 restorable forced overwrite(s), 0 pending deletion(s))"
        ),
        "{detail}"
    );
    assert!(!format!("{audited:?}").contains(SENTINEL));
}

#[tokio::test]
async fn only_the_owner_tier_may_delete_and_only_with_csrf() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    restorable_records(&gq, &mirror).await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    let maint = gq.login("maint").await;
    for confirm in [false, true] {
        assert_eq!(
            delete_async(&gq, &maint, &mirror, confirm).await.status,
            StatusCode::FORBIDDEN
        );
    }
    let alice = gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(
        delete_async(&gq, &forged, &mirror, true).await.status,
        StatusCode::BAD_REQUEST
    );
    assert!(exists(&gq, &mirror).await);
    assert_eq!(record_count(&gq, &mirror).await, 2);
    assert!(deletions_audited(&gq).await.is_empty());
}
