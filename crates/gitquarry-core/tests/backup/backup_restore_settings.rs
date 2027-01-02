//! A restored `.conf/global.json` is no looser than the live one (#1614).

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot;
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::storage::{Backend, Cas, put_json, settings};
use gitquarry_test_support::{backend, cipher};
use std::sync::Arc;

const KEY: &str = ".conf/global.json";

struct Buckets {
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
    _dirs: [tempfile::TempDir; 2],
}

impl Buckets {
    /// With a snapshot of `held`.
    async fn backed_up(held: &ServerSettings) -> Self {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let [live, backup] = [&dirs[0], &dirs[1]].map(|dir| backend(dir.path()));
        let buckets = Buckets {
            live,
            backup,
            _dirs: dirs,
        };
        let meta = b"{\"salt\":\"test\"}".to_vec();
        for bucket in [&buckets.live, &buckets.backup] {
            let _ = bucket
                .put_cas(".conf/encryption.json", meta.clone(), None)
                .await
                .unwrap();
        }
        buckets.store(held).await;
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (live, backup) = (&buckets.live, &buckets.backup);
        snapshot::capture(
            live,
            &cipher(),
            backup,
            &cipher(),
            "s1",
            &[Class::Entities],
            2,
            &mut run,
        )
        .await
        .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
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

    async fn store(&self, settings: &ServerSettings) {
        let (_, etag) = self.live.get(KEY).await.unwrap();
        let stored = put_json(self.live.as_ref(), KEY, settings, etag.as_deref(), &cipher()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }

    async fn restore(&self, mode: Mode) -> Vec<String> {
        let report = snapshot::restore(&self.backup, &cipher(), self.live.as_ref(), &cipher(), "s1", mode).await;
        let report = report.unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        report.settings_kept
    }

    async fn now(&self) -> ServerSettings {
        settings::get_settings(self.live.as_ref(), &cipher()).await.unwrap().0
    }
}

fn some(value: &str) -> Option<String> {
    Some(value.to_string())
}

fn loose() -> ServerSettings {
    ServerSettings {
        web_bind: some("0.0.0.0:8080"),
        oidc_issuer_url: some("https://old.example.org"),
        oidc_client_id: some("old"),
        oidc_client_secret: some("old secret"),
        oidc_redirect_base_url: some("https://git.example.org"),
        mirror_extra_hosts: vec!["kept.example.org".to_string(), "internal".to_string()],
        backup_dest: some("path:/old"),
        backup_enabled: true,
        backup_include_audit: Some(false),
        backup_keep: Some(2),
        backup_delete_grace_days: Some(1),
        source_link: some("team/old"),
        ..ServerSettings::default()
    }
}

#[tokio::test]
async fn the_settings_that_were_hardened_stay_so() {
    let buckets = Buckets::backed_up(&loose()).await;
    let now = ServerSettings {
        web_bind: some("127.0.0.1:8080"),
        mirror_extra_hosts: vec!["kept.example.org".to_string(), "new.example.org".to_string()],
        backup_dest: some("path:/new"),
        backup_keep: Some(9),
        source_link: some("team/new"),
        ..ServerSettings::default()
    };
    buckets.store(&now).await;

    let told = buckets.restore(Mode::DryRun).await;
    assert_eq!(
        buckets.now().await.source_link,
        now.source_link,
        "a dry run writes nothing"
    );
    assert_eq!(buckets.restore(Mode::Apply).await, told);

    for name in [
        "web_bind",
        "oidc_issuer_url",
        "oidc_client_secret",
        "mirror_extra_hosts",
        "backup_keep",
    ] {
        assert!(told.iter().any(|kept| kept == name), "{name}: {told:?}");
    }
    assert!(!told.iter().any(|kept| kept == "source_link"), "{told:?}");
    let restored = buckets.now().await;
    assert_eq!(restored.web_bind, now.web_bind);
    assert_eq!((restored.oidc_issuer_url, restored.oidc_client_secret), (None, None));
    assert_eq!(restored.mirror_extra_hosts, ["kept.example.org"]);
    assert_eq!(
        (restored.backup_dest, restored.backup_enabled),
        (now.backup_dest, false)
    );
    assert_eq!(
        restored.backup_include_audit, None,
        "the audit log stays in the backups"
    );
    assert_eq!(
        (restored.backup_keep, restored.backup_delete_grace_days),
        (Some(9), None)
    );
    assert_eq!(restored.source_link, some("team/old"), "the rest goes back");
}

#[tokio::test]
async fn settings_that_were_lost_come_back_as_strict_as_the_replicas() {
    for replicated in [true, false] {
        let buckets = Buckets::backed_up(&loose()).await;
        if replicated {
            let hardened = ServerSettings {
                web_bind: some("127.0.0.1:8080"),
                mirror_extra_hosts: Vec::new(),
                oidc_issuer_url: some("https://new.example.org"),
                ..loose()
            };
            buckets.store(&hardened).await;
            buckets.replicate().await;
        }
        let _ = buckets.live.delete(KEY).await.unwrap();

        buckets.restore(Mode::Apply).await;

        let restored = buckets.now().await;
        assert!(restored.mirror_extra_hosts.is_empty(), "replicated: {replicated}");
        let expected = replicated.then(|| "https://new.example.org".to_string());
        assert_eq!(restored.oidc_issuer_url, expected, "replicated: {replicated}");
        if replicated {
            assert_eq!(restored.web_bind, some("127.0.0.1:8080"));
        }
    }
}
