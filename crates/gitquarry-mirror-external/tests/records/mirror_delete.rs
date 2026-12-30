//! Deleting an external mirror (#333): its records go with it, every
//! collection under `repos/<uid>/mirrors/<id>/`, and while one of them can
//! still restore a ref the deletion needs an explicit confirmation.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::audit::format_unix_secs;
use gitquarry_core::storage::{Cas, REPOS_PREFIX};
use gitquarry_mirror_external::access::{self, ExternalMirror, ExternalPrLink};
use gitquarry_mirror_external::deletion::{
    DeletionCandidate, DeletionClass, DeletionDecision, DeletionPlan, DeletionSide, PendingDeletion, PendingStatus,
    list_pending, record_pending,
};
use gitquarry_mirror_external::divergence::Side;
use gitquarry_mirror_external::domain::{self, DeleteConfirmation, MirrorRecords, RestorableRecords};
use gitquarry_mirror_external::force::{ForcedOverwrite, ForcedStatus, list_forced};
use gitquarry_test_support::ctx;
use s3db::{CacheConfig, CachedBackend, Collection};
use std::sync::Arc;

const SHA: &str = "1111111111111111111111111111111111111111";
const DAY: u64 = 24 * 60 * 60;

struct Fixture {
    _root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
}

impl Fixture {
    async fn new() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = ctx.create_repo("alice/mirrored").await.unwrap().unwrap();
        let mirror = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://github.com/acme/demo.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new("test-token-333".to_string()),
                enabled: true,
                label: "backup".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        Fixture {
            _root: root,
            ctx,
            repo,
            mirror,
        }
    }

    /// Stores the mirror with that many days of retention.
    async fn with_retention(&self, days: u32) -> ExternalMirror {
        let (mut mirror, etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .unwrap();
        mirror.applied_retention_days = Some(days);
        let written = domain::update(&self.ctx, &self.repo.uid, &mirror, &etag).await.unwrap();
        assert_eq!(written, Cas::Ok);
        mirror
    }

    fn collection(&self, name: &str) -> Collection {
        Collection::new_owned(format!(
            "{REPOS_PREFIX}/{}/mirrors/{}/{name}",
            self.repo.uid, self.mirror.id
        ))
    }

    /// An applied deletion record `age_days` old, written the way the sync
    /// writes one.
    async fn applied_deletion(&self, name: &str, age_days: u64) {
        let at = format_unix_secs(now() - age_days * DAY);
        let record = PendingDeletion {
            ref_name: "refs/tags/v1".to_string(),
            side: DeletionSide::Local,
            expected_sha: SHA.to_string(),
            class: DeletionClass::Tag,
            created_at: at.clone(),
            status: PendingStatus::Applied,
            decided_by: Some(format!("mirror:{}", self.mirror.id)),
            decided_at: Some(at),
            ..Default::default()
        };
        self.put("pending-deletions", name, &record).await;
    }

    async fn forced(&self, name: &str, age_days: u64) {
        let record = ForcedOverwrite {
            ref_name: "refs/heads/main".to_string(),
            side: Side::Local,
            overwritten_sha: SHA.to_string(),
            written_sha: "2222222222222222222222222222222222222222".to_string(),
            created_at: format_unix_secs(now() - age_days * DAY),
            forced_by: "alice".to_string(),
            policy: None,
            status: ForcedStatus::Applied,
            restored_by: None,
            restored_at: None,
            remote_generation: String::new(),
        };
        self.put("forced-overwrites", name, &record).await;
    }

    async fn queued(&self) {
        let plan = DeletionPlan {
            candidates: vec![DeletionCandidate {
                ref_name: "refs/heads/old".to_string(),
                side: DeletionSide::Local,
                expected_sha: SHA.to_string(),
                class: DeletionClass::Branch,
            }],
            decision: DeletionDecision::Queue,
            excluded: Default::default(),
        };
        record_pending(&self.ctx, &self.repo.uid, &self.mirror, &plan)
            .await
            .unwrap();
    }

    async fn mr_link(&self) {
        let link = ExternalPrLink {
            local_number: 7,
            external_number: 42,
            ..Default::default()
        };
        let _ = access::put_mr_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror.id,
            &link,
            None,
        )
        .await
        .unwrap();
    }

    async fn put<T: serde::Serialize>(&self, collection: &str, name: &str, value: &T) {
        let _ = self
            .collection(collection)
            .put(self.ctx.backend().as_ref(), &self.ctx.cipher, name, value, None)
            .await
            .unwrap();
    }

    async fn delete(&self, confirmation: DeleteConfirmation) -> anyhow::Result<Option<MirrorRecords>> {
        domain::delete(&self.ctx, &self.repo.uid, &self.mirror.id, confirmation).await
    }

    async fn exists(&self) -> bool {
        domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .is_some()
    }

    /// Every object left under the mirror's own prefix, s3db's bookkeeping
    /// included.
    async fn keys_left(&self) -> Vec<String> {
        let prefix = format!("{REPOS_PREFIX}/{}/mirrors/{}/", self.repo.uid, self.mirror.id);
        gitquarry_core::storage::list_all_keys(self.ctx.backend().as_ref(), &prefix)
            .await
            .unwrap()
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn a_mirror_without_records_is_deleted_without_confirmation() {
    let f = Fixture::new().await;

    let purged = f.delete(DeleteConfirmation::Unconfirmed).await.unwrap();

    assert_eq!(purged, Some(MirrorRecords::default()));
    assert!(!f.exists().await);
}

#[tokio::test]
async fn restorable_records_refuse_an_unconfirmed_deletion_and_keep_everything() {
    let f = Fixture::new().await;
    f.applied_deletion("applied-one", 0).await;
    f.forced("local-forced", 0).await;
    f.queued().await;
    f.mr_link().await;

    let error = f.delete(DeleteConfirmation::Unconfirmed).await.unwrap_err();

    let Some(RestorableRecords(records)) = error.downcast_ref::<RestorableRecords>() else {
        panic!("{error:#}");
    };
    assert_eq!(
        *records,
        MirrorRecords {
            pending: 1,
            restorable_deletions: 1,
            restorable_forces: 1,
            total: 4,
        }
    );
    assert!(f.exists().await);
    assert_eq!(list_pending(&f.ctx, &f.repo.uid, &f.mirror.id).await.unwrap().len(), 2);
    assert_eq!(list_forced(&f.ctx, &f.repo.uid, &f.mirror.id).await.unwrap().len(), 1);
}

/// Also the guard against a collection added under the mirror's prefix
/// later and forgotten here: `future-collection` is one no code writes, and
/// it goes too, so the purge never depends on a list of known names.
#[tokio::test]
async fn a_confirmed_deletion_purges_every_collection_under_the_mirror() {
    let f = Fixture::new().await;
    f.applied_deletion("applied-one", 0).await;
    f.forced("local-forced", 0).await;
    f.queued().await;
    f.mr_link().await;
    f.put("future-collection", "entry", &ExternalPrLink::default()).await;
    // A deleted entry leaves s3db's archived copy and tombstone behind; the
    // purge takes those too, so no sealed copy of a record survives.
    f.applied_deletion("applied-gone", 0).await;
    f.collection("pending-deletions")
        .delete(f.ctx.backend().as_ref(), &f.ctx.cipher, "applied-gone")
        .await
        .unwrap();
    assert!(f.keys_left().await.iter().any(|k| k.contains("/.deleted/")));

    let purged = f.delete(DeleteConfirmation::PurgeRestorable).await.unwrap();

    assert_eq!(
        purged,
        Some(MirrorRecords {
            pending: 1,
            restorable_deletions: 1,
            restorable_forces: 1,
            total: 5,
        })
    );
    assert!(!f.exists().await);
    assert_eq!(f.keys_left().await, Vec::<String>::new());
    let backend = f.ctx.backend();
    assert!(
        list_pending(&f.ctx, &f.repo.uid, &f.mirror.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(list_forced(&f.ctx, &f.repo.uid, &f.mirror.id).await.unwrap().is_empty());
    assert!(
        access::list_mr_links(backend.as_ref(), &f.ctx.cipher, &f.repo.uid, &f.mirror.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn expired_records_need_no_confirmation_but_are_purged() {
    let f = Fixture::new().await;
    f.applied_deletion("applied-old", 31).await;
    f.forced("local-old", 31).await;

    let purged = f.delete(DeleteConfirmation::Unconfirmed).await.unwrap();

    assert_eq!(
        purged,
        Some(MirrorRecords {
            total: 2,
            ..Default::default()
        })
    );
    assert!(!f.exists().await);
    assert_eq!(f.keys_left().await, Vec::<String>::new());
}

/// Read from the cache, the records would still count as expired.
#[tokio::test]
async fn a_retention_another_process_has_just_raised_asks_for_the_confirmation() {
    let mut f = Fixture::new().await;
    f.mirror = f.with_retention(7).await;
    f.applied_deletion("applied-one", 10).await;
    f.forced("local-forced", 10).await;
    let bucket = Arc::clone(&f.ctx.backend);
    f.ctx.backend = Arc::new(CachedBackend::new(Arc::clone(&bucket), CacheConfig::default()));
    assert!(f.exists().await);
    let server = std::mem::replace(&mut f.ctx.backend, bucket);
    f.with_retention(30).await;
    f.ctx.backend = server;

    let error = f.delete(DeleteConfirmation::Unconfirmed).await.unwrap_err();

    assert!(error.is::<RestorableRecords>(), "{error:#}");
    assert!(f.exists().await);
    assert_eq!(list_pending(&f.ctx, &f.repo.uid, &f.mirror.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_unknown_or_malformed_mirror_id_deletes_nothing() {
    let f = Fixture::new().await;
    f.applied_deletion("applied-one", 0).await;

    let unknown = domain::delete(
        &f.ctx,
        &f.repo.uid,
        "0123456789abcdef",
        DeleteConfirmation::PurgeRestorable,
    )
    .await
    .unwrap();
    assert_eq!(unknown, None);
    for id in ["", "..", "0123456789abcdef/x"] {
        assert!(
            domain::delete(&f.ctx, &f.repo.uid, id, DeleteConfirmation::PurgeRestorable)
                .await
                .is_err(),
            "{id:?}"
        );
    }
    assert!(f.exists().await);
    assert_eq!(list_pending(&f.ctx, &f.repo.uid, &f.mirror.id).await.unwrap().len(), 1);
}
