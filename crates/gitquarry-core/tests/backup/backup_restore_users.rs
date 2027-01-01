//! What an account ended or spent since the backup stays so once its record is
//! restored: its sessions, its one-time codes, the count of its passkeys, and the
//! verdicts on commit signatures its keys gave.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::{self, revoke_sessions};
use gitquarry_core::auth::entities::{Passkey, User};
use gitquarry_core::backup::inventory::Class;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot::{self, RestoreReport};
use gitquarry_core::storage::commit_sig::{bump_signing_epoch, signing_epoch};
use gitquarry_core::storage::{Backend, Cas, put_json};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{account, ctx};
use gitquarry_wire::time::unix_secs;
use s3db::Entity;
use std::sync::Arc;

const ALICE: &str = ".conf/users/alice.json";
/// The step of a code used long ago.
const OLD_STEP: u64 = 7;

struct Instance {
    _dir: tempfile::TempDir,
    ctx: AppContext,
}

impl Instance {
    /// With alice's record backed up after she ended her sessions `ended` times.
    async fn backed_up(ended: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        account(&ctx, "alice", None).await;
        let instance = Instance { _dir: dir, ctx };
        let change = |alice: &mut User| {
            alice.session_epoch = ended;
            alice.totp_last_step = OLD_STEP;
            alice.locale_default = "es".to_string();
        };
        instance.change(change).await;
        instance.capture().await;
        instance
    }

    /// In place of the backup there was.
    async fn capture(&self) {
        let mut run = BackupRun::starting("self", Trigger::Cli);
        let (live, cipher) = (self.ctx.backend(), &self.ctx.cipher);
        for (key, _size) in live.list_prefix(".conf/backups/").await.unwrap() {
            let _ = live.delete(&key).await.unwrap();
        }
        snapshot::capture(&live, cipher, &live, cipher, "s1", &[Class::Entities], 2, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn alice(&self) -> User {
        let found = access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, "alice").await;
        found.unwrap().0.unwrap()
    }

    async fn change(&self, change: impl FnOnce(&mut User)) {
        let backend = self.ctx.backend();
        let (user, etag) = access::get_user(backend.as_ref(), &self.ctx.cipher, "alice")
            .await
            .unwrap();
        let mut user = user.unwrap();
        change(&mut user);
        let stored = access::put_user(backend.as_ref(), &self.ctx.cipher, &user, etag.as_deref()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }

    async fn end_sessions(&self) {
        revoke_sessions(&self.ctx, "alice", Locale::En).await.unwrap();
    }

    async fn restore(&self, mode: Mode) -> RestoreReport {
        self.restore_to(self.ctx.backend().as_ref(), mode).await
    }

    async fn restore_to(&self, live: &dyn Backend, mode: Mode) -> RestoreReport {
        let (backup, cipher) = (self.ctx.backend(), &self.ctx.cipher);
        let report = snapshot::restore(&backup, cipher, live, cipher, "s1", mode).await;
        let report = report.unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        report
    }
}

/// The step that the code of this moment is of.
fn step_now() -> u64 {
    unix_secs() / 30
}

#[tokio::test]
async fn sessions_ended_since_the_backup_stay_ended() {
    let instance = Instance::backed_up(1).await;
    instance.end_sessions().await;
    instance.end_sessions().await;
    instance.change(|alice| alice.locale_default = "en".to_string()).await;

    instance.restore(Mode::DryRun).await;
    assert_eq!(instance.alice().await.locale_default, "en", "a dry run writes nothing");
    instance.restore(Mode::Apply).await;

    let alice = instance.alice().await;
    assert_eq!(alice.locale_default, "es", "the rest goes back");
    assert_eq!(alice.session_epoch, 3, "the sessions open now stay open");
}

#[tokio::test]
async fn sessions_of_a_record_restored_without_its_avatar_stay_ended() {
    let instance = Instance::backed_up(1).await;
    instance
        .change(|alice| {
            alice.avatar_content_type = Some("image/png".to_string());
            alice.avatar_object = Some("gone".to_string());
        })
        .await;
    instance.capture().await;
    instance.end_sessions().await;

    let report = instance.restore(Mode::Apply).await;

    assert_eq!(report.avatars.len(), 1, "{report:?}");
    assert_eq!(instance.alice().await.session_epoch, 2);
}

/// Every epoch the account had until it was deleted may be on a cookie that hasn't
/// expired, and nothing tells how many there were.
#[tokio::test]
async fn no_session_of_a_deleted_account_opens_when_it_is_restored() {
    for name_taken in [false, true] {
        let instance = Instance::backed_up(1).await;
        let uid = instance.alice().await.uid;
        instance.end_sessions().await;
        user::delete(&instance.ctx, "alice").await.unwrap();
        if name_taken {
            account(&instance.ctx, "alice", None).await;
            instance.change(|other| other.session_epoch = 2).await;
        }

        instance.restore(Mode::Apply).await;

        let alice = instance.alice().await;
        assert_eq!(alice.uid, uid, "name taken: {name_taken}");
        assert!(
            alice.session_epoch > 1000,
            "name taken: {name_taken}, {}",
            alice.session_epoch
        );
        assert!(alice.totp_last_step > step_now() - 1, "name taken: {name_taken}");
    }
}

#[tokio::test]
async fn no_session_opens_when_the_live_record_cant_be_read() {
    for sealed in [true, false] {
        let instance = Instance::backed_up(1).await;
        let backend = instance.ctx.backend();
        let (_, etag) = backend.get(ALICE).await.unwrap();
        let damaged = if sealed {
            let list = ["not", "a user"];
            put_json(backend.as_ref(), ALICE, &list, etag.as_deref(), &instance.ctx.cipher).await
        } else {
            backend.put_cas(ALICE, b"garbage".to_vec(), etag.as_deref()).await
        };
        assert_eq!(damaged.unwrap(), Cas::Ok);

        instance.restore(Mode::Apply).await;

        let alice = instance.alice().await;
        assert_eq!(alice.locale_default, "es", "sealed: {sealed}");
        assert!(alice.session_epoch > 1000, "sealed: {sealed}, {}", alice.session_epoch);
        assert!(alice.totp_last_step > step_now() - 1, "sealed: {sealed}");
    }
}

#[tokio::test]
async fn a_damaged_copy_of_the_backup_leaves_the_live_record_alone() {
    let instance = Instance::backed_up(1).await;
    let (backend, cipher) = (instance.ctx.backend(), &instance.ctx.cipher);
    let key = format!(".conf/backups/s1/{ALICE}");
    let (_, etag) = backend.get(&key).await.unwrap();
    let damaged = put_json(backend.as_ref(), &key, &["not", "a user"], etag.as_deref(), cipher).await;
    assert_eq!(damaged.unwrap(), Cas::Ok);
    let before = backend.get(ALICE).await.unwrap();

    let report = snapshot::restore(&backend, cipher, backend.as_ref(), cipher, "s1", Mode::Apply).await;

    let failures = report.unwrap().failures;
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].starts_with(ALICE), "{failures:?}");
    assert_eq!(backend.get(ALICE).await.unwrap(), before);
}

/// A live bucket that is itself an older copy doesn't know which epochs have ended.
#[tokio::test]
async fn a_live_record_older_than_the_backup_opens_no_session_either() {
    let instance = Instance::backed_up(5).await;
    instance.change(|alice| alice.session_epoch = 2).await;

    instance.restore(Mode::Apply).await;

    let epoch = instance.alice().await.session_epoch;
    assert!(epoch > 1000, "{epoch}");
}

#[tokio::test]
async fn sessions_ended_while_the_restore_runs_stay_ended() {
    let instance = Instance::backed_up(1).await;
    let (bucket, cipher) = (instance.ctx.backend(), Arc::clone(&instance.ctx.cipher));
    let end = async move {
        let (alice, etag) = access::get_user(bucket.as_ref(), &cipher, "alice").await.unwrap();
        let mut alice = alice.unwrap();
        alice.session_epoch += 1;
        let stored = access::put_user(bucket.as_ref(), &cipher, &alice, etag.as_deref()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    };
    let raced = Interrupted::new(instance.ctx.backend(), Before::Put, ALICE, end);

    instance.restore_to(&raced, Mode::Apply).await;

    assert!(raced.happened().await);
    assert_eq!(instance.alice().await.session_epoch, 2);
}

#[tokio::test]
async fn a_code_used_since_the_backup_stays_used() {
    let instance = Instance::backed_up(1).await;
    let step = step_now();
    assert!(user::record_totp_step(&instance.ctx, "alice", step).await.unwrap());

    instance.restore(Mode::Apply).await;

    assert!(!user::record_totp_step(&instance.ctx, "alice", step).await.unwrap());
    assert!(user::record_totp_step(&instance.ctx, "alice", step + 1).await.unwrap());
}

#[tokio::test]
async fn a_passkey_keeps_its_count_and_one_that_is_gone_gets_the_backups() {
    for (now, expected) in [(Some(9), 9), (Some(3), 5), (None, 5)] {
        let instance = Instance::backed_up(0).await;
        let (backend, cipher) = (instance.ctx.backend(), &instance.ctx.cipher);
        let key = Passkey::COLLECTION.key("k1").unwrap();
        let passkey = |sign_count, label: &str| Passkey {
            key: "k1".to_string(),
            sign_count,
            label: label.to_string(),
            ..Passkey::default()
        };
        let held = passkey(5, "old").put(backend.as_ref(), cipher, None).await;
        assert_eq!(held.unwrap(), Cas::Ok);
        instance.capture().await;
        let (_, etag) = backend.get(&key).await.unwrap();
        if let Some(count) = now {
            let stored = passkey(count, "new")
                .put(backend.as_ref(), cipher, etag.as_deref())
                .await;
            assert_eq!(stored.unwrap(), Cas::Ok);
        } else {
            let _ = backend.delete(&key).await.unwrap();
        }

        instance.restore(Mode::Apply).await;

        let (restored, _etag) = Passkey::get(backend.as_ref(), cipher, "k1").await.unwrap();
        let restored = restored.unwrap();
        assert_eq!(
            (restored.sign_count, restored.label.as_str()),
            (expected, "old"),
            "{now:?}"
        );
    }
}

/// A verdict is cached under the epoch it was reached in, with the keys of then.
#[tokio::test]
async fn no_cached_verdict_on_a_signature_outlives_the_restore() {
    let instance = Instance::backed_up(0).await;
    let (backend, cipher) = (instance.ctx.backend(), &instance.ctx.cipher);
    bump_signing_epoch(backend.as_ref(), cipher).await;
    instance.capture().await;
    for _ in 0..3 {
        bump_signing_epoch(backend.as_ref(), cipher).await;
    }
    let now = signing_epoch(backend.as_ref(), cipher).await.unwrap();

    instance.restore(Mode::DryRun).await;
    assert_eq!(signing_epoch(backend.as_ref(), cipher).await.unwrap(), now);
    instance.restore(Mode::Apply).await;

    assert_eq!(signing_epoch(backend.as_ref(), cipher).await.unwrap(), now + 1);
}
