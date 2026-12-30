//! The `Confirm` queue of `deletion` (#259): recording a plan, re-planning
//! it, and approving or cancelling an entry against the sha it was planned
//! at.

use gitquarry_core::app::AppContext;
use gitquarry_core::storage::uid::Uid;
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::deletion::*;
use gitquarry_test_support::ctx;
use std::collections::BTreeMap;

const OLD: &str = "1111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222";
const MIRROR: &str = "0123456789abcdef";
const REPO: &str = "alice/proj";

fn uid() -> Uid {
    Uid::from("aliceproj".to_string())
}

/// A bucket under `root` that holds the repo the queue is of.
async fn instance(root: &std::path::Path) -> AppContext {
    let ctx = ctx(root);
    gitquarry_test_support::repo_config(ctx.backend().as_ref(), &ctx.cipher, &uid(), REPO).await;
    ctx
}

fn candidate(ref_name: &str, side: DeletionSide, sha: &str) -> DeletionCandidate {
    DeletionCandidate {
        ref_name: ref_name.to_string(),
        side,
        expected_sha: sha.to_string(),
        class: DeletionClass::of_ref(ref_name).unwrap(),
    }
}

fn plan(decision: DeletionDecision, candidates: Vec<DeletionCandidate>) -> DeletionPlan {
    DeletionPlan {
        candidates,
        decision,
        excluded: BTreeMap::new(),
    }
}

fn pending_ref<'a>(ref_name: &'a str, side: DeletionSide, sha: &'a str) -> PendingRef<'a> {
    PendingRef {
        side,
        ref_name,
        expected_sha: sha,
    }
}

/// [`MIRROR`], as pointed at the remote of that generation.
fn mirror(remote_generation: &str) -> ExternalMirror {
    ExternalMirror {
        id: MIRROR.to_string(),
        remote_generation: remote_generation.to_string(),
        ..Default::default()
    }
}

async fn record(ctx: &AppContext, plan: &DeletionPlan) -> QueueUpdate {
    record_pending(ctx, &uid(), &mirror(""), plan).await.unwrap()
}

async fn list(ctx: &AppContext) -> Vec<PendingDeletion> {
    list_pending(ctx, &uid(), MIRROR).await.unwrap()
}

fn refused(result: anyhow::Result<()>) -> DecisionRefused {
    match result.unwrap_err().downcast::<DecisionRefused>() {
        Ok(refused) => refused,
        Err(other) => panic!("expected a refusal, got {other:#}"),
    }
}

#[tokio::test]
async fn a_queued_plan_round_trips_and_re_planning_it_writes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    let queued = plan(
        DeletionDecision::Queue,
        vec![
            candidate("refs/heads/feature/x", DeletionSide::Local, OLD),
            candidate("refs/tags/v1", DeletionSide::Remote, OLD),
        ],
    );

    let first = record(&ctx, &queued).await;
    assert_eq!(first.queued, queued.candidates);
    assert!(first.dropped.is_empty());
    let entries = list(&ctx).await;
    assert_eq!(entries.len(), 2);
    let branch = &entries[0];
    assert_eq!(branch.ref_name, "refs/heads/feature/x");
    assert_eq!(branch.side, DeletionSide::Local);
    assert_eq!(branch.expected_sha, OLD);
    assert_eq!(branch.class, DeletionClass::Branch);
    assert_eq!(branch.status, PendingStatus::Pending);
    assert_eq!(branch.decided_by, None);
    assert!(!branch.created_at.is_empty());
    assert_eq!(entries[1].class, DeletionClass::Tag);
    assert_eq!(entries[1].side, DeletionSide::Remote);

    let again = record(&ctx, &queued).await;
    assert!(again.queued.is_empty() && again.dropped.is_empty());
    assert_eq!(list(&ctx).await, entries);
}

#[tokio::test]
async fn an_approval_survives_re_planning_at_the_same_sha_and_is_audited() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    let queued = plan(
        DeletionDecision::Queue,
        vec![candidate("refs/heads/gone", DeletionSide::Local, OLD)],
    );
    record(&ctx, &queued).await;

    let gone = pending_ref("refs/heads/gone", DeletionSide::Local, OLD);
    approve(&ctx, &uid(), REPO, MIRROR, gone, "alice").await.unwrap();
    // Idempotent, and not audited twice.
    approve(&ctx, &uid(), REPO, MIRROR, gone, "alice").await.unwrap();
    record(&ctx, &queued).await;

    let entries = list(&ctx).await;
    assert_eq!(entries[0].status, PendingStatus::Approved);
    assert_eq!(entries[0].decided_by.as_deref(), Some("alice"));
    assert!(entries[0].decided_at.is_some());

    let audit = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    let approvals: Vec<_> = audit.iter().filter(|e| e.action == AUDIT_DELETION_APPROVED).collect();
    assert_eq!(approvals.len(), 1, "{audit:?}");
    assert_eq!(approvals[0].actor, "alice");
    assert_eq!(approvals[0].target, REPO);
    let detail = approvals[0].detail.as_deref().unwrap();
    assert!(detail.contains("refs/heads/gone") && detail.contains(OLD) && detail.contains(MIRROR));
}

#[tokio::test]
async fn a_changed_sha_requeues_the_entry_and_refuses_the_old_approval() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    record(
        &ctx,
        &plan(
            DeletionDecision::Queue,
            vec![candidate("refs/tags/v1", DeletionSide::Remote, OLD)],
        ),
    )
    .await;
    approve(
        &ctx,
        &uid(),
        REPO,
        MIRROR,
        pending_ref("refs/tags/v1", DeletionSide::Remote, OLD),
        "alice",
    )
    .await
    .unwrap();

    let moved = plan(
        DeletionDecision::Queue,
        vec![candidate("refs/tags/v1", DeletionSide::Remote, NEW)],
    );
    let update = record(&ctx, &moved).await;
    assert_eq!(update.queued, moved.candidates);
    let entries = list(&ctx).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].expected_sha, NEW);
    assert_eq!(entries[0].status, PendingStatus::Pending);
    assert_eq!(entries[0].decided_by, None);

    let stale = approve(
        &ctx,
        &uid(),
        REPO,
        MIRROR,
        pending_ref("refs/tags/v1", DeletionSide::Remote, OLD),
        "alice",
    )
    .await;
    assert_eq!(refused(stale), DecisionRefused::ShaChanged);
    assert_eq!(list(&ctx).await[0].status, PendingStatus::Pending);

    approve(
        &ctx,
        &uid(),
        REPO,
        MIRROR,
        pending_ref("refs/tags/v1", DeletionSide::Remote, NEW),
        "alice",
    )
    .await
    .unwrap();
    assert_eq!(list(&ctx).await[0].status, PendingStatus::Approved);
}

/// The same ref at the same sha, deleted on another remote, is another
/// question: neither answer to the first one counts.
#[tokio::test]
async fn a_decision_about_one_remote_never_counts_for_the_next() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    let gone = plan(
        DeletionDecision::Queue,
        vec![candidate("refs/heads/gone", DeletionSide::Remote, OLD)],
    );
    record(&ctx, &gone).await;
    let seen = pending_ref("refs/heads/gone", DeletionSide::Remote, OLD);
    approve(&ctx, &uid(), REPO, MIRROR, seen, "alice").await.unwrap();

    for generation in ["b", "a-again"] {
        let update = record_pending(&ctx, &uid(), &mirror(generation), &gone).await.unwrap();
        assert_eq!(update.queued, gone.candidates, "{generation}");
        let entries = list(&ctx).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, PendingStatus::Pending);
        assert_eq!(entries[0].decided_by, None);
        cancel(&ctx, &uid(), REPO, MIRROR, seen, "alice").await.unwrap();
    }
}

#[tokio::test]
async fn an_entry_no_longer_planned_is_dropped_but_a_blocked_plan_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    let both = vec![
        candidate("refs/heads/a", DeletionSide::Local, OLD),
        candidate("refs/heads/b", DeletionSide::Local, OLD),
    ];
    record(&ctx, &plan(DeletionDecision::Queue, both.clone())).await;

    let blocked = record(
        &ctx,
        &plan(DeletionDecision::Blocked(DeletionBlock::RemoteEmpty), Vec::new()),
    )
    .await;
    assert!(blocked.queued.is_empty() && blocked.dropped.is_empty());
    assert_eq!(list(&ctx).await.len(), 2);

    let update = record(&ctx, &plan(DeletionDecision::Queue, both[..1].to_vec())).await;
    assert_eq!(update.dropped.len(), 1);
    assert_eq!(update.dropped[0].ref_name, "refs/heads/b");
    let entries = list(&ctx).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].ref_name, "refs/heads/a");

    // Deletions turned off: nothing planned, nothing left queued.
    record(&ctx, &plan(DeletionDecision::Nothing, Vec::new())).await;
    assert!(list(&ctx).await.is_empty());
}

#[tokio::test]
async fn an_auto_plan_keeps_matching_entries_but_queues_nothing_new() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    let a = candidate("refs/heads/a", DeletionSide::Local, OLD);
    record(&ctx, &plan(DeletionDecision::Queue, vec![a.clone()])).await;

    let b = candidate("refs/heads/b", DeletionSide::Local, OLD);
    let update = record(&ctx, &plan(DeletionDecision::Apply, vec![a, b])).await;
    assert!(update.queued.is_empty() && update.dropped.is_empty());
    let names: Vec<_> = list(&ctx).await.into_iter().map(|e| e.ref_name).collect();
    assert_eq!(names, ["refs/heads/a"]);
}

#[tokio::test]
async fn a_cancellation_sticks_until_the_sha_changes() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    let queued = plan(
        DeletionDecision::Queue,
        vec![candidate("refs/heads/gone", DeletionSide::Remote, OLD)],
    );
    record(&ctx, &queued).await;
    let gone = pending_ref("refs/heads/gone", DeletionSide::Remote, OLD);

    cancel(&ctx, &uid(), REPO, MIRROR, gone, "bob").await.unwrap();
    cancel(&ctx, &uid(), REPO, MIRROR, gone, "bob").await.unwrap();
    assert_eq!(
        refused(approve(&ctx, &uid(), REPO, MIRROR, gone, "alice").await),
        DecisionRefused::Cancelled
    );
    record(&ctx, &queued).await;
    let entries = list(&ctx).await;
    assert_eq!(entries[0].status, PendingStatus::Cancelled);
    assert_eq!(entries[0].decided_by.as_deref(), Some("bob"));

    let audit = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    let cancels = audit.iter().filter(|e| e.action == AUDIT_DELETION_CANCELLED).count();
    assert_eq!(cancels, 1, "{audit:?}");
}

#[tokio::test]
async fn deciding_an_unknown_entry_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    let missing = pending_ref("refs/heads/never", DeletionSide::Local, OLD);
    assert_eq!(
        refused(approve(&ctx, &uid(), REPO, MIRROR, missing, "alice").await),
        DecisionRefused::NotFound
    );
    assert_eq!(
        refused(cancel(&ctx, &uid(), REPO, MIRROR, missing, "alice").await),
        DecisionRefused::NotFound
    );
}

/// The record of an applied deletion, written the way the sync writes one:
/// its own entry, beside the queue's one per side and ref.
async fn store_applied(ctx: &AppContext, name: &str, ref_name: &str, created_at: &str) {
    let collection = s3db::Collection::new_owned(format!(
        "{}/{}/mirrors/{MIRROR}/pending-deletions",
        gitquarry_core::storage::REPOS_PREFIX,
        uid()
    ));
    let record = PendingDeletion {
        ref_name: ref_name.to_string(),
        side: DeletionSide::Local,
        expected_sha: OLD.to_string(),
        class: DeletionClass::of_ref(ref_name).unwrap(),
        created_at: created_at.to_string(),
        status: PendingStatus::Applied,
        decided_by: Some(format!("mirror:{MIRROR}")),
        decided_at: Some(created_at.to_string()),
        ..Default::default()
    };
    let _ = collection
        .put(ctx.backend().as_ref(), &ctx.cipher, name, &record, None)
        .await
        .unwrap();
}

/// An applied record is the history a restore (#286) reads, not a queue
/// entry: no plan may drop it, including one that queues the same ref again.
#[tokio::test]
async fn an_applied_record_survives_every_re_planning() {
    let root = tempfile::tempdir().unwrap();
    let ctx = instance(root.path()).await;
    store_applied(&ctx, "applied-local-gone-1", "refs/heads/gone", "2026-12-01T00:00:00Z").await;

    for decision in [DeletionDecision::Nothing, DeletionDecision::Apply] {
        let update = record(&ctx, &plan(decision, Vec::new())).await;
        assert!(update.dropped.is_empty(), "{decision:?}");
    }
    let again = candidate("refs/heads/gone", DeletionSide::Local, OLD);
    let update = record(&ctx, &plan(DeletionDecision::Queue, vec![again.clone()])).await;
    assert_eq!(update.queued, [again]);

    let entries = list(&ctx).await;
    assert_eq!(entries.len(), 2, "{entries:?}");
    let statuses: Vec<_> = entries.iter().map(|e| e.status).collect();
    assert!(statuses.contains(&PendingStatus::Applied) && statuses.contains(&PendingStatus::Pending));
    let applied = entries.iter().find(|e| e.status == PendingStatus::Applied).unwrap();
    assert_eq!(applied.expected_sha, OLD);
    assert_eq!(applied.decided_by.as_deref(), Some("mirror:0123456789abcdef"));
}

/// An approval the bucket keeps would apply again if the ref came back at the
/// same sha, so the run has to fail rather than count it as dropped (#861).
#[tokio::test]
async fn an_approval_the_bucket_keeps_is_not_reported_dropped() {
    let root = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::undeletable::refusing_deletes(instance(root.path()).await, "repos/");
    let gone = candidate("refs/heads/gone", DeletionSide::Local, OLD);
    record(&ctx, &plan(DeletionDecision::Queue, vec![gone])).await;
    let approved = pending_ref("refs/heads/gone", DeletionSide::Local, OLD);
    approve(&ctx, &uid(), REPO, MIRROR, approved, "alice").await.unwrap();

    let dropped = record_pending(&ctx, &uid(), &mirror(""), &plan(DeletionDecision::Queue, Vec::new())).await;

    assert!(dropped.is_err());
    assert_eq!(list(&ctx).await[0].status, PendingStatus::Approved);
}
