//! What a repo sends out after a restore goes nowhere it doesn't go now (#1612, #1613).

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_outbound::{OutboundOutcome, RestoredOutbound};
use gitquarry_core::backup::restore_repo::{Mode, restore_repo};
use gitquarry_core::backup::snapshot;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, list_all_keys, put_json};
use gitquarry_test_support::{backend, cipher, repo_config};
use serde_json::{Value, json};
use std::sync::Arc;

struct Buckets {
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
    repo: Uid,
    _dirs: [tempfile::TempDir; 2],
}

/// Everything a restore has to say of what it sends out.
#[derive(Debug, Default, PartialEq)]
struct Told {
    webhooks: Vec<RestoredOutbound>,
    mirrors: Vec<RestoredOutbound>,
}

impl Buckets {
    async fn new() -> Self {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let [live, backup] = [&dirs[0], &dirs[1]].map(|dir| backend(dir.path()));
        let repo = Uid::new();
        let meta = b"{\"salt\":\"test\"}".to_vec();
        for bucket in [&live, &backup] {
            let _ = bucket
                .put_cas(".conf/encryption.json", meta.clone(), None)
                .await
                .unwrap();
        }
        repo_config(live.as_ref(), &cipher(), &repo, "team/proj").await;
        Buckets {
            live,
            backup,
            repo,
            _dirs: dirs,
        }
    }

    fn key(&self, tail: &str) -> String {
        format!("repos/{}/{tail}", self.repo)
    }

    async fn store(&self, tail: &str, record: &Value) {
        let key = self.key(tail);
        let (_, etag) = self.live.get(&key).await.unwrap();
        let stored = put_json(self.live.as_ref(), &key, record, etag.as_deref(), &cipher()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }

    async fn stored(&self, tail: &str) -> Value {
        let key = self.key(tail);
        let (sealed, etag) = self.live.get(&key).await.unwrap();
        assert!(etag.is_some(), "{key}");
        rmp_serde::from_slice(&cipher().open(&key, &sealed).unwrap()).unwrap()
    }

    async fn capture(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (live, backup) = (&self.live, &self.backup);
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
    }

    async fn replicate(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (everything, keep) = (Selection::default(), ReplicaFloor::Keep);
        replica::sync(&self.live, &cipher(), &self.backup, everything, 2, keep, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn purge(&self) {
        for key in list_all_keys(self.live.as_ref(), &self.key("")).await.unwrap() {
            let _ = self.live.delete(&key).await.unwrap();
        }
    }

    /// With the whole snapshot, or the repo alone.
    async fn restore(&self, whole: bool, mode: Mode) -> Told {
        let (failures, told) = if whole {
            let live = self.live.as_ref();
            let report = snapshot::restore(&self.backup, &cipher(), live, &cipher(), "s1", mode).await;
            let report = report.unwrap();
            let (webhooks, mirrors) = (report.webhooks, report.external_mirrors);
            (report.failures, Told { webhooks, mirrors })
        } else {
            let report = restore_repo(&self.backup, &self.live, &cipher(), &self.repo, Some("s1"), mode).await;
            let report = report.unwrap();
            let (webhooks, mirrors) = (report.webhooks, report.external_mirrors);
            (report.failures, Told { webhooks, mirrors })
        };
        assert!(failures.is_empty(), "{failures:?}");
        told
    }

    /// Dry first, which must tell the same and write nothing of `tail`.
    async fn restore_telling(&self, whole: bool, tail: &str) -> Told {
        let before = self.live.get(&self.key(tail)).await.unwrap().0;
        let told = self.restore(whole, Mode::DryRun).await;
        assert_eq!(self.live.get(&self.key(tail)).await.unwrap().0, before);
        assert_eq!(self.restore(whole, Mode::Apply).await, told);
        told
    }

    fn told(&self, id: &str, outcome: OutboundOutcome) -> RestoredOutbound {
        RestoredOutbound {
            repo: self.repo.clone(),
            id: id.to_string(),
            outcome,
        }
    }
}

const WEBHOOK: &str = "webhooks/0123456789abcdef.json";
const WEBHOOK_ID: &str = "0123456789abcdef";

fn webhook(url: &str, active: bool) -> Value {
    json!({
        "id": WEBHOOK_ID,
        "url": url,
        "events": ["push"],
        "active": active,
        "secret": format!("secret of {url}"),
        "redelivered_at_ms": 0,
    })
}

#[tokio::test]
async fn a_changed_webhook_keeps_its_address_and_its_secret() {
    for whole in [true, false] {
        for (now_on, held_on) in [(true, true), (false, true), (true, false)] {
            let case = format!("whole: {whole}, on now: {now_on}, then: {held_on}");
            let buckets = Buckets::new().await;
            buckets.replicate().await;
            buckets.store(WEBHOOK, &webhook("https://old", held_on)).await;
            buckets.capture().await;
            buckets.store(WEBHOOK, &webhook("https://new", now_on)).await;

            let told = buckets.restore_telling(whole, WEBHOOK).await;

            let expected = [buckets.told(WEBHOOK_ID, OutboundOutcome::KeptCurrent)];
            assert_eq!(told.webhooks, expected, "{case}");
            let expected = webhook("https://new", now_on && held_on);
            assert_eq!(buckets.stored(WEBHOOK).await, expected, "{case}");
        }
    }
}

#[tokio::test]
async fn an_unchanged_webhook_comes_back_as_it_was() {
    for whole in [true, false] {
        let buckets = Buckets::new().await;
        buckets.store(WEBHOOK, &webhook("https://old", true)).await;
        buckets.replicate().await;
        buckets.capture().await;

        assert_eq!(buckets.restore_telling(whole, WEBHOOK).await, Told::default());

        assert_eq!(buckets.stored(WEBHOOK).await, webhook("https://old", true));
    }
}

#[tokio::test]
async fn a_webhook_that_is_gone_or_damaged_comes_back_turned_off() {
    for whole in [true, false] {
        for damaged in [true, false] {
            let case = format!("whole: {whole}, damaged: {damaged}");
            let buckets = Buckets::new().await;
            buckets.store(WEBHOOK, &webhook("https://old", true)).await;
            buckets.capture().await;
            buckets.store(WEBHOOK, &webhook("https://new", true)).await;
            buckets.replicate().await;
            if damaged {
                buckets.store(WEBHOOK, &json!(["not", "a webhook"])).await;
            } else {
                let _ = buckets.live.delete(&buckets.key(WEBHOOK)).await.unwrap();
            }

            let told = buckets.restore_telling(whole, WEBHOOK).await;

            let expected = [buckets.told(WEBHOOK_ID, OutboundOutcome::TurnedOff)];
            assert_eq!(told.webhooks, expected, "{case}");
            assert_eq!(
                buckets.stored(WEBHOOK).await,
                webhook("https://new", false),
                "{case}: as the replica has it, which is newer"
            );
        }
    }
}

/// They hold the secrets that the record had.
#[tokio::test]
async fn no_copy_of_a_deleted_webhook_or_mirror_comes_back() {
    for whole in [true, false] {
        let buckets = Buckets::new().await;
        let copies = [
            "webhooks/.deleted/0123456789abcdef.json",
            "mirrors/.history/m1/1.json",
            "publish-mirrors/.deleted/m1.json",
        ];
        for copy in copies {
            buckets.store(copy, &json!({ "secret": "old" })).await;
        }
        buckets.replicate().await;
        buckets.capture().await;
        buckets.purge().await;

        buckets.restore(whole, Mode::Apply).await;

        for copy in copies {
            let (_, etag) = buckets.live.get(&buckets.key(copy)).await.unwrap();
            assert!(etag.is_none(), "whole: {whole}, {copy}");
        }
    }
}

const MIRROR: &str = "mirrors/m1.json";

fn mirror(url: &str, enabled: bool, synced: &str) -> Value {
    json!({
        "id": "m1",
        "remote_url": url,
        "token": "a token",
        "enabled": enabled,
        "branch_patterns": [],
        "deletions": "auto",
        "deletions_ready": true,
        "last_synced": { "refs/heads/main": synced },
    })
}

#[tokio::test]
async fn a_narrowed_external_mirror_stays_so_with_what_the_backup_remembers() {
    for whole in [true, false] {
        let buckets = Buckets::new().await;
        buckets.replicate().await;
        buckets.store(MIRROR, &mirror("https://forge", true, "old")).await;
        buckets.capture().await;
        let mut now = mirror("https://forge", true, "new");
        now["branch_patterns"] = json!(["public/*"]);
        now["token"] = json!("a new token");
        now["rate_limited_until"] = json!(7);
        buckets.store(MIRROR, &now).await;

        let told = buckets.restore_telling(whole, MIRROR).await;

        let expected = [buckets.told("m1", OutboundOutcome::KeptCurrent)];
        assert_eq!(told.mirrors, expected, "whole: {whole}");
        now["last_synced"] = json!({ "refs/heads/main": "old" });
        now["deletions_ready"] = json!(false);
        assert_eq!(buckets.stored(MIRROR).await, now, "whole: {whole}");
    }
}

#[tokio::test]
async fn an_external_mirror_of_another_remote_remembers_nothing_of_it() {
    for whole in [true, false] {
        let buckets = Buckets::new().await;
        buckets.replicate().await;
        buckets.store(MIRROR, &mirror("https://old", true, "old")).await;
        buckets.capture().await;
        buckets.store(MIRROR, &mirror("https://new", false, "new")).await;

        let told = buckets.restore_telling(whole, MIRROR).await;

        let expected = [buckets.told("m1", OutboundOutcome::KeptCurrent)];
        assert_eq!(told.mirrors, expected, "whole: {whole}");
        let stored = buckets.stored(MIRROR).await;
        assert_eq!(
            (&stored["remote_url"], &stored["enabled"]),
            (&json!("https://new"), &json!(false))
        );
        assert_eq!(stored.get("last_synced"), None, "whole: {whole}");
        assert_eq!(stored["deletions_ready"], false, "whole: {whole}");
    }
}

#[tokio::test]
async fn an_external_mirror_that_is_gone_comes_back_turned_off() {
    for whole in [true, false] {
        let buckets = Buckets::new().await;
        buckets.store(MIRROR, &mirror("https://forge", true, "old")).await;
        buckets.replicate().await;
        buckets.capture().await;
        buckets.purge().await;

        let told = buckets.restore_telling(whole, MIRROR).await;

        let expected = [buckets.told("m1", OutboundOutcome::TurnedOff)];
        assert_eq!(told.mirrors, expected, "whole: {whole}");
        let mut expected = mirror("https://forge", false, "old");
        expected["deletions_ready"] = json!(false);
        assert_eq!(buckets.stored(MIRROR).await, expected, "whole: {whole}");
    }
}
