//! Restoring a backup never has a publish mirror put out more than it does now.

use gitquarry_core::app::AppContext;
use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_mirrors::{MirrorOutcome, RestoredMirror};
use gitquarry_core::backup::restore_repo::{Mode, restore_repo};
use gitquarry_core::backup::snapshot;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, put_json};
use gitquarry_mirror_external::publish::filter::{FilterConfig, FilterMode};
use gitquarry_mirror_external::publish::{self, MirrorToken, PublishMirror, PublishMode, SecretAllow, UnmappedPolicy};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, ctx, store_publish_mirror};
use std::sync::Arc;

/// Each way back there is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Path {
    Snapshot,
    RepoFromSnapshot,
    RepoFromReplica,
}

const PATHS: [Path; 3] = [Path::Snapshot, Path::RepoFromSnapshot, Path::RepoFromReplica];

struct Instance {
    _dirs: [tempfile::TempDir; 2],
    ctx: AppContext,
    backup: Arc<dyn Backend>,
    repo: Uid,
}

/// Publishes a history of `main` and `v*` without `deploy/`, from epoch 3.
fn held() -> PublishMirror {
    PublishMirror {
        id: "m1".to_string(),
        label: "public".to_string(),
        remote_url: "https://example.invalid/acme/public.git".to_string(),
        token: MirrorToken::new("token-of-the-backup".to_string()),
        enabled: true,
        mode: PublishMode::History,
        filter_epoch: 3,
        filter: FilterConfig {
            mode: FilterMode::Exclude,
            exclude: vec!["deploy/**".to_string()],
            ..FilterConfig::default()
        },
        publish_branches: ["main".to_string()].into(),
        publish_tags: ["v*".to_string()].into(),
        unmapped: UnmappedPolicy::Passthrough,
        ..PublishMirror::default()
    }
}

impl Instance {
    async fn backed_up(path: Path, held: &PublishMirror) -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let ctx = ctx(dirs[0].path());
        let encryption = b"{\"salt\":\"test\"}".to_vec();
        let _ = ctx
            .backend()
            .put_cas(".conf/encryption.json", encryption, None)
            .await
            .unwrap();
        let repo = gitquarry_test_support::repo(&ctx, "alice/private").await.uid;
        let instance = Instance {
            backup: backend(dirs[1].path()),
            _dirs: dirs,
            ctx,
            repo,
        };
        instance.store(held).await;
        instance.replicate().await;
        if path != Path::RepoFromReplica {
            let mut run = BackupRun::starting("test", Trigger::Cli);
            let (live, cipher, classes) = (instance.ctx.backend(), &instance.ctx.cipher, [Class::Entities]);
            snapshot::capture(&live, cipher, &instance.backup, cipher, "s1", &classes, 2, &mut run)
                .await
                .unwrap();
            assert_eq!(run.failures_total, 0, "{run:?}");
        }
        instance
    }

    async fn replicate(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (everything, keep) = (Selection::default(), ReplicaFloor::Keep);
        let (live, cipher) = (self.ctx.backend(), &self.ctx.cipher);
        replica::sync(&live, cipher, &self.backup, everything, 2, keep, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    fn key(&self) -> String {
        format!("repos/{}/publish-mirrors/m1.json", self.repo)
    }

    async fn store(&self, mirror: &PublishMirror) {
        store_publish_mirror(&self.ctx, &self.repo, "m1", mirror).await;
    }

    async fn mirror(&self) -> PublishMirror {
        publish::get(&self.ctx, &self.repo, "m1").await.unwrap().unwrap().0
    }

    async fn remove(&self) {
        assert_eq!(self.ctx.backend().delete(&self.key()).await.unwrap().confirmed, 1);
    }

    async fn restore(&self, path: Path, mode: Mode) -> Option<MirrorOutcome> {
        self.restore_to(&self.ctx.backend(), path, mode).await
    }

    async fn restore_to(&self, live: &Arc<dyn Backend>, path: Path, mode: Mode) -> Option<MirrorOutcome> {
        let cipher = &self.ctx.cipher;
        let (failures, mut mirrors) = if path == Path::Snapshot {
            let report = snapshot::restore(&self.backup, cipher, live.as_ref(), cipher, "s1", mode).await;
            let report = report.unwrap();
            (report.failures, report.mirrors)
        } else {
            let report = restore_repo(&self.backup, live, cipher, &self.repo, None, mode).await;
            let report = report.unwrap();
            (report.failures, report.mirrors)
        };
        assert!(failures.is_empty(), "{path:?}: {failures:?}");
        assert!(mirrors.len() <= 1, "{mirrors:?}");
        let told = mirrors.pop()?;
        if mode != Mode::DryRun {
            let enabled = self.mirror().await.enabled;
            let expected = RestoredMirror {
                repo: self.repo.clone(),
                id: "m1".to_string(),
                label: "public".to_string(),
                outcome: told.outcome,
                enabled,
            };
            assert_eq!(told, expected);
        }
        Some(told.outcome)
    }
}

/// [`held`] with the changes that make what it is now.
fn changed(change: impl FnOnce(&mut PublishMirror)) -> PublishMirror {
    let mut mirror = held();
    mirror.token = MirrorToken::new("token-of-now".to_string());
    change(&mut mirror);
    mirror
}

#[tokio::test]
async fn a_path_excluded_since_the_backup_stays_excluded() {
    let now = changed(|mirror| {
        mirror.filter.exclude.push("secret/**".to_string());
        mirror.filter_epoch = 4;
    });
    for path in PATHS {
        let instance = Instance::backed_up(path, &held()).await;
        instance.store(&now).await;

        for mode in [Mode::DryRun, Mode::Apply] {
            let told = instance.restore(path, mode).await;

            assert_eq!(told, Some(MirrorOutcome::KeptCurrent), "{path:?} {mode:?}");
            let mirror = instance.mirror().await;
            assert_eq!(mirror.filter.exclude, ["deploy/**", "secret/**"], "{path:?} {mode:?}");
            assert_eq!((mirror.filter_epoch, mirror.enabled), (4, true), "{path:?} {mode:?}");
            assert_eq!(mirror.token.expose(), "token-of-now", "{path:?} {mode:?}");
        }
    }
}

#[tokio::test]
async fn whatever_publishes_less_now_stays() {
    type Change = fn(&mut PublishMirror);
    let sha = "a".repeat(40);
    let held = PublishMirror {
        secret_allowlist: vec![SecretAllow {
            path: "a".to_string(),
            sha,
        }],
        filter: FilterConfig {
            exclude_submodules: false,
            strip_empty_dirs: false,
            ..held().filter
        },
        ..held()
    };
    let changes: [(&str, Change); 9] = [
        ("branches", |m| m.publish_branches.clear()),
        ("tags", |m| m.publish_tags.clear()),
        ("mode", |m| m.mode = PublishMode::Snapshot),
        ("unmapped", |m| m.unmapped = UnmappedPolicy::Block),
        ("spdx", |m| m.spdx = Some("MIT".to_string())),
        ("allowlist", |m| m.secret_allowlist.clear()),
        ("submodules", |m| m.filter.exclude_submodules = true),
        ("empty dirs", |m| m.filter.strip_empty_dirs = true),
        ("filter mode", |m| {
            m.filter.mode = FilterMode::Allowlist;
            m.filter.include = vec!["src/**".to_string()];
        }),
    ];
    for (case, change) in changes {
        let instance = Instance::backed_up(Path::Snapshot, &held).await;
        let mut now = held.clone();
        change(&mut now);
        now.filter_epoch = 4;
        instance.store(&now).await;

        let told = instance.restore(Path::Snapshot, Mode::Apply).await;

        assert_eq!(told, Some(MirrorOutcome::KeptCurrent), "{case}");
        let mirror = instance.mirror().await;
        assert_eq!(format!("{mirror:?}"), format!("{now:?}"), "{case}");
    }
}

/// What the wider filter rewrote must not be taken for the stricter one's, so it gets
/// an epoch that neither had; and replacing a public history takes a person.
#[tokio::test]
async fn a_stricter_filter_of_the_backup_comes_back_in_a_new_epoch_turned_off() {
    for now_epoch in [3, 5] {
        let instance = Instance::backed_up(Path::Snapshot, &held()).await;
        let now = changed(|mirror| {
            mirror.filter.exclude.clear();
            mirror.filter_epoch = now_epoch;
        });
        instance.store(&now).await;

        let told = instance.restore(Path::Snapshot, Mode::Apply).await;

        assert_eq!(told, Some(MirrorOutcome::Rewrites), "{now_epoch}");
        let mirror = instance.mirror().await;
        assert_eq!(mirror.filter.exclude, ["deploy/**"], "{now_epoch}");
        assert_eq!((mirror.filter_epoch, mirror.enabled), (now_epoch + 1, false));
    }
}

/// It has no public history to rewrite.
#[tokio::test]
async fn a_stricter_snapshot_mirror_of_the_backup_just_comes_back() {
    let snapshot = |mut mirror: PublishMirror| {
        mirror.mode = PublishMode::Snapshot;
        mirror
    };
    let instance = Instance::backed_up(Path::Snapshot, &snapshot(held())).await;
    let now = snapshot(changed(|mirror| mirror.filter.exclude.clear()));
    instance.store(&now).await;

    assert_eq!(instance.restore(Path::Snapshot, Mode::Apply).await, None);

    let mirror = instance.mirror().await;
    assert_eq!(mirror.filter.exclude, ["deploy/**"]);
    assert_eq!((mirror.filter_epoch, mirror.enabled), (3, true));
}

#[tokio::test]
async fn settings_that_dont_compare_stay_as_they_are_now_turned_off() {
    type Change = fn(&mut PublishMirror);
    let changes: [(&str, Change); 3] = [
        ("remote", |m| {
            m.remote_url = "https://example.invalid/acme/other.git".to_string();
        }),
        ("patterns", |m| m.filter.exclude = vec!["secret/**".to_string()]),
        ("one wider, one stricter", |m| {
            m.filter.exclude.push("secret/**".to_string());
            m.publish_branches.insert("dev".to_string());
        }),
    ];
    for (case, change) in changes {
        let now = changed(|mirror| {
            change(mirror);
            mirror.filter_epoch = 4;
        });
        let instance = Instance::backed_up(Path::Snapshot, &held()).await;
        instance.store(&now).await;

        let told = instance.restore(Path::Snapshot, Mode::Apply).await;

        assert_eq!(told, Some(MirrorOutcome::CantTell), "{case}");
        let expected = PublishMirror { enabled: false, ..now };
        assert_eq!(
            format!("{:?}", instance.mirror().await),
            format!("{expected:?}"),
            "{case}"
        );
    }
}

#[tokio::test]
async fn a_mirror_with_the_same_settings_goes_back_but_for_its_epoch_and_switch() {
    for enabled in [true, false] {
        let instance = Instance::backed_up(Path::Snapshot, &held()).await;
        let now = changed(|mirror| {
            mirror.label = "renamed".to_string();
            mirror.filter_epoch = 6;
            mirror.enabled = enabled;
        });
        instance.store(&now).await;

        let told = instance.restore(Path::Snapshot, Mode::Apply).await;

        assert_eq!(told, (!enabled).then_some(MirrorOutcome::KeptOff));
        let expected = PublishMirror {
            filter_epoch: 6,
            enabled,
            ..held()
        };
        let mirror = instance.mirror().await;
        assert_eq!(format!("{mirror:?}"), format!("{expected:?}"));
        assert_eq!(mirror.token.expose(), "token-of-the-backup");
    }
}

/// Nothing tells a mirror that was deleted from one that went with its repo.
#[tokio::test]
async fn a_mirror_that_is_gone_comes_back_turned_off() {
    for path in PATHS {
        let instance = Instance::backed_up(path, &held()).await;
        instance.remove().await;

        let told = instance.restore(path, Mode::Apply).await;

        assert_eq!(told, Some(MirrorOutcome::Unknown), "{path:?}");
        let expected = PublishMirror {
            enabled: false,
            ..held()
        };
        assert_eq!(
            format!("{:?}", instance.mirror().await),
            format!("{expected:?}"),
            "{path:?}"
        );
    }
}

/// The replica was made after the snapshot, and is all that is left of the change.
#[tokio::test]
async fn a_path_excluded_in_the_replica_alone_stays_excluded() {
    for damaged in [true, false] {
        for path in [Path::Snapshot, Path::RepoFromSnapshot] {
            let instance = Instance::backed_up(path, &held()).await;
            let now = changed(|mirror| {
                mirror.filter.exclude.push("secret/**".to_string());
                mirror.filter_epoch = 4;
            });
            instance.store(&now).await;
            instance.replicate().await;
            if damaged {
                let (bucket, key) = (instance.ctx.backend(), instance.key());
                let (_, etag) = bucket.get(&key).await.unwrap();
                let list = ["not", "a mirror"];
                let stored = put_json(bucket.as_ref(), &key, &list, etag.as_deref(), &instance.ctx.cipher).await;
                assert_eq!(stored.unwrap(), Cas::Ok);
            } else {
                instance.remove().await;
            }

            let told = instance.restore(path, Mode::Apply).await;

            assert_eq!(told, Some(MirrorOutcome::Unknown), "{path:?}, damaged: {damaged}");
            let mirror = instance.mirror().await;
            assert_eq!(mirror.filter.exclude, ["deploy/**", "secret/**"]);
            assert_eq!((mirror.filter_epoch, mirror.enabled), (4, false));
        }
    }
}

#[tokio::test]
async fn a_path_excluded_while_the_restore_runs_stays_excluded() {
    for path in PATHS {
        let instance = Instance::backed_up(path, &held()).await;
        let now = changed(|mirror| {
            mirror.filter.exclude.push("secret/**".to_string());
            mirror.filter_epoch = 4;
        });
        let (bucket, cipher, key) = (instance.ctx.backend(), Arc::clone(&instance.ctx.cipher), instance.key());
        let exclude = {
            let key = key.clone();
            async move {
                let (_, etag) = bucket.get(&key).await.unwrap();
                let stored = put_json(bucket.as_ref(), &key, &now, etag.as_deref(), &cipher).await;
                assert_eq!(stored.unwrap(), Cas::Ok);
            }
        };
        let raced = Arc::new(Interrupted::new(instance.ctx.backend(), Before::Put, key, exclude));

        let live = Arc::clone(&raced) as Arc<dyn Backend>;
        let told = instance.restore_to(&live, path, Mode::Apply).await;

        assert!(raced.happened().await, "{path:?}");
        assert_eq!(told, Some(MirrorOutcome::KeptCurrent), "{path:?}");
        assert_eq!(instance.mirror().await.filter.exclude.len(), 2, "{path:?}");
    }
}

/// Of a later release, or of something this one doesn't know of.
#[tokio::test]
async fn a_setting_that_isnt_known_here_isnt_compared() {
    let instance = Instance::backed_up(Path::Snapshot, &held()).await;
    let mut now = serde_json::to_value(held()).unwrap();
    now["also_publish"] = "everything".into();
    store_publish_mirror(&instance.ctx, &instance.repo, "m1", &now).await;

    let told = instance.restore(Path::Snapshot, Mode::Apply).await;

    assert_eq!(told, Some(MirrorOutcome::CantTell));
    assert!(!instance.mirror().await.enabled);
}
