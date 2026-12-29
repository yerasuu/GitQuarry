//! `deletion::preview_deletions` (#259) against a real repo and a plain
//! bare repo standing in for the forge: what it plans, and that it writes
//! nothing.

use gitquarry_core::app::AppContext;
use gitquarry_core::storage::{Backend, REPOS_PREFIX, list_all_keys};
use gitquarry_mirror_external::access::{ExternalMirror, RefDeletionMode};
use gitquarry_mirror_external::deletion::*;
use gitquarry_mirror_external::domain;
use gitquarry_test_support::{Work, ctx, git};
use s3db::Collection;
use std::collections::BTreeMap;

async fn allow_mirror_host(ctx: &AppContext, host: &str) {
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push(host.to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

/// Every object in the bucket with its sealed bytes.
async fn bucket(backend: &dyn Backend) -> BTreeMap<String, Vec<u8>> {
    let mut objects = BTreeMap::new();
    for key in list_all_keys(backend, "").await.unwrap() {
        let (bytes, _etag) = backend.get(&key).await.unwrap();
        objects.insert(key, bytes);
    }
    objects
}

/// Local repo with `main` (its HEAD), `feature`, `keep` and tag `v1`, all
/// synced at one commit; the forge kept only `keep`. `feature` and `v1` are
/// local deletion candidates, `main` is protected as HEAD.
#[tokio::test]
async fn a_preview_plans_against_both_sides_and_writes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let repo = gitquarry_test_support::repo(&ctx, "alice/source").await;
    let work = Work::new().await;
    let sha = work.commit(&[("README.md", "hello\n")], "init").await;
    git(work.path(), &["branch", "feature"]).await;
    git(work.path(), &["branch", "keep"]).await;
    git(work.path(), &["tag", "v1"]).await;
    work.push(&repo, "refs/heads/main").await;

    let target_dir = tempfile::tempdir().unwrap();
    let target = target_dir.path().join("target.git");
    std::fs::create_dir_all(&target).unwrap();
    git(&target, &["init", "--quiet", "--bare"]).await;
    git(
        work.path(),
        &["push", "--quiet", &target.to_string_lossy(), "refs/heads/keep"],
    )
    .await;

    allow_mirror_host(&ctx, "example.invalid").await;
    let created = domain::create(
        &ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: "https://example.invalid/acme/target.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new("s3cr3t-token".to_string()),
            enabled: true,
            label: "target".to_string(),
            deletions: RefDeletionMode::Confirm,
            max_deletions_per_run: Some(5),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // Stored straight into the collection: a local path is no URL the
    // validated save path accepts, and the preview reads the stored record.
    let (_, etag) = domain::get(&ctx, &repo.uid, &created.id).await.unwrap().unwrap();
    let stored = ExternalMirror {
        remote_url: target.to_string_lossy().to_string(),
        last_synced: [
            "refs/heads/main",
            "refs/heads/feature",
            "refs/heads/keep",
            "refs/tags/v1",
        ]
        .into_iter()
        .map(|r| (r.to_string(), sha.clone()))
        .collect(),
        ..created
    };
    let _ = Collection::new_owned(format!("{REPOS_PREFIX}/{}/mirrors", repo.uid))
        .put(ctx.backend().as_ref(), &ctx.cipher, &stored.id, &stored, Some(&etag))
        .await
        .unwrap();

    let first = preview_deletions(&ctx, &repo.uid, &stored.id).await.unwrap();
    let names: Vec<_> = first
        .plan
        .candidates
        .iter()
        .map(|c| (c.ref_name.as_str(), c.side))
        .collect();
    assert_eq!(
        names,
        [
            ("refs/heads/feature", DeletionSide::Local),
            ("refs/tags/v1", DeletionSide::Local)
        ]
    );
    assert!(first.plan.candidates.iter().all(|c| c.expected_sha == sha));
    assert_eq!(first.plan.decision, DeletionDecision::Queue);
    assert_eq!(
        first.plan.excluded,
        BTreeMap::from([(
            "refs/heads/main".to_string(),
            gitquarry_mirror_external::access::RefStatusReason::Protected
        )])
    );
    assert!(first.pending.is_empty());

    record_pending(&ctx, &repo.uid, &stored.id, &first.plan).await.unwrap();
    let before = bucket(ctx.backend().as_ref()).await;
    assert!(
        before.keys().any(|k| k.contains("/pending-deletions/")),
        "the snapshot sees the queue it guards"
    );
    let second = preview_deletions(&ctx, &repo.uid, &stored.id).await.unwrap();
    assert_eq!(bucket(ctx.backend().as_ref()).await, before);
    assert_eq!(second.plan, first.plan);
    assert_eq!(second.pending.len(), 2);
    assert!(second.pending.iter().all(|e| e.status == PendingStatus::Pending));
    assert!(!second.first_run);

    let (_, etag) = domain::get(&ctx, &repo.uid, &stored.id).await.unwrap().unwrap();
    let unready = ExternalMirror {
        deletions_ready: false,
        ..stored.clone()
    };
    let _ = Collection::new_owned(format!("{REPOS_PREFIX}/{}/mirrors", repo.uid))
        .put(ctx.backend().as_ref(), &ctx.cipher, &unready.id, &unready, Some(&etag))
        .await
        .unwrap();
    let held = preview_deletions(&ctx, &repo.uid, &stored.id).await.unwrap();
    assert!(held.first_run);

    // Archived, no run deletes anything, and the forge isn't even asked.
    gitquarry_test_support::set_archived(&ctx, &repo, true).await;
    std::fs::remove_dir_all(&target).unwrap();
    let archived = preview_deletions(&ctx, &repo.uid, &stored.id).await.unwrap();
    assert!(archived.archived && !archived.first_run);
    assert_eq!(archived.plan.decision, DeletionDecision::Nothing);
    assert_eq!(archived.pending.len(), 2);
}

#[tokio::test]
async fn previewing_an_unknown_mirror_fails() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let repo = gitquarry_test_support::repo(&ctx, "alice/source").await;
    let err = preview_deletions(&ctx, &repo.uid, "0000000000000000")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no such external mirror"), "{err:#}");
}
