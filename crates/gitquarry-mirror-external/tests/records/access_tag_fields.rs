//! The tag and deletion fields of `ExternalMirror` (#256): their defaults,
//! and how they read across binaries that do and don't know them.

use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, REPOS_PREFIX};
use gitquarry_mirror_external::access::*;
use gitquarry_test_support::{backend, cipher};
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// `ExternalMirror` as the 0.7.0 binary stores and reads it, before any of
/// the tag and deletion fields existed.
#[derive(Debug, Default, Serialize, Deserialize)]
struct MirrorV070 {
    #[serde(default)]
    id: String,
    #[serde(default)]
    remote_url: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    provider: ExternalMirrorProvider,
    #[serde(default)]
    direction: SyncDirection,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    label: String,
    #[serde(default)]
    branch_patterns: BTreeSet<String>,
    #[serde(default)]
    last_synced: BTreeMap<String, String>,
    #[serde(default)]
    ref_status: BTreeMap<String, RefSyncStatus>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    sync_merge_requests: bool,
    #[serde(default)]
    sync_releases: bool,
    #[serde(default)]
    release_status: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    mr_export_failures: BTreeMap<u64, u32>,
    #[serde(default)]
    mr_discovery_cursor: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

/// A later binary's mirror, carrying values this one has no variant for.
#[derive(Serialize)]
struct MirrorFromTheFuture {
    id: String,
    remote_url: String,
    token: String,
    deletions: String,
    on_diverge: BTreeMap<String, String>,
    ref_status: BTreeMap<String, RefSyncStatus>,
    ref_status_reasons: BTreeMap<String, String>,
}

fn uid() -> Uid {
    Uid::from("team/proj".to_string())
}

fn mirrors(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/mirrors"))
}

fn sample_mirror(id: &str) -> ExternalMirror {
    ExternalMirror {
        id: id.to_string(),
        remote_url: "https://github.com/acme/demo.git".to_string(),
        token: gitquarry_mirror_external::publish::MirrorToken::new("ghp_secret".to_string()),
        enabled: true,
        label: "backup".to_string(),
        ..Default::default()
    }
}

fn configured_mirror(id: &str) -> ExternalMirror {
    ExternalMirror {
        tag_patterns: BTreeSet::from(["v*".to_string(), "release/**".to_string()]),
        deletions: RefDeletionMode::Confirm,
        move_tags: true,
        max_deletions_per_run: Some(3),
        applied_retention_days: Some(7),
        on_diverge: ConflictPolicy {
            branches: OnDiverge::LocalWins,
            tags: OnDiverge::RemoteWins,
            releases: OnDiverge::NewestWins,
            assets: OnDiverge::Manual,
        },
        sync_priority: SyncPriority(90),
        ref_status: BTreeMap::from([("refs/tags/v1".to_string(), RefSyncStatus::Diverged)]),
        ref_status_reasons: BTreeMap::from([("refs/tags/v1".to_string(), RefStatusReason::TagMoved)]),
        ..sample_mirror(id)
    }
}

fn thirty_days() -> std::time::Duration {
    std::time::Duration::from_secs(30 * 24 * 60 * 60)
}

async fn read(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, id: &str) -> ExternalMirror {
    get_external_mirror(backend, cipher, uid, id)
        .await
        .unwrap()
        .0
        .expect("mirror stored")
}

#[test]
fn every_new_field_defaults_to_off_or_empty() {
    let mirror = ExternalMirror::default();
    for (class, level) in mirror.on_diverge.classes() {
        assert_eq!(level, OnDiverge::Manual, "{class}");
    }
    assert!(mirror.tag_patterns.is_empty());
    assert_eq!(mirror.deletions, RefDeletionMode::Off);
    assert!(!mirror.move_tags);
    assert_eq!(mirror.max_deletions_per_run, None);
    assert_eq!(mirror.applied_retention_days, None);
    assert_eq!(mirror.applied_retention(), thirty_days());
    assert_eq!(mirror.on_diverge, ConflictPolicy::default());
    assert_eq!(mirror.sync_priority, SyncPriority(50));
    assert!(mirror.ref_status_reasons.is_empty());
}

#[test]
fn the_default_cap_is_five_or_a_tenth_of_the_synced_refs_whichever_is_smaller() {
    let with_synced = |n: usize| ExternalMirror {
        last_synced: (0..n).map(|i| (format!("refs/tags/v{i}"), "a".repeat(40))).collect(),
        ..Default::default()
    };
    assert_eq!(with_synced(0).deletion_cap(), 0);
    assert_eq!(with_synced(3).deletion_cap(), 1);
    assert_eq!(with_synced(20).deletion_cap(), 2);
    assert_eq!(with_synced(41).deletion_cap(), 5);
    assert_eq!(with_synced(500).deletion_cap(), 5);
    let explicit = ExternalMirror {
        max_deletions_per_run: Some(40),
        ..with_synced(500)
    };
    assert_eq!(explicit.deletion_cap(), 40);
}

#[tokio::test]
async fn the_new_fields_round_trip_through_storage() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let (backend, cipher, uid) = (backend.as_ref(), cipher(), uid());
    let mirror = configured_mirror("m1");
    let _ = set_external_mirror(backend, &cipher, &uid, &mirror, None)
        .await
        .unwrap();

    let stored = read(backend, &cipher, &uid, "m1").await;
    assert_eq!(stored.tag_patterns, mirror.tag_patterns);
    assert_eq!(stored.deletions, RefDeletionMode::Confirm);
    assert!(stored.move_tags);
    assert_eq!(stored.max_deletions_per_run, Some(3));
    assert_eq!(stored.applied_retention_days, Some(7));
    assert_eq!(
        stored.applied_retention(),
        std::time::Duration::from_secs(7 * 24 * 60 * 60)
    );
    assert_eq!(stored.on_diverge, mirror.on_diverge);
    assert_eq!(stored.sync_priority, SyncPriority(90));
    assert_eq!(stored.ref_status_reasons, mirror.ref_status_reasons);
    assert!(!stored.sync_releases);
    assert!(stored.release_status.is_empty());
}

/// `sync_releases` is rejected for a provider with no release API, and
/// accepted with release state present for a real forge.
#[tokio::test]
async fn sync_releases_validation() {
    let mut mirror = sample_mirror("m9");
    mirror.provider = ExternalMirrorProvider::Other;
    mirror.sync_releases = true;
    let err = validate_external_mirror(&mirror).unwrap_err().to_string();
    assert!(err.contains("release API"), "{err}");

    mirror.provider = ExternalMirrorProvider::GitHub;
    mirror.release_status = BTreeMap::from([("v1.0.0".to_string(), ReleaseSyncState::Error("429".to_string()))]);
    validate_external_mirror(&mirror).unwrap();

    // Off by default on a fresh mirror.
    assert!(!sample_mirror("m10").sync_releases);
}

#[tokio::test]
async fn a_mirror_saved_by_0_7_0_reads_with_every_new_field_off() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let (backend, cipher, uid) = (backend.as_ref(), cipher(), uid());
    let old = MirrorV070 {
        id: "m1".to_string(),
        remote_url: "https://github.com/acme/demo.git".to_string(),
        token: "ghp_secret".to_string(),
        enabled: true,
        last_synced: BTreeMap::from([("refs/tags/v1".to_string(), "a".repeat(40))]),
        ..Default::default()
    };
    let _ = mirrors(&uid).put(backend, &cipher, "m1", &old, None).await.unwrap();

    let mirror = read(backend, &cipher, &uid, "m1").await;
    assert_eq!(mirror.remote_url, old.remote_url);
    assert_eq!(mirror.last_synced, old.last_synced);
    assert!(mirror.tag_patterns.is_empty());
    assert_eq!(mirror.deletions, RefDeletionMode::Off);
    assert!(!mirror.move_tags);
    assert_eq!(mirror.max_deletions_per_run, None);
    assert_eq!(mirror.applied_retention_days, None);
    assert_eq!(mirror.applied_retention(), thirty_days());
    assert_eq!(mirror.on_diverge, ConflictPolicy::default());
    assert_eq!(mirror.sync_priority, SyncPriority(50));
    assert!(mirror.ref_status_reasons.is_empty());
}

/// A downgrade: 0.7.0 reads the mirror, and its next rewrite (any sync
/// tick) leaves nothing of the new settings behind, so the upgraded binary
/// finds them all off again.
#[tokio::test]
async fn a_0_7_0_rewrite_drops_the_new_fields_back_to_off() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let (backend, cipher, uid) = (backend.as_ref(), cipher(), uid());
    let _ = set_external_mirror(backend, &cipher, &uid, &configured_mirror("m1"), None)
        .await
        .unwrap();

    let (old, etag) = mirrors(&uid).get::<MirrorV070>(backend, &cipher, "m1").await.unwrap();
    let old = old.expect("0.7.0 reads a mirror with fields it doesn't know");
    assert_eq!(old.remote_url, "https://github.com/acme/demo.git");
    let _ = mirrors(&uid)
        .put(backend, &cipher, "m1", &old, etag.as_deref())
        .await
        .unwrap();

    let mirror = read(backend, &cipher, &uid, "m1").await;
    assert!(mirror.tag_patterns.is_empty());
    assert_eq!(mirror.deletions, RefDeletionMode::Off);
    assert!(!mirror.move_tags);
    assert_eq!(mirror.max_deletions_per_run, None);
    assert_eq!(mirror.applied_retention_days, None);
    assert_eq!(mirror.applied_retention(), thirty_days());
    assert_eq!(mirror.on_diverge, ConflictPolicy::default());
    assert_eq!(mirror.sync_priority, SyncPriority(50));
    assert!(mirror.ref_status_reasons.is_empty());
}

#[tokio::test]
async fn values_from_a_later_binary_read_as_off_and_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let (backend, cipher, uid) = (backend.as_ref(), cipher(), uid());
    let later = MirrorFromTheFuture {
        id: "m1".to_string(),
        remote_url: "https://github.com/acme/demo.git".to_string(),
        token: "ghp_secret".to_string(),
        deletions: "purge".to_string(),
        on_diverge: BTreeMap::from([("tags".to_string(), "coin_flip".to_string())]),
        ref_status: BTreeMap::from([("refs/tags/v1".to_string(), RefSyncStatus::Diverged)]),
        ref_status_reasons: BTreeMap::from([("refs/tags/v1".to_string(), "signed_by_a_stranger".to_string())]),
    };
    let _ = mirrors(&uid).put(backend, &cipher, "m1", &later, None).await.unwrap();

    let mirror = read(backend, &cipher, &uid, "m1").await;
    assert_eq!(mirror.deletions, RefDeletionMode::Off);
    assert_eq!(mirror.on_diverge, ConflictPolicy::default());
    assert_eq!(
        mirror.ref_status_reasons.get("refs/tags/v1"),
        Some(&RefStatusReason::Unknown)
    );
}

/// A reason only ever explains the status it was written with: each write
/// that replaces a ref's status takes the reason with it.
#[tokio::test]
async fn replacing_a_refs_status_drops_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let (backend, cipher, uid) = (backend.as_ref(), cipher(), uid());
    let mut mirror = configured_mirror("m1");
    for tag in ["refs/tags/a", "refs/tags/b", "refs/tags/c"] {
        mirror.ref_status.insert(tag.to_string(), RefSyncStatus::Diverged);
        mirror
            .ref_status_reasons
            .insert(tag.to_string(), RefStatusReason::DeletedOneSide);
    }
    let _ = set_external_mirror(backend, &cipher, &uid, &mirror, None)
        .await
        .unwrap();

    set_ref_status(backend, &cipher, &uid, "m1", "refs/tags/a", RefSyncStatus::Diverged)
        .await
        .unwrap();
    update_last_synced(backend, &cipher, &uid, "m1", "refs/tags/b", &"b".repeat(40))
        .await
        .unwrap();
    forget_ref(backend, &cipher, &uid, "m1", "refs/tags/c").await.unwrap();

    let reasons = read(backend, &cipher, &uid, "m1").await.ref_status_reasons;
    assert_eq!(
        reasons,
        BTreeMap::from([("refs/tags/v1".to_string(), RefStatusReason::TagMoved)])
    );
}

#[tokio::test]
async fn a_status_written_with_its_reason_keeps_both_until_the_next_write() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let (backend, cipher, uid) = (backend.as_ref(), cipher(), uid());
    let _ = set_external_mirror(backend, &cipher, &uid, &sample_mirror("m1"), None)
        .await
        .unwrap();
    let tag = "refs/tags/v2";

    set_ref_status_with_reason(
        backend,
        &cipher,
        &uid,
        "m1",
        tag,
        RefSyncStatus::Diverged,
        Some(RefStatusReason::NotACommit),
    )
    .await
    .unwrap();
    let stored = read(backend, &cipher, &uid, "m1").await;
    assert_eq!(stored.ref_status.get(tag), Some(&RefSyncStatus::Diverged));
    assert_eq!(stored.ref_status_reasons.get(tag), Some(&RefStatusReason::NotACommit));

    set_ref_status_with_reason(
        backend,
        &cipher,
        &uid,
        "m1",
        tag,
        RefSyncStatus::Diverged,
        Some(RefStatusReason::TagMoved),
    )
    .await
    .unwrap();
    let stored = read(backend, &cipher, &uid, "m1").await;
    assert_eq!(stored.ref_status_reasons.get(tag), Some(&RefStatusReason::TagMoved));

    set_ref_status_with_reason(
        backend,
        &cipher,
        &uid,
        "m1",
        tag,
        RefSyncStatus::Error("remote rejected".to_string()),
        None,
    )
    .await
    .unwrap();
    let stored = read(backend, &cipher, &uid, "m1").await;
    assert_eq!(
        stored.ref_status.get(tag),
        Some(&RefSyncStatus::Error("remote rejected".to_string()))
    );
    assert_eq!(stored.ref_status_reasons.get(tag), None);
}

fn invalid(mirror: &ExternalMirror) -> String {
    validate_external_mirror(mirror).expect_err("refused").to_string()
}

#[test]
fn tag_patterns_take_short_names_and_globs_only() {
    let with_tags = |patterns: &[&str]| ExternalMirror {
        tag_patterns: patterns.iter().map(|p| p.to_string()).collect(),
        ..sample_mirror("m1")
    };
    validate_external_mirror(&with_tags(&["v*", "release/**", "1.0"])).unwrap();
    for bad in ["refs/tags/v*", "v?", "v[0-9]", "-v", "a..b", "v 1", ""] {
        assert!(invalid(&with_tags(&[bad])).contains("tag pattern"), "{bad:?}");
    }
    let too_many: Vec<String> = (0..65).map(|i| format!("v{i}")).collect();
    let too_many: Vec<&str> = too_many.iter().map(String::as_str).collect();
    assert!(invalid(&with_tags(&too_many)).contains("too many tag patterns"));
}

#[test]
fn the_deletion_cap_must_be_between_one_and_a_thousand() {
    let with_cap = |cap| ExternalMirror {
        max_deletions_per_run: Some(cap),
        ..sample_mirror("m1")
    };
    validate_external_mirror(&with_cap(1)).unwrap();
    validate_external_mirror(&with_cap(MAX_DELETIONS_PER_RUN)).unwrap();
    assert!(invalid(&with_cap(0)).contains("set deletions to off"));
    assert!(invalid(&with_cap(MAX_DELETIONS_PER_RUN + 1)).contains("between 1 and"));
}

#[test]
fn deletion_records_are_kept_between_one_day_and_a_year() {
    let keeping = |days| ExternalMirror {
        applied_retention_days: Some(days),
        ..sample_mirror("m1")
    };
    validate_external_mirror(&keeping(1)).unwrap();
    validate_external_mirror(&keeping(MAX_APPLIED_RETENTION_DAYS)).unwrap();
    for bad in [0, MAX_APPLIED_RETENTION_DAYS + 1] {
        assert!(invalid(&keeping(bad)).contains("between 1 and 365 days"), "{bad}");
    }
}

#[test]
fn every_deletion_mode_is_valid_in_every_direction() {
    for direction in [
        SyncDirection::PushOnly,
        SyncDirection::PullOnly,
        SyncDirection::Bidirectional,
    ] {
        for deletions in [RefDeletionMode::Off, RefDeletionMode::Confirm, RefDeletionMode::Auto] {
            let mirror = ExternalMirror {
                direction,
                deletions,
                move_tags: true,
                ..sample_mirror("m1")
            };
            validate_external_mirror(&mirror).unwrap();
        }
    }
}

#[test]
fn sync_priority_goes_up_to_a_hundred() {
    let with_priority = |p| ExternalMirror {
        sync_priority: SyncPriority(p),
        ..sample_mirror("m1")
    };
    validate_external_mirror(&with_priority(0)).unwrap();
    validate_external_mirror(&with_priority(100)).unwrap();
    assert!(invalid(&with_priority(101)).contains("sync priority"));
}

/// An automatic level overwrites one side, so the direction has to be able
/// to write that side: pushing for `LocalWins`, pulling for `RemoteWins`,
/// both for `NewestWins`.
#[test]
fn an_automatic_conflict_level_needs_a_direction_that_writes_the_losing_side() {
    use OnDiverge::*;
    use SyncDirection::*;
    let cases = [
        (PushOnly, LocalWins, true),
        (PushOnly, RemoteWins, false),
        (PushOnly, NewestWins, false),
        (PullOnly, LocalWins, false),
        (PullOnly, RemoteWins, true),
        (PullOnly, NewestWins, false),
        (Bidirectional, LocalWins, true),
        (Bidirectional, RemoteWins, true),
        (Bidirectional, NewestWins, true),
        (PushOnly, Manual, true),
        (PullOnly, Manual, true),
    ];
    for (direction, level, ok) in cases {
        for class in ["branches", "tags", "releases", "assets"] {
            let mut on_diverge = ConflictPolicy::default();
            match class {
                "branches" => on_diverge.branches = level,
                "tags" => on_diverge.tags = level,
                "releases" => on_diverge.releases = level,
                _ => on_diverge.assets = level,
            }
            let mirror = ExternalMirror {
                direction,
                on_diverge,
                ..sample_mirror("m1")
            };
            match validate_external_mirror(&mirror) {
                Ok(()) => assert!(ok, "{direction:?} {level:?} {class} accepted"),
                Err(e) => {
                    assert!(!ok, "{direction:?} {level:?} {class} refused: {e}");
                    assert!(e.to_string().contains(class), "{e}");
                }
            }
        }
    }
}

#[tokio::test]
async fn storing_a_mirror_runs_the_new_checks() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let (backend, cipher, uid) = (backend.as_ref(), cipher(), uid());
    let mirror = ExternalMirror {
        direction: SyncDirection::PushOnly,
        on_diverge: ConflictPolicy {
            tags: OnDiverge::RemoteWins,
            ..Default::default()
        },
        ..sample_mirror("m1")
    };
    assert!(
        set_external_mirror(backend, &cipher, &uid, &mirror, None)
            .await
            .is_err()
    );
    assert!(
        get_external_mirror(backend, &cipher, &uid, "m1")
            .await
            .unwrap()
            .0
            .is_none()
    );
}

/// A mirror that never turned release sync on stores no release key, so
/// its record stays byte-identical to one written before the feature.
#[test]
fn a_mirror_without_release_sync_stores_no_release_keys() {
    let json = serde_json::to_value(sample_mirror("m1")).unwrap();
    for key in ["sync_releases", "release_status", "release_list_etag"] {
        assert!(json.get(key).is_none(), "{key}: {json}");
    }
    let json = serde_json::to_value(ExternalMirror {
        sync_releases: true,
        ..sample_mirror("m1")
    })
    .unwrap();
    assert_eq!(json["sync_releases"], true);
}

#[test]
fn a_fresh_release_link_stores_only_its_identity() {
    let link = gitquarry_mirror_external::release_link::ExternalReleaseLink::default();
    let json = serde_json::to_value(&link).unwrap();
    for key in [
        "assets",
        "last_error",
        "attempts",
        "retry_after",
        "remote_is_copy",
        "remote_draft",
        "overwritten",
    ] {
        assert!(json.get(key).is_none(), "{key}: {json}");
    }
    let back: gitquarry_mirror_external::release_link::ExternalReleaseLink = serde_json::from_value(json).unwrap();
    assert_eq!(back, link);
}

#[test]
fn a_notice_kind_a_later_binary_adds_still_reads() {
    let mut json = serde_json::to_value(sample_mirror("m1")).unwrap();
    assert!(json.get("last_notice").is_none(), "{json}");
    json["last_notice"] = serde_json::json!({ "kind": "from_the_future", "refs": 3 });
    let mirror: ExternalMirror = serde_json::from_value(json).unwrap();
    assert_eq!(
        mirror.last_notice,
        Some(gitquarry_mirror_external::notice::SyncNotice::Unknown)
    );
}

#[test]
fn a_notice_stores_only_the_first_names_of_a_long_list() {
    let listed: gitquarry_mirror_external::notice::Listed<usize> = (0..25).collect();
    assert_eq!((listed.items.len(), listed.more), (20, 5));
}
