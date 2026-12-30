//! The deletion half of the mirrors tab: retention days, the Auto warning,
//! branches and tags apart with their reasons, the queue with approve and
//! discard, and the applied history with restore. Owner-only and CSRF-bound
//! like every action on the tab, and the token never in the page.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_mirror_external::access::{
    self, ExternalMirror, ExternalMirrorProvider, RefDeletionMode, RefStatusReason, RefSyncStatus, SyncDirection,
};
use gitquarry_mirror_external::deletion::{
    DeletionCandidate, DeletionClass, DeletionDecision, DeletionPlan, DeletionSide, PendingDeletion, PendingKind,
    PendingStatus, list_pending, record_pending,
};
use gitquarry_test_support::PASSWORD;
use gitquarry_test_support::Work;

const SENTINEL: &str = "ghp_SENTINEL_TOKEN_12345";
const OLD: &str = "1111111111111111111111111111111111111111";

async fn seed(gq: &Instance, deletions: RefDeletionMode) -> ExternalMirror {
    let uid = gq.resolved().await.uid;
    gitquarry_mirror_external::domain::create(
        &gq.ctx,
        &uid,
        ExternalMirror {
            remote_url: "https://github.com/acme/demo.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            provider: ExternalMirrorProvider::GitHub,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            label: "backup".to_string(),
            deletions,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn page(gq: &Instance) -> String {
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_mirrors"), Some(&root)).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

fn candidate(ref_name: &str, side: DeletionSide) -> DeletionCandidate {
    DeletionCandidate {
        ref_name: ref_name.to_string(),
        side,
        expected_sha: OLD.to_string(),
        class: DeletionClass::of_ref(ref_name).unwrap(),
    }
}

async fn queue(gq: &Instance, mirror: &ExternalMirror, candidates: Vec<DeletionCandidate>) {
    let plan = DeletionPlan {
        candidates,
        decision: DeletionDecision::Queue,
        excluded: Default::default(),
    };
    let uid = gq.resolved().await.uid;
    record_pending(&gq.ctx, &uid, mirror, &plan).await.unwrap();
}

async fn records(gq: &Instance, mirror: &ExternalMirror) -> Vec<PendingDeletion> {
    let uid = gq.resolved().await.uid;
    list_pending(&gq.ctx, &uid, &mirror.id).await.unwrap()
}

/// The record of an applied deletion, written the way the sync writes one.
async fn store_applied(gq: &Instance, mirror: &ExternalMirror, ref_name: &str, sha: &str) {
    store_applied_on(gq, mirror, DeletionSide::Local, "applied-one", ref_name, sha).await;
}

async fn store_applied_on(
    gq: &Instance,
    mirror: &ExternalMirror,
    side: DeletionSide,
    object: &str,
    ref_name: &str,
    sha: &str,
) {
    let uid = gq.resolved().await.uid;
    let collection = s3db::Collection::new_owned(format!(
        "{}/{uid}/mirrors/{}/pending-deletions",
        gitquarry_core::storage::REPOS_PREFIX,
        mirror.id
    ));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let at = gitquarry_core::storage::audit::format_unix_secs(now);
    let record = PendingDeletion {
        ref_name: ref_name.to_string(),
        side,
        expected_sha: sha.to_string(),
        class: DeletionClass::of_ref(ref_name).unwrap(),
        created_at: at.clone(),
        status: PendingStatus::Applied,
        decided_by: Some(format!("mirror:{}", mirror.id)),
        decided_at: Some(at),
        ..Default::default()
    };
    let _ = collection
        .put(gq.ctx.backend().as_ref(), &gq.ctx.cipher, object, &record, None)
        .await
        .unwrap();
}

/// A release (or, with `asset`, an asset) deletion queued the way the
/// release pass queues one, under the name it gives it.
async fn store_release_entry(gq: &Instance, mirror: &ExternalMirror, asset: Option<&str>, precondition: &str) {
    let uid = gq.resolved().await.uid;
    let collection = s3db::Collection::new_owned(format!(
        "{}/{uid}/mirrors/{}/pending-deletions",
        gitquarry_core::storage::REPOS_PREFIX,
        mirror.id
    ));
    let hex = |text: &str| text.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    let (name, class, side) = match asset {
        None => (
            format!("release-local-{}", hex("v1")),
            DeletionClass::Release,
            DeletionSide::Local,
        ),
        Some(asset) => (
            format!("asset-remote-{}-{}", hex("v1"), hex(asset)),
            DeletionClass::Asset,
            DeletionSide::Remote,
        ),
    };
    let entry = PendingDeletion {
        side,
        class,
        created_at: "2026-12-01T00:00:00Z".to_string(),
        kind: PendingKind::Release,
        tag: "v1".to_string(),
        asset: asset.map(str::to_string),
        precondition: precondition.to_string(),
        ..Default::default()
    };
    let _ = collection
        .put(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &name, &entry, None)
        .await
        .unwrap();
}

fn entries_of(html: &str, action: &str) -> String {
    let at = html
        .find(&format!(r#"value="{action}""#))
        .unwrap_or_else(|| panic!("no {action} form: {html}"));
    let rest = &html[at..];
    let start = rest.find(r#"name="deletion_entries" value=""#).unwrap() + r#"name="deletion_entries" value=""#.len();
    let end = rest[start..].find('"').unwrap();
    rest[start..start + end].to_string()
}

#[tokio::test]
async fn the_form_takes_retention_days_and_warns_about_auto() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let added = gq
        .save(
            &root,
            &[
                ("conf_action", "add_mirror"),
                ("reauth", PASSWORD),
                ("remote_url", "https://github.com/acme/demo.git"),
                ("token", SENTINEL),
                ("label", "backup"),
                ("direction", "bidirectional"),
                ("deletions", "auto"),
                ("applied_retention_days", "90"),
            ],
        )
        .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    assert!(!added.body.contains(SENTINEL));
    let uid = gq.resolved().await.uid;
    let stored = &gitquarry_mirror_external::domain::list(&gq.ctx, &uid).await.unwrap()[0];
    assert_eq!(stored.applied_retention_days, Some(90));
    assert_eq!(stored.deletions, RefDeletionMode::Auto);

    let html = page(&gq).await;
    assert!(
        html.contains(r#"name="applied_retention_days" min="1" max="365" value="90""#),
        "{html}"
    );
    assert!(
        html.contains(r#"class="flash flash-warn" role="alert">Warning: with automatic deletions"#),
        "{html}"
    );
    assert!(html.contains("may delete local refs"), "{html}");
}

#[tokio::test]
async fn the_form_sets_the_release_trash_retention_and_an_older_page_keeps_it() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let id = seed(&gq, RefDeletionMode::Off).await.id;
    let uid = gq.resolved().await.uid;
    let stored = async || {
        let (mirror, etag) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &id)
            .await
            .unwrap()
            .unwrap();
        (mirror.release_trash_retention_days, etag)
    };
    assert_eq!(stored().await.0, None);

    for (posted, expected) in [
        (Some("0"), Some(0)),
        // A page loaded before the field existed: "never" must survive it.
        (None, Some(0)),
        (Some("366"), Some(0)),
        (Some("many"), Some(0)),
        (Some("90"), Some(90)),
        (Some(""), None),
    ] {
        let etag = stored().await.1;
        let mut fields = vec![
            ("conf_action", "edit_mirror"),
            ("reauth", PASSWORD),
            ("mirror_id", id.as_str()),
            ("mirror_etag", etag.as_str()),
            ("remote_url", "https://github.com/acme/demo.git"),
            ("token", ""),
            ("direction", "bidirectional"),
        ];
        fields.extend(posted.map(|days| ("release_trash_retention_days", days)));
        let saved = gq.save(&root, &fields).await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        let refused = matches!(posted, Some("366" | "many"));
        assert_eq!(saved.body.contains("flash-err"), refused, "{posted:?}: {}", saved.body);
        assert_eq!(stored().await.0, expected, "{posted:?}");
    }
    let html = page(&gq).await;
    assert!(
        html.contains(r#"name="release_trash_retention_days" min="0" max="365""#),
        "{html}"
    );
}

#[tokio::test]
async fn a_retention_out_of_range_or_not_a_number_is_refused() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    for (days, expected) in [
        ("0", "between 1 and 365"),
        ("366", "between 1 and 365"),
        ("many", "must be a number"),
    ] {
        let refused = gq
            .save(
                &root,
                &[
                    ("conf_action", "add_mirror"),
                    ("reauth", PASSWORD),
                    ("remote_url", "https://github.com/acme/demo.git"),
                    ("token", SENTINEL),
                    ("applied_retention_days", days),
                ],
            )
            .await;
        assert!(refused.body.contains("flash-err"), "{days}: {}", refused.body);
        assert!(refused.body.contains(expected), "{days}: {}", refused.body);
        assert!(!refused.body.contains(SENTINEL));
    }
    let uid = gq.resolved().await.uid;
    assert!(
        gitquarry_mirror_external::domain::list(&gq.ctx, &uid)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn refs_are_listed_as_branches_and_tags_with_their_reason() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    let uid = gq.resolved().await.uid;
    for (ref_name, status, reason) in [
        ("refs/heads/main", RefSyncStatus::InSync, None),
        (
            "refs/heads/gone",
            RefSyncStatus::Diverged,
            Some(RefStatusReason::DeletionPending),
        ),
        ("refs/tags/v1", RefSyncStatus::Diverged, Some(RefStatusReason::TagMoved)),
    ] {
        access::set_ref_status_with_reason(
            gq.ctx.backend().as_ref(),
            &gq.ctx.cipher,
            &uid,
            &mirror.id,
            ref_name,
            status,
            reason,
        )
        .await
        .unwrap();
    }
    let html = page(&gq).await;
    let branches = html.find("<strong>branches</strong>").expect(&html);
    let tags = html.find("<strong>tags</strong>").expect(&html);
    let (main, gone, v1) = (
        html.find("refs/heads/main").unwrap(),
        html.find("refs/heads/gone").unwrap(),
        html.find("refs/tags/v1").unwrap(),
    );
    assert!(branches < main && main < tags && gone < tags && tags < v1, "{html}");
    assert!(html.contains("deletion waiting for approval"), "{html}");
    assert!(
        html.contains("the tag points elsewhere on one side and was not moved"),
        "{html}"
    );
}

#[tokio::test]
async fn queued_deletions_show_and_the_owner_can_approve_them() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    queue(
        &gq,
        &mirror,
        vec![
            candidate("refs/heads/old", DeletionSide::Local),
            candidate("refs/tags/v0", DeletionSide::Remote),
        ],
    )
    .await;
    let html = page(&gq).await;
    assert!(html.contains("pending deletions"), "{html}");
    assert!(
        html.contains("refs/heads/old") && html.contains("refs/tags/v0"),
        "{html}"
    );
    assert!(
        html.contains("approve deletions") && html.contains(">discard<"),
        "{html}"
    );
    assert!(!html.contains(SENTINEL));

    let entries = entries_of(&html, "approve_deletions");
    let alice = gq.login("alice").await;
    let done = gq
        .save(
            &alice,
            &[
                ("conf_action", "approve_deletions"),
                ("mirror_id", &mirror.id),
                ("deletion_entries", &entries),
            ],
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(done.body.contains("2 deletions approved"), "{}", done.body);
    assert!(!done.body.contains(SENTINEL));
    let stored = records(&gq, &mirror).await;
    assert!(stored.iter().all(|r| r.status == PendingStatus::Approved), "{stored:?}");
    assert!(
        stored.iter().all(|r| r.decided_by.as_deref() == Some("alice")),
        "{stored:?}"
    );
    assert!(!page(&gq).await.contains(r#"value="approve_deletions""#));
}

#[tokio::test]
async fn discard_cancels_the_queued_deletions() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    queue(&gq, &mirror, vec![candidate("refs/heads/old", DeletionSide::Local)]).await;
    let entries = entries_of(&page(&gq).await, "discard_deletions");
    let root = gq.login("root").await;
    let done = gq
        .save(
            &root,
            &[
                ("conf_action", "discard_deletions"),
                ("mirror_id", &mirror.id),
                ("deletion_entries", &entries),
            ],
        )
        .await;
    assert!(done.body.contains("1 deletion discarded"), "{}", done.body);
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Cancelled);
}

/// A run that re-planned the ref at another sha since the page loaded makes
/// the click refuse, with its own text, and decide nothing.
#[tokio::test]
async fn an_approval_of_a_replanned_ref_is_refused() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    queue(&gq, &mirror, vec![candidate("refs/heads/old", DeletionSide::Local)]).await;
    let root = gq.login("root").await;
    let stale = format!("local {} refs/heads/old", "2".repeat(40));
    let refused = gq
        .save(
            &root,
            &[
                ("conf_action", "approve_deletions"),
                ("mirror_id", &mirror.id),
                ("deletion_entries", &stale),
            ],
        )
        .await;
    assert!(
        refused.body.contains("changed since the deletion was planned"),
        "{}",
        refused.body
    );
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Pending);
}

#[tokio::test]
async fn malformed_entries_are_refused_at_the_edge() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    queue(&gq, &mirror, vec![candidate("refs/heads/old", DeletionSide::Local)]).await;
    let root = gq.login("root").await;
    for entries in [
        "local nothex refs/heads/old".to_string(),
        format!("nowhere {OLD} refs/heads/old"),
        format!("local {OLD} refs/heads/../x"),
        format!("local {OLD} --upload-pack=x"),
        format!("local {OLD} refs/heads/a b"),
    ] {
        let refused = gq
            .save(
                &root,
                &[
                    ("conf_action", "approve_deletions"),
                    ("mirror_id", &mirror.id),
                    ("deletion_entries", &entries),
                ],
            )
            .await;
        assert!(
            refused.body.contains("not valid; reload the page"),
            "{entries}: {}",
            refused.body
        );
    }
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Pending);
}

#[tokio::test]
async fn only_the_owner_decides_and_only_with_the_csrf_token() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    queue(&gq, &mirror, vec![candidate("refs/heads/old", DeletionSide::Local)]).await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    let entries = format!("local {OLD} refs/heads/old");
    let restore = [
        ("conf_action", "restore_deletion"),
        ("mirror_id", mirror.id.as_str()),
        ("restore_side", "local"),
        ("restore_ref", "refs/heads/old"),
        ("restore_sha", OLD),
    ];
    for action in ["approve_deletions", "discard_deletions"] {
        let fields = [
            ("conf_action", action),
            ("mirror_id", mirror.id.as_str()),
            ("deletion_entries", entries.as_str()),
        ];
        let maint = gq.login("maint").await;
        assert_eq!(gq.save(&maint, &fields).await.status, StatusCode::FORBIDDEN, "{action}");
        let alice = gq.login("alice").await;
        let forged = Session {
            cookie: alice.cookie.clone(),
            csrf: String::new(),
        };
        assert_eq!(
            gq.save(&forged, &fields).await.status,
            StatusCode::BAD_REQUEST,
            "{action}"
        );
    }
    let maint = gq.login("maint").await;
    assert_eq!(gq.save(&maint, &restore).await.status, StatusCode::FORBIDDEN);
    let alice = gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(gq.save(&forged, &restore).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Pending);
}

#[tokio::test]
async fn an_unknown_mirror_is_a_404() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(&root, &[("conf_action", "approve_deletions"), ("mirror_id", "nope")])
        .await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_applied_deletion_lists_with_a_restore_button_and_restores() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Auto).await;
    let sha = "0".repeat(40);
    // The ref is back at the recorded sha, so the restore only marks the
    // record: no object has to be in the repo's packs.
    gq.set_refs(&["refs/heads/gone"], None).await;
    store_applied(&gq, &mirror, "refs/heads/gone", &sha).await;

    let html = page(&gq).await;
    assert!(html.contains("applied deletions"), "{html}");
    assert!(html.contains(r#"value="restore_deletion""#), "{html}");
    assert!(html.contains(r#"name="restore_ref" value="refs/heads/gone""#), "{html}");
    assert!(html.contains(&format!(r#"name="restore_sha" value="{sha}""#)), "{html}");

    let alice = gq.login("alice").await;
    let done = gq
        .save(
            &alice,
            &[
                ("conf_action", "restore_deletion"),
                ("mirror_id", &mirror.id),
                ("restore_side", "local"),
                ("restore_ref", "refs/heads/gone"),
                ("restore_sha", &sha),
            ],
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(done.body.contains("already exists at that commit"), "{}", done.body);
    assert!(!done.body.contains(SENTINEL));
    let stored = records(&gq, &mirror).await;
    assert_eq!(stored[0].status, PendingStatus::Restored);
    assert_eq!(stored[0].restored_by.as_deref(), Some("alice"));
    let html = page(&gq).await;
    assert!(html.contains("restored by alice"), "{html}");
    assert!(!html.contains(r#"value="restore_deletion""#), "{html}");
}

#[tokio::test]
async fn a_restore_the_repo_cant_honour_says_why_and_changes_nothing() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Auto).await;
    store_applied(&gq, &mirror, "refs/heads/gone", OLD).await;
    let root = gq.login("root").await;
    let fields = |ref_name: &'static str, sha: &'static str| {
        vec![
            ("conf_action", "restore_deletion"),
            ("mirror_id", mirror.id.as_str()),
            ("restore_side", "local"),
            ("restore_ref", ref_name),
            ("restore_sha", sha),
        ]
    };
    let no_objects = gq.save(&root, &fields("refs/heads/gone", OLD)).await;
    assert!(
        no_objects.body.contains("no longer in this repo"),
        "{}",
        no_objects.body
    );
    let unknown = gq.save(&root, &fields("refs/heads/never", OLD)).await;
    assert!(
        unknown
            .body
            .contains("can be restored (none, restored already, expired or on a former remote)"),
        "{}",
        unknown.body
    );
    let malformed = gq.save(&root, &fields("refs/heads/a b", OLD)).await;
    assert!(
        malformed.body.contains("not valid; reload the page"),
        "{}",
        malformed.body
    );
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Applied);
}

#[tokio::test]
async fn a_deleted_branch_whose_name_is_taken_is_restored_under_the_name_typed() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Auto).await;
    let work = Work::new().await;
    let lost = work.commit(&[("f.txt", "one\n")], "one").await;
    let main = work.commit(&[("f.txt", "two\n")], "two").await;
    work.push(&gq.resolved().await, "refs/heads/main").await;
    store_applied(&gq, &mirror, "refs/heads/main", &lost).await;
    assert!(page(&gq).await.contains(r#"name="restore_as""#));
    let root = gq.login("root").await;
    let restore = async |name: &str| {
        let fields = [
            ("conf_action", "restore_deletion"),
            ("mirror_id", mirror.id.as_str()),
            ("restore_side", "local"),
            ("restore_ref", "refs/heads/main"),
            ("restore_sha", lost.as_str()),
            ("restore_as", name),
        ];
        gq.save(&root, &fields).await.body
    };

    for (name, says) in [
        ("", "restore it under another name"),
        ("main", "restore it under another name"),
        ("a..b", "not valid for a branch or tag"),
        ("refs/notes/x", "not valid for a branch or tag"),
        ("refs/tags/v1", "a branch is only restored as a branch"),
    ] {
        let body = restore(name).await;
        assert!(body.contains("flash-err") && body.contains(says), "{name:?}: {body}");
    }
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Applied);

    let body = restore(" rescued ").await;
    assert!(body.contains("ref refs/heads/rescued restored"), "{body}");
    let (manifest, _etag) = gq.resolved().await.remote.get_manifest().await.unwrap();
    let expected = [("refs/heads/main", main), ("refs/heads/rescued", lost.clone())];
    assert_eq!(
        manifest.refs,
        expected.map(|(name, sha)| (name.to_string(), sha)).into()
    );
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Restored);
}

#[tokio::test]
async fn queued_release_and_asset_deletions_show_and_the_owner_can_approve_them() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    queue(&gq, &mirror, vec![candidate("refs/tags/v1", DeletionSide::Local)]).await;
    store_release_entry(&gq, &mirror, None, "etag-of-v1").await;
    store_release_entry(&gq, &mirror, Some("my app.bin"), "4242").await;
    let html = page(&gq).await;
    assert!(
        html.contains("refs/tags/v1") && html.contains("release v1<") && html.contains("release v1, asset my app.bin"),
        "{html}"
    );

    let entries = entries_of(&html, "approve_deletions");
    let alice = gq.login("alice").await;
    let done = gq
        .save(
            &alice,
            &[
                ("conf_action", "approve_deletions"),
                ("mirror_id", &mirror.id),
                ("deletion_entries", &entries),
            ],
        )
        .await;
    assert!(done.body.contains("3 deletions approved"), "{}", done.body);
    let stored = records(&gq, &mirror).await;
    assert_eq!(stored.len(), 3, "{stored:?}");
    assert!(
        stored
            .iter()
            .all(|r| r.status == PendingStatus::Approved && r.decided_by.as_deref() == Some("alice")),
        "{stored:?}"
    );
}

/// A pass that queued the release again at another etag since the page
/// loaded makes the click refuse, with the release's own text.
#[tokio::test]
async fn an_approval_of_a_release_that_moved_on_is_refused() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    store_release_entry(&gq, &mirror, None, "etag-now").await;
    let root = gq.login("root").await;
    let stale = format!("release local etag-before {}", "7631");
    let refused = gq
        .save(
            &root,
            &[
                ("conf_action", "discard_deletions"),
                ("mirror_id", &mirror.id),
                ("deletion_entries", &stale),
            ],
        )
        .await;
    assert!(
        refused
            .body
            .contains("the release changed since the deletion was planned"),
        "{}",
        refused.body
    );
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Pending);
}

#[tokio::test]
async fn malformed_release_entries_are_refused_at_the_edge() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    store_release_entry(&gq, &mirror, None, "etag-now").await;
    let root = gq.login("root").await;
    for entries in [
        "release local etag-now 763".to_string(),
        "release local etag-now zz31".to_string(),
        "release nowhere etag-now 7631".to_string(),
        "release local etag-now 2e2e2f78".to_string(),
        "release local etag-now 7631 2e2e2f78".to_string(),
        "release local  7631".to_string(),
        "release local etag-now 7631 6131 extra".to_string(),
    ] {
        let refused = gq
            .save(
                &root,
                &[
                    ("conf_action", "approve_deletions"),
                    ("mirror_id", &mirror.id),
                    ("deletion_entries", &entries),
                ],
            )
            .await;
        assert!(
            refused.body.contains("not valid; reload the page"),
            "{entries}: {}",
            refused.body
        );
    }
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Pending);
}

#[tokio::test]
async fn the_preview_names_the_releases_a_run_would_queue() {
    use gitquarry_core::domain::release;
    use gitquarry_core::storage::settings;
    use gitquarry_i18n::Locale;
    use gitquarry_mirror_external::engine::{SyncTrigger, sync_repo_mirrors};
    use gitquarry_test_support::fake_github::FakeGitHub;

    let gq = Instance::new().await;
    let repo = gq.resolved().await;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    gitquarry_test_support::git(work.path(), &["tag", "v1"]).await;
    work.push(&repo, "refs/heads/main").await;
    let backend = gq.ctx.backend();
    let (mut allowed, etag) = settings::get_settings(backend.as_ref(), &gq.ctx.cipher).await.unwrap();
    allowed.mirror_extra_hosts.push("http://127.0.0.1".to_string());
    let _ = settings::put_settings(backend.as_ref(), &allowed, etag.as_deref(), &gq.ctx.cipher)
        .await
        .unwrap();
    let fake = FakeGitHub::start("acme", "demo").await;
    let mirror = gitquarry_mirror_external::domain::create(
        &gq.ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: fake.repo_url("acme", "demo"),
            token: gitquarry_mirror_external::publish::MirrorToken::new(fake.token.clone()),
            provider: ExternalMirrorProvider::GitHub,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            sync_releases: true,
            deletions: RefDeletionMode::Confirm,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let _ = release::create(&gq.ctx, &repo, "v1", "One", "", false, false, "alice", Locale::En)
        .await
        .unwrap();
    for _ in 0..2 {
        sync_repo_mirrors(&gq.ctx, &repo, SyncTrigger::Sweep).await.unwrap();
    }
    assert_eq!(fake.releases().len(), 1);

    let alice = gq.login("alice").await;
    let fields = [("conf_action", "preview_deletions"), ("mirror_id", mirror.id.as_str())];
    let nothing = gq.save(&alice, &fields).await;
    assert!(
        nothing.body.contains("the next run would delete nothing."),
        "{}",
        nothing.body
    );

    release::delete(&repo, "v1").await.unwrap();
    let preview = gq.save(&alice, &fields).await;
    assert!(
        preview
            .body
            .contains("of the releases, it would queue for approval: release v1 (on the remote)"),
        "{}",
        preview.body
    );
    assert!(!preview.body.contains("would delete nothing"), "{}", preview.body);
    assert_eq!(fake.releases().len(), 1);
    assert!(records(&gq, &mirror).await.is_empty(), "a preview queued a deletion");
}

/// An owner's repo whose mirror has synced `main` with the forge and still
/// holds `feature` and `topic`, which the forge lacks although they were
/// synced once.
async fn deleted_on_the_forge(
    gq: &Instance,
    settle: impl FnOnce(&mut ExternalMirror),
) -> (gitquarry_test_support::fake_github::FakeGitHub, ExternalMirror) {
    use gitquarry_core::storage::settings;
    use gitquarry_mirror_external::engine::{SyncTrigger, sync_repo_mirrors};
    use gitquarry_test_support::fake_github::FakeGitHub;

    let repo = gq.resolved().await;
    let work = Work::new().await;
    let sha = work.commit(&[("f.txt", "one\n")], "one").await;
    work.push(&repo, "refs/heads/main").await;
    let backend = gq.ctx.backend();
    let (mut allowed, etag) = settings::get_settings(backend.as_ref(), &gq.ctx.cipher).await.unwrap();
    allowed.mirror_extra_hosts.push("http://127.0.0.1".to_string());
    let _ = settings::put_settings(backend.as_ref(), &allowed, etag.as_deref(), &gq.ctx.cipher)
        .await
        .unwrap();
    let fake = FakeGitHub::start("acme", "demo").await;
    let created = gitquarry_mirror_external::domain::create(
        &gq.ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: fake.repo_url("acme", "demo"),
            token: gitquarry_mirror_external::publish::MirrorToken::new(fake.token.clone()),
            provider: ExternalMirrorProvider::GitHub,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            deletions: RefDeletionMode::Auto,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    sync_repo_mirrors(&gq.ctx, &repo, SyncTrigger::Sweep).await.unwrap();
    for name in ["feature", "topic"] {
        gitquarry_test_support::git(work.path(), &["branch", name]).await;
    }
    work.push(&repo, "refs/heads/main").await;
    let (mut mirror, etag) = gitquarry_mirror_external::domain::get(&gq.ctx, &repo.uid, &created.id)
        .await
        .unwrap()
        .unwrap();
    for name in ["refs/heads/feature", "refs/heads/topic"] {
        mirror.last_synced.insert(name.to_string(), sha.clone());
    }
    settle(&mut mirror);
    // Straight into the collection: saving keeps what the sync last wrote.
    let _ = s3db::Collection::new_owned(format!(
        "{}/{}/mirrors",
        gitquarry_core::storage::REPOS_PREFIX,
        repo.uid
    ))
    .put(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &mirror.id,
        &mirror,
        Some(&etag),
    )
    .await
    .unwrap();
    (fake, mirror)
}

#[tokio::test]
async fn the_preview_says_the_first_run_with_deletions_deletes_nothing() {
    let gq = Instance::new().await;
    let (_fake, mirror) = deleted_on_the_forge(&gq, |m| m.deletions_ready = false).await;

    let alice = gq.login("alice").await;
    let fields = [("conf_action", "preview_deletions"), ("mirror_id", mirror.id.as_str())];
    let preview = gq.save(&alice, &fields).await;

    assert!(
        preview
            .body
            .contains("the first run with deletions on deletes and queues nothing; the one after may: refs/heads/feature, refs/heads/topic"),
        "{}",
        preview.body
    );
    assert!(!preview.body.contains("the next run would delete:"), "{}", preview.body);
}

#[tokio::test]
async fn deletions_a_breaker_held_back_show_in_the_readers_language_and_not_as_a_failure() {
    use gitquarry_mirror_external::engine::{SyncTrigger, sync_repo_mirrors};

    let gq = Instance::new().await;
    let (_fake, mirror) = deleted_on_the_forge(&gq, |m| m.max_deletions_per_run = Some(1)).await;
    sync_repo_mirrors(&gq.ctx, &gq.resolved().await, SyncTrigger::Sweep)
        .await
        .unwrap();

    let mut root = gq.login("root").await;
    let session = root.cookie.clone();
    for (locale, badge, text, flashed) in [
        (
            "en",
            "held back",
            "over the cap of 1 per run, nothing was deleted",
            "the deletions are over the cap",
        ),
        (
            "es",
            "retenido",
            "superan el tope de 1 por ejecución, no se ha borrado nada",
            "los borrados superan el tope",
        ),
    ] {
        root.cookie = format!("{session}; locale={locale}");
        let page = gq.get(&settings_url("settings_mirrors"), Some(&root)).await;
        assert!(page.body.contains(badge), "{locale}: {}", page.body);
        assert!(page.body.contains(text), "{locale}: {}", page.body);
        assert!(
            !page.body.contains("sync failed") && !page.body.contains("sync fallido"),
            "{locale}"
        );

        let sync = [
            ("conf_action", "sync_mirror_now"),
            ("reauth", PASSWORD),
            ("mirror_id", mirror.id.as_str()),
        ];
        let flash = gq.save(&root, &sync).await;
        assert!(flash.body.contains(&format!("<span>{flashed}")), "{}", flash.body);
        assert!(
            !flash.body.contains("<span>deletions blocked"),
            "{locale}: {}",
            flash.body
        );
    }
}

/// The same 403 as any other change to an archived repo, not the mirror's own
/// policy text, for a deletion on either side.
#[tokio::test]
async fn an_archived_repo_restores_no_deleted_ref() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Auto).await;
    store_applied(&gq, &mirror, "refs/heads/gone", OLD).await;
    store_applied_on(
        &gq,
        &mirror,
        DeletionSide::Remote,
        "applied-two",
        "refs/heads/gone",
        OLD,
    )
    .await;
    gitquarry_test_support::set_archived(&gq.ctx, &gq.resolved().await, true).await;
    let root = gq.login("root").await;
    for side in ["local", "remote"] {
        let fields = [
            ("conf_action", "restore_deletion"),
            ("mirror_id", mirror.id.as_str()),
            ("restore_side", side),
            ("restore_ref", "refs/heads/gone"),
            ("restore_sha", OLD),
        ];

        let refused = gq.save(&root, &fields).await;

        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{side}: {}", refused.body);
        assert!(refused.body.contains("unarchive it first"), "{}", refused.body);
    }
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Applied);
    let html = page(&gq).await;
    assert!(html.contains("applied deletions"), "{html}");
    assert!(!html.contains(r#"value="restore_deletion""#), "{html}");
    assert!(!html.contains("retention over"), "{html}");
}

/// A deletion can still be discarded, which writes to neither side.
#[tokio::test]
async fn an_archived_repo_approves_no_deletion() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, RefDeletionMode::Confirm).await;
    queue(&gq, &mirror, vec![candidate("refs/heads/old", DeletionSide::Remote)]).await;
    let entries = entries_of(&page(&gq).await, "approve_deletions");
    gitquarry_test_support::set_archived(&gq.ctx, &gq.resolved().await, true).await;
    let root = gq.login("root").await;
    let decide = |action: &'static str| {
        [
            ("conf_action", action),
            ("mirror_id", mirror.id.as_str()),
            ("deletion_entries", entries.as_str()),
        ]
    };

    let html = page(&gq).await;
    assert!(!html.contains(r#"value="approve_deletions""#), "{html}");
    assert!(html.contains(r#"value="discard_deletions""#), "{html}");
    let refused = gq.save(&root, &decide("approve_deletions")).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert!(refused.body.contains("unarchive it first"), "{}", refused.body);
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Pending);
    let preview = [("conf_action", "preview_deletions"), ("mirror_id", mirror.id.as_str())];
    let previewed = gq.save(&root, &preview).await;
    assert!(
        previewed.body.contains("nothing is deleted on either side"),
        "{}",
        previewed.body
    );

    let discarded = gq.save(&root, &decide("discard_deletions")).await;
    assert_eq!(discarded.status, StatusCode::OK, "{}", discarded.body);
    assert_eq!(records(&gq, &mirror).await[0].status, PendingStatus::Cancelled);
}
