//! The release trash's retention (§8.2) through the sweep that applies it:
//! only what the mirror itself deleted, past its own number of days, audited,
//! and not at all when it is 0.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::audit::format_unix_secs;
use gitquarry_core::storage::remote::{ReleaseMeta, TrashId, TrashKind, TrashStatus, TrashedRelease};
use gitquarry_core::storage::{Cas, put_json};
use gitquarry_mirror_external::access::{
    ExternalMirror, ExternalMirrorProvider, MAX_RELEASE_TRASH_RETENTION_DAYS, validate_external_mirror,
};
use gitquarry_mirror_external::deletion::AUDIT_RELEASE_TRASH_PURGED;
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{self, SyncTrigger};
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::{Work, ctx};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY: u64 = 24 * 60 * 60;

struct World {
    _dir: tempfile::TempDir,
    fake: FakeGitHub,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
}

/// A repo mirrored to the fake forge without release sync, which the
/// retention doesn't depend on: it also covers what was trashed before the
/// sync was turned off.
async fn world(retention_days: Option<u32>) -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    work.push(&repo, "refs/heads/main").await;
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push("http://127.0.0.1".to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let fake = FakeGitHub::start("acme", "demo").await;
    let mirror = domain::create(
        &ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: fake.repo_url("acme", "demo"),
            token: MirrorToken::new(fake.token.clone()),
            provider: ExternalMirrorProvider::GitHub,
            enabled: true,
            release_trash_retention_days: retention_days,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    World {
        _dir: dir,
        fake,
        ctx,
        repo,
        mirror,
    }
}

impl World {
    fn origin(&self) -> String {
        format!("mirror:{}", self.mirror.id)
    }

    async fn sweep(&self) {
        engine::sync_repo_mirrors(&self.ctx, &self.repo, SyncTrigger::Sweep)
            .await
            .unwrap();
    }

    /// The record `origin` would have left `days_ago` days ago.
    async fn trash(&self, days_ago: u64, origin: &str, status: TrashStatus) -> TrashId {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        // An hour past the day, so that the time a test takes never matters.
        let deleted_at = now - days_ago * DAY - 3600;
        let tag = format!("v{days_ago}");
        let hex: String = tag.bytes().map(|b| format!("{b:02x}")).collect();
        let record = TrashedRelease {
            meta: ReleaseMeta {
                tag,
                created_at: format_unix_secs(deleted_at - DAY),
                ..Default::default()
            },
            kind: TrashKind::Release,
            deleted_at,
            deleted_by: origin.to_string(),
            reason: String::new(),
            origin: origin.to_string(),
            status,
        };
        // Records of one tag and second would share an id.
        for secs in deleted_at.. {
            let id = format!("{hex}-{secs}");
            let key = format!("repos/{}/release-trash/{id}.json", self.repo.uid);
            let written = put_json(self.ctx.backend().as_ref(), &key, &record, None, &self.ctx.cipher).await;
            if written.unwrap() == Cas::Ok {
                return id.parse().unwrap();
            }
        }
        unreachable!()
    }

    async fn left(&self) -> Vec<TrashId> {
        let trash = self.repo.remote.list_release_trash(None).await.unwrap();
        trash.into_iter().map(|entry| entry.id).collect()
    }

    async fn audited(&self) -> Vec<(String, String, String)> {
        gitquarry_core::storage::audit::list_recent(&self.ctx.backend(), &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action == AUDIT_RELEASE_TRASH_PURGED)
            .map(|e| (e.actor, e.target, e.detail.unwrap_or_default()))
            .collect()
    }
}

#[tokio::test]
async fn a_sweep_purges_after_thirty_days_by_default_and_audits_it() {
    let w = world(None).await;
    let old = w.trash(30, &w.origin(), TrashStatus::Trashed).await;
    let young = w.trash(29, &w.origin(), TrashStatus::Trashed).await;

    engine::sync_repo_mirrors(&w.ctx, &w.repo, SyncTrigger::PreServe)
        .await
        .unwrap();
    assert_eq!(w.left().await.len(), 2, "purged before serving a request");

    w.sweep().await;
    assert_eq!(w.left().await, [young]);
    let audited = w.audited().await;
    assert_eq!(audited.len(), 1, "{audited:?}");
    let (actor, target, detail) = &audited[0];
    assert_eq!((actor, target.as_str()), (&w.origin(), "team/proj"));
    assert!(detail.contains(old.as_str()) && detail.contains("30 days"), "{detail}");

    w.sweep().await;
    assert_eq!(w.audited().await.len(), 1);
}

#[tokio::test]
async fn a_mirror_can_shorten_its_retention_or_turn_it_off() {
    let w = world(Some(7)).await;
    w.trash(7, &w.origin(), TrashStatus::Trashed).await;
    let young = w.trash(6, &w.origin(), TrashStatus::Trashed).await;
    w.sweep().await;
    assert_eq!(w.left().await, [young]);

    let w = world(Some(0)).await;
    let ancient = w.trash(4000, &w.origin(), TrashStatus::Trashed).await;
    w.sweep().await;
    assert_eq!(w.left().await, [ancient]);
    assert!(w.audited().await.is_empty());
}

#[tokio::test]
async fn what_others_deleted_or_was_restored_stays() {
    let w = world(None).await;
    w.trash(90, "mirror:0123456789abcdef", TrashStatus::Trashed).await;
    w.trash(90, "alice", TrashStatus::Trashed).await;
    w.trash(90, &w.origin(), TrashStatus::Restored).await;
    w.trash(90, &w.origin(), TrashStatus::Restoring).await;

    w.sweep().await;

    assert_eq!(w.left().await.len(), 4);
    assert!(w.audited().await.is_empty());
}

#[tokio::test]
async fn a_backlog_is_purged_oldest_first_over_several_runs() {
    let w = world(None).await;
    for days in 31..91 {
        w.trash(days, &w.origin(), TrashStatus::Trashed).await;
    }
    w.sweep().await;
    let left = w.repo.remote.list_release_trash(None).await.unwrap();
    assert_eq!(left.len(), 10);
    let mut tags: Vec<_> = left.into_iter().map(|e| e.record.meta.tag).collect();
    tags.sort();
    assert_eq!(tags, (31..41).map(|d| format!("v{d}")).collect::<Vec<_>>());
    w.sweep().await;
    assert!(w.left().await.is_empty());
}

/// A server can be started on a replica while the source is still running: the
/// forge is the source's, and what the trash holds may be the last copy.
#[tokio::test]
async fn a_backups_replica_purges_nothing_and_leaves_the_forge_alone_unless_asked() {
    let w = world(None).await;
    let old = w.trash(90, &w.origin(), TrashStatus::Trashed).await;
    let mark = w.ctx.backend.put_cas(replica_mark::KEY, b"mark".to_vec(), None);
    assert_eq!(mark.await.unwrap(), Cas::Ok);

    w.sweep().await;
    engine::sync_repo_mirrors(&w.ctx, &w.repo, SyncTrigger::PreServe)
        .await
        .unwrap();

    assert_eq!(w.left().await, std::slice::from_ref(&old));
    let requests = w.fake.requests();
    assert!(requests.is_empty(), "{requests:?}");

    // Whatever the outcome with this forge, it was asked by hand.
    let _ = engine::sync_one_mirror_now(&w.ctx, &w.repo, &w.mirror).await;

    assert!(!w.fake.requests().is_empty(), "sync now reached no forge");
    assert_eq!(w.left().await, [old]);
}

#[test]
fn the_retention_goes_from_never_to_a_year() {
    let keeping = |days| ExternalMirror {
        remote_url: "https://github.com/acme/demo.git".to_string(),
        token: MirrorToken::new("ghp_x".to_string()),
        release_trash_retention_days: days,
        ..Default::default()
    };
    assert_eq!(keeping(Some(0)).release_trash_retention(), None);
    assert_eq!(
        keeping(None).release_trash_retention(),
        Some(std::time::Duration::from_secs(30 * DAY))
    );
    for days in [None, Some(0), Some(1), Some(MAX_RELEASE_TRASH_RETENTION_DAYS)] {
        validate_external_mirror(&keeping(days)).unwrap();
    }
    let err = validate_external_mirror(&keeping(Some(MAX_RELEASE_TRASH_RETENTION_DAYS + 1))).unwrap_err();
    assert!(err.to_string().contains("0 to never purge it"), "{err}");
}
