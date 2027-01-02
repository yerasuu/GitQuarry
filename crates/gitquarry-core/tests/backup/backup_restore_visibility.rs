//! A backup from when a repo was more open, restored now that it is closed: nobody
//! it is closed to may get to see it again.

use gitquarry_core::backup::deletion::DeletionOutcome;
use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_config::RestoredVisibility;
use gitquarry_core::backup::restore_guards::{Guard, RestoredGuards};
use gitquarry_core::backup::restore_repo::{Mode, restore_repo};
use gitquarry_core::backup::snapshot;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, put_json, settings};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use std::sync::Arc;

/// Each way back there is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Path {
    Snapshot,
    RepoFromSnapshot,
    RepoFromReplica,
}

const PATHS: [Path; 3] = [Path::Snapshot, Path::RepoFromSnapshot, Path::RepoFromReplica];

struct Buckets {
    _dirs: [tempfile::TempDir; 2],
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
    repo: Uid,
}

fn config(visibility: Visibility) -> RepoConfig {
    RepoConfig {
        full_name: "team/proj".to_string(),
        visibility,
        ..RepoConfig::default()
    }
}

async fn store(bucket: &Arc<dyn Backend>, repo: &Uid, config: &RepoConfig) {
    let found = settings::find_repo_config(bucket.as_ref(), repo.as_str(), &cipher()).await;
    let etag = found.unwrap().map(|(_config, etag)| etag);
    let stored = settings::put_repo_config(bucket.as_ref(), repo.as_str(), config, etag.as_deref(), &cipher()).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

impl Buckets {
    /// With a repo as `held` says, and a backup of it that `path` can take.
    async fn backed_up(path: Path, held: &RepoConfig) -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let [live, backup] = [backend(dirs[0].path()), backend(dirs[1].path())];
        let encryption = b"{\"salt\":\"test\"}".to_vec();
        let _ = live.put_cas(".conf/encryption.json", encryption, None).await.unwrap();
        let buckets = Buckets {
            _dirs: dirs,
            live,
            backup,
            repo: Uid::new(),
        };
        buckets.store(held).await;
        buckets.replicate().await;
        if path != Path::RepoFromReplica {
            let mut run = BackupRun::starting("test", Trigger::Cli);
            let (live, backup, classes) = (&buckets.live, &buckets.backup, [Class::Entities]);
            snapshot::capture(live, &cipher(), backup, &cipher(), "s1", &classes, 2, &mut run)
                .await
                .unwrap();
            assert_eq!(run.failures_total, 0, "{run:?}");
        }
        buckets
    }

    async fn replicate(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (everything, keep) = (Selection::default(), ReplicaFloor::Keep);
        replica::sync(&self.live, &cipher(), &self.backup, everything, 2, keep, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn store(&self, config: &RepoConfig) {
        store(&self.live, &self.repo, config).await;
    }

    async fn stored(&self) -> Option<RepoConfig> {
        let found = settings::find_repo_config(self.live.as_ref(), self.repo.as_str(), &cipher()).await;
        found.unwrap().map(|(config, _etag)| config)
    }

    fn key(&self) -> String {
        format!("repos/{}/.conf/config.json", self.repo)
    }

    async fn purge(&self) {
        assert_eq!(self.live.delete(&self.key()).await.unwrap().confirmed, 1);
    }

    async fn restore(&self, path: Path, mode: Mode) -> Option<RestoredVisibility> {
        restore(&self.live, self, path, mode).await
    }

    fn told(&self, backup: Visibility, now: Option<Visibility>, restored: Visibility) -> RestoredVisibility {
        RestoredVisibility {
            repo: self.repo.clone(),
            name: "team/proj".to_string(),
            backup,
            now,
            restored,
        }
    }
}

async fn restore(live: &Arc<dyn Backend>, buckets: &Buckets, path: Path, mode: Mode) -> Option<RestoredVisibility> {
    let (failures, visibility) = if path == Path::Snapshot {
        let report = snapshot::restore(&buckets.backup, &cipher(), live.as_ref(), &cipher(), "s1", mode).await;
        let mut report = report.unwrap();
        assert!(report.visibilities.len() <= 1, "{:?}", report.visibilities);
        (report.failures, report.visibilities.pop())
    } else {
        let report = restore_repo(&buckets.backup, live, &cipher(), &buckets.repo, None, mode).await;
        let report = report.unwrap();
        (report.failures, report.visibility)
    };
    assert!(failures.is_empty(), "{path:?}: {failures:?}");
    visibility
}

/// Replaces what is stored at `key` with something that isn't a config, sealed or not.
async fn damage(bucket: &Arc<dyn Backend>, key: &str, sealed: bool) {
    let (_, etag) = bucket.get(key).await.unwrap();
    let written = if sealed {
        put_json(bucket.as_ref(), key, &["not", "a config"], etag.as_deref(), &cipher()).await
    } else {
        bucket.put_cas(key, b"garbage".to_vec(), etag.as_deref()).await
    };
    assert_eq!(written.unwrap(), Cas::Ok);
}

#[tokio::test]
async fn a_restored_repo_isnt_more_open_than_it_is_now() {
    use Visibility::{Limited, Private, Public, Unlisted};
    for path in PATHS {
        for (held, now, expected) in [
            (Public, Private, Private),
            (Public, Limited, Limited),
            (Public, Unlisted, Unlisted),
            (Limited, Unlisted, Private),
            (Private, Public, Private),
            (Public, Public, Public),
        ] {
            let case = format!("{path:?}: {held} in the backup, {now} now");
            let old = RepoConfig {
                description: Some("old".to_string()),
                ..config(held)
            };
            let buckets = Buckets::backed_up(path, &old).await;
            buckets.store(&config(now)).await;
            let before = buckets.stored().await;
            let told = (expected != held).then(|| buckets.told(held, Some(now), expected));

            assert_eq!(buckets.restore(path, Mode::DryRun).await, told, "{case}");
            assert_eq!(buckets.stored().await, before, "{case}: a dry run writes nothing");

            assert_eq!(buckets.restore(path, Mode::Apply).await, told, "{case}");
            let restored = buckets.stored().await.unwrap();
            assert_eq!(restored.visibility, expected, "{case}");
            assert_eq!(
                restored.description.as_deref(),
                Some("old"),
                "{case}: the rest goes back"
            );
        }
    }
}

#[tokio::test]
async fn a_repo_whose_config_cant_be_read_now_comes_back_private() {
    for path in PATHS {
        for sealed in [true, false] {
            let buckets = Buckets::backed_up(path, &config(Visibility::Public)).await;
            damage(&buckets.live, &buckets.key(), sealed).await;

            let told = buckets.restore(path, Mode::Apply).await;

            let expected = buckets.told(Visibility::Public, None, Visibility::Private);
            assert_eq!(told, Some(expected), "{path:?}, sealed: {sealed}");
            let restored = buckets.stored().await.unwrap();
            assert_eq!(restored.visibility, Visibility::Private, "{path:?}, sealed: {sealed}");
        }
    }
}

/// The replica was made after the snapshot, and is all that is left of the repo.
#[tokio::test]
async fn a_purged_repo_isnt_more_open_than_the_replica_has_it() {
    for path in [Path::Snapshot, Path::RepoFromSnapshot] {
        for readable in [true, false] {
            let buckets = Buckets::backed_up(path, &config(Visibility::Public)).await;
            buckets.store(&config(Visibility::Private)).await;
            buckets.replicate().await;
            buckets.purge().await;
            if !readable {
                damage(&buckets.backup, &buckets.key(), true).await;
            }

            let told = buckets.restore(path, Mode::Apply).await;

            let now = readable.then_some(Visibility::Private);
            let expected = buckets.told(Visibility::Public, now, Visibility::Private);
            assert_eq!(told, Some(expected), "{path:?}, readable: {readable}");
            let restored = buckets.stored().await.unwrap();
            assert_eq!(
                restored.visibility,
                Visibility::Private,
                "{path:?}, readable: {readable}"
            );
        }
    }
}

#[tokio::test]
async fn a_purged_repo_that_was_never_closed_comes_back_as_it_was() {
    for path in PATHS {
        let buckets = Buckets::backed_up(path, &config(Visibility::Public)).await;
        let before = buckets.stored().await;
        buckets.purge().await;

        assert_eq!(buckets.restore(path, Mode::Apply).await, None, "{path:?}");

        assert_eq!(buckets.stored().await, before, "{path:?}");
    }
}

#[tokio::test]
async fn a_repo_closed_while_the_restore_runs_stays_closed() {
    for path in PATHS {
        let buckets = Buckets::backed_up(path, &config(Visibility::Public)).await;
        let (live, repo) = (Arc::clone(&buckets.live), buckets.repo.clone());
        let close = async move { store(&live, &repo, &config(Visibility::Private)).await };
        let raced = Interrupted::new(Arc::clone(&buckets.live), Before::Put, buckets.key(), close);
        let raced = Arc::new(raced);

        let live = Arc::clone(&raced) as Arc<dyn Backend>;
        let told = restore(&live, &buckets, path, Mode::Apply).await;

        assert!(raced.happened().await, "{path:?}");
        assert_eq!(told.map(|told| told.restored), Some(Visibility::Private), "{path:?}");
        assert_eq!(
            buckets.stored().await.unwrap().visibility,
            Visibility::Private,
            "{path:?}"
        );
    }
}

/// The backup has it as deleted, which is settled apart.
#[tokio::test]
async fn a_repo_backed_up_as_deleted_isnt_more_open_either() {
    for deleted_now in [false, true] {
        let deleted_at = Some(1_700_000_000);
        let held = RepoConfig {
            deleted_at,
            ..config(Visibility::Public)
        };
        let buckets = Buckets::backed_up(Path::Snapshot, &held).await;
        let now = RepoConfig {
            deleted_at: deleted_at.filter(|_| deleted_now),
            ..config(Visibility::Private)
        };
        buckets.store(&now).await;

        let (backup, live) = (&buckets.backup, buckets.live.as_ref());
        let report = snapshot::restore(backup, &cipher(), live, &cipher(), "s1", Mode::Apply).await;
        let report = report.unwrap();

        let expected = if deleted_now {
            DeletionOutcome::GraceRestarted
        } else {
            DeletionOutcome::KeptLive
        };
        assert_eq!(report.deletions[0].outcome, expected);
        assert_eq!(report.visibilities.len(), 1, "{:?}", report.visibilities);
        let restored = buckets.stored().await.unwrap();
        assert_eq!(restored.visibility, Visibility::Private);
        assert_eq!(restored.deleted_at.is_some(), deleted_now);
    }
}

fn names(names: &[&str]) -> std::collections::BTreeSet<String> {
    names.iter().map(ToString::to_string).collect()
}

#[tokio::test]
async fn a_restored_repo_keeps_its_owner_and_the_protections_of_both() {
    let [old, new] = [(); 2].map(|()| Some(OwnerRef::Group(Uid::new())));
    for path in PATHS {
        let held = RepoConfig {
            owner: old.clone(),
            description: Some("old".to_string()),
            protected_branches: names(&["main"]),
            lfs_max_blob_size: Some("1G".to_string()),
            ..config(Visibility::Private)
        };
        let buckets = Buckets::backed_up(path, &held).await;
        let reviewer = Uid::new();
        let now = RepoConfig {
            full_name: "others/proj".to_string(),
            owner: new.clone(),
            archived: true,
            protected_branches: names(&["release"]),
            protected_tags: names(&["v1"]),
            require_signed_commits: names(&["main"]),
            required_reviewers: names(&["rita"]),
            required_reviewer_uids: [("rita".to_string(), reviewer.clone())].into(),
            lfs_max_blob_size: Some("50M".to_string()),
            ..config(Visibility::Private)
        };
        buckets.store(&now).await;
        let expected = vec![
            Guard::Owner,
            Guard::Archived,
            Guard::RequiredReviewers,
            Guard::ProtectedBranches,
            Guard::ProtectedTags,
            Guard::SignedCommits,
            Guard::BlobLimit,
        ];

        for mode in [Mode::DryRun, Mode::Apply] {
            let guards = restored_guards(&buckets, path, mode).await.unwrap();
            assert_eq!(
                (guards.name.as_str(), &guards.kept),
                ("team/proj", &expected),
                "{path:?}"
            );
        }

        let restored = buckets.stored().await.unwrap();
        assert_eq!(
            restored.description.as_deref(),
            Some("old"),
            "{path:?}: the rest goes back"
        );
        assert_eq!((&restored.owner, &restored.full_name), (&now.owner, &now.full_name));
        assert!(restored.archived);
        assert_eq!(restored.protected_branches, names(&["main", "release"]));
        assert_eq!(restored.protected_tags, now.protected_tags);
        assert_eq!(restored.require_signed_commits, now.require_signed_commits);
        assert_eq!(restored.required_reviewers, now.required_reviewers);
        assert_eq!(restored.required_reviewer_uids["rita"], reviewer);
        assert_eq!(restored.lfs_max_blob_size.as_deref(), Some("50M"));
    }
}

#[tokio::test]
async fn a_repo_whose_config_cant_be_read_now_comes_back_without_an_owner() {
    for path in PATHS {
        let held = RepoConfig {
            owner: Some(OwnerRef::User(Uid::new())),
            created_at: Some(1_700_000_000),
            ..config(Visibility::Private)
        };
        let buckets = Buckets::backed_up(path, &held).await;
        damage(&buckets.live, &buckets.key(), true).await;

        let guards = restored_guards(&buckets, path, Mode::Apply).await;

        assert_eq!(guards.unwrap().kept, [Guard::NoOwner], "{path:?}");
        let restored = buckets.stored().await.unwrap();
        assert_eq!((restored.owner, restored.created_at), (None, None), "{path:?}");
    }
}

async fn restored_guards(buckets: &Buckets, path: Path, mode: Mode) -> Option<RestoredGuards> {
    if path == Path::Snapshot {
        let (backup, live) = (&buckets.backup, buckets.live.as_ref());
        let report = snapshot::restore(backup, &cipher(), live, &cipher(), "s1", mode).await;
        report.unwrap().guards.pop()
    } else {
        let report = restore_repo(&buckets.backup, &buckets.live, &cipher(), &buckets.repo, None, mode).await;
        report.unwrap().guards
    }
}
