//! What was revoked, lowered or deleted since the backup stays so after a restore
//! (#1601).

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::{Group, Passkey, Permission, User};
use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_accounts::{AccountKind, AccountOutcome, Kept, RestoredAccount};
use gitquarry_core::backup::restore_credentials::{CredentialKind, RevokedCredentials};
use gitquarry_core::backup::restore_repo::{Mode, restore_repo};
use gitquarry_core::backup::snapshot::{self, RestoreReport};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, list_all_keys, put_json, settings};
use gitquarry_test_support::{account, backend, ctx};
use s3db::Entity;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Arc;

struct Instance {
    _dirs: [tempfile::TempDir; 2],
    ctx: AppContext,
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
}

impl Instance {
    async fn new() -> Self {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let ctx = ctx(dirs[0].path());
        let live = ctx.backend();
        let _ = live
            .put_cas(".conf/encryption.json", b"{\"salt\":\"test\"}".to_vec(), None)
            .await
            .unwrap();
        Instance {
            ctx,
            live,
            backup: backend(dirs[1].path()),
            _dirs: dirs,
        }
    }

    async fn capture(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (live, backup, cipher) = (&self.live, &self.backup, &self.ctx.cipher);
        snapshot::capture(live, cipher, backup, cipher, "s1", &[Class::Entities], 2, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn replicate(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (live, backup, cipher) = (&self.live, &self.backup, &self.ctx.cipher);
        let everything = Selection::default();
        replica::sync(live, cipher, backup, everything, 2, ReplicaFloor::Keep, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn restore(&self, mode: Mode) -> RestoreReport {
        let (live, cipher) = (self.live.as_ref(), &self.ctx.cipher);
        snapshot::restore(&self.backup, cipher, live, cipher, "s1", mode)
            .await
            .unwrap()
    }

    /// Dry first, which must tell the same and write nothing.
    async fn restore_telling(&self, expected: &[RestoredAccount]) -> RestoreReport {
        let before = self.contents().await;
        let dry = self.restore(Mode::DryRun).await;
        assert!(dry.failures.is_empty(), "{dry:?}");
        assert_eq!(dry.accounts, expected);
        assert_eq!(self.contents().await, before, "a dry run writes nothing");
        let report = self.restore(Mode::Apply).await;
        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(report.accounts, expected);
        assert_eq!(
            (&dry.revoked, dry.no_administrator),
            (&report.revoked, report.no_administrator)
        );
        report
    }

    async fn contents(&self) -> Vec<(String, Vec<u8>)> {
        let mut contents = Vec::new();
        for key in list_all_keys(self.live.as_ref(), "").await.unwrap() {
            let bytes = self.live.get(&key).await.unwrap().0;
            contents.push((key, bytes));
        }
        contents
    }

    async fn user(&self, name: &str) -> Option<User> {
        access::get_user(self.live.as_ref(), &self.ctx.cipher, name)
            .await
            .unwrap()
            .0
    }

    async fn change(&self, name: &str, change: impl FnOnce(&mut User)) {
        let found = access::get_user(self.live.as_ref(), &self.ctx.cipher, name).await;
        let (user, etag) = found.unwrap();
        let mut user = user.unwrap();
        change(&mut user);
        let stored = access::put_user(self.live.as_ref(), &self.ctx.cipher, &user, etag.as_deref()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }

    async fn group(&self, name: &str) -> Option<Group> {
        access::get_group(self.live.as_ref(), &self.ctx.cipher, name)
            .await
            .unwrap()
            .0
    }

    async fn store(&self, key: &str, record: &(impl Serialize + Sync)) {
        let (_, etag) = self.live.get(key).await.unwrap();
        let stored = put_json(self.live.as_ref(), key, record, etag.as_deref(), &self.ctx.cipher).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }

    async fn delete(&self, prefix: &str) {
        for key in list_all_keys(self.live.as_ref(), prefix).await.unwrap() {
            let _ = self.live.delete(&key).await.unwrap();
        }
    }
}

fn told(kind: AccountKind, name: &str, outcome: AccountOutcome) -> RestoredAccount {
    RestoredAccount {
        kind,
        name: name.to_string(),
        outcome,
    }
}

/// With a way in of each kind, and every right.
fn armed(user: &mut User, repo: &Uid) {
    user.password_hash = Some("old password".to_string());
    user.pubkeys = vec!["ssh-ed25519 old".to_string()];
    user.email = Some("old@example.org".to_string());
    user.totp_secret = Some("old secret".to_string());
    user.totp_enabled = true;
    user.totp_recovery_codes = vec!["spent".to_string(), "unspent".to_string()];
    user.repos = BTreeMap::from([(repo.clone(), Permission::Owner), (Uid::new(), Permission::Developer)]);
    user.default_permission = Some(Permission::Maintainer);
    user.is_admin = true;
    user.is_federation_moderator = true;
    user.locale_default = "es".to_string();
}

#[tokio::test]
async fn an_account_gets_back_nothing_it_has_lost() {
    let instance = Instance::new().await;
    let repo = Uid::new();
    account(&instance.ctx, "alice", None).await;
    account(&instance.ctx, "root", None).await;
    instance.change("root", |root| root.is_admin = true).await;
    instance.change("alice", |alice| armed(alice, &repo)).await;
    instance.capture().await;
    instance
        .change("alice", |alice| {
            alice.password_hash = Some("new password".to_string());
            alice.pubkeys = vec!["ssh-ed25519 new".to_string()];
            alice.email = None;
            alice.totp_recovery_codes = vec!["unspent".to_string()];
            alice.repos = BTreeMap::from([(repo.clone(), Permission::Reporter), (Uid::new(), Permission::Owner)]);
            alice.default_permission = None;
            alice.is_admin = false;
            alice.is_federation_moderator = false;
            alice.storage_quota_bytes = Some(10);
            alice.locale_default = "en".to_string();
        })
        .await;
    let before = instance.user("alice").await.unwrap();

    let kept = vec![
        Kept::Password,
        Kept::TwoFactor,
        Kept::SshKeys,
        Kept::Emails,
        Kept::Administrator,
        Kept::Moderator,
        Kept::Permissions,
        Kept::Quota,
    ];
    let report = instance
        .restore_telling(&[told(AccountKind::User, "alice", AccountOutcome::Kept(kept))])
        .await;

    assert!(!report.no_administrator);
    let alice = instance.user("alice").await.unwrap();
    assert_eq!(alice.locale_default, "es", "the rest goes back");
    assert_eq!(alice.password_hash, before.password_hash);
    assert_eq!(alice.pubkeys, before.pubkeys);
    assert_eq!(alice.email, None);
    assert_eq!(alice.totp_recovery_codes, ["unspent"]);
    assert_eq!(alice.repos, BTreeMap::from([(repo, Permission::Reporter)]));
    assert_eq!(alice.default_permission, None);
    assert!(!alice.is_admin && !alice.is_federation_moderator);
    assert_eq!(alice.storage_quota_bytes, Some(10));
}

/// A backup gives no right either that an account has got since.
#[tokio::test]
async fn an_account_has_no_right_that_the_backup_lacks() {
    let instance = Instance::new().await;
    account(&instance.ctx, "alice", None).await;
    instance.capture().await;
    instance.change("alice", |alice| armed(alice, &Uid::new())).await;

    let kept = vec![Kept::Password, Kept::TwoFactor, Kept::SshKeys, Kept::Emails];
    let report = instance
        .restore_telling(&[told(AccountKind::User, "alice", AccountOutcome::Kept(kept))])
        .await;

    let alice = instance.user("alice").await.unwrap();
    assert!(!alice.is_admin && alice.repos.is_empty() && alice.default_permission.is_none());
    assert!(report.no_administrator, "she was the only one");
}

#[tokio::test]
async fn a_deleted_account_stays_deleted() {
    let instance = Instance::new().await;
    account(&instance.ctx, "alice", None).await;
    account(&instance.ctx, "bob", None).await;
    account(&instance.ctx, "root", None).await;
    instance.capture().await;
    user::delete(&instance.ctx, "alice").await.unwrap();
    user::delete(&instance.ctx, "bob").await.unwrap();
    let other = account(&instance.ctx, "bob", None).await;
    let namespaces = list_all_keys(instance.live.as_ref(), ".conf/index/namespace/")
        .await
        .unwrap();

    instance
        .restore_telling(&[
            told(AccountKind::User, "alice", AccountOutcome::StaysDeleted),
            told(AccountKind::User, "bob", AccountOutcome::NameTaken),
        ])
        .await;

    assert!(instance.user("alice").await.is_none());
    assert_eq!(instance.user("bob").await.unwrap().uid, other.uid);
    assert_eq!(
        list_all_keys(instance.live.as_ref(), ".conf/index/namespace/")
            .await
            .unwrap(),
        namespaces,
        "the name is free"
    );
}

#[tokio::test]
async fn accounts_that_were_lost_come_back_without_a_way_in() {
    let instance = Instance::new().await;
    let alice = account(&instance.ctx, "alice", None).await;
    instance.change("alice", |alice| armed(alice, &Uid::new())).await;
    let team = Group {
        uid: Uid::new(),
        name: "team".to_string(),
        members: BTreeMap::from([(alice.uid.clone(), Permission::Owner)]),
        ..Group::default()
    };
    let (live, cipher) = (instance.live.as_ref(), &instance.ctx.cipher);
    assert_eq!(access::put_group(live, cipher, &team, None).await.unwrap(), Cas::Ok);
    instance.capture().await;
    for prefix in [".conf/users", ".conf/groups", ".conf/index/namespace/"] {
        instance.delete(prefix).await;
    }

    let report = instance
        .restore_telling(&[
            told(AccountKind::Group, "team", AccountOutcome::Disabled),
            told(AccountKind::User, "alice", AccountOutcome::Disabled),
        ])
        .await;

    assert!(report.no_administrator);
    let back = instance.user("alice").await.unwrap();
    assert_eq!((&back.uid, back.locale_default.as_str()), (&alice.uid, "es"));
    assert!(back.password_hash.is_none() && back.pubkeys.is_empty() && back.email.is_none());
    assert!(back.totp_secret.is_none() && !back.totp_enabled && back.totp_recovery_codes.is_empty());
    assert!(back.repos.is_empty() && back.default_permission.is_none() && !back.is_admin);
    assert!(back.session_epoch > 1000, "{}", back.session_epoch);
    let team = instance.group("team").await.unwrap();
    assert!(team.effective_members().is_empty());
    let found = access::resolve_user_uid(live, cipher, &alice.uid).await.unwrap();
    assert_eq!(found.unwrap().username, "alice", "its uid leads to it");
    let names = list_all_keys(live, ".conf/index/namespace/").await.unwrap();
    assert_eq!(names.len(), 1, "{names:?}");
}

#[tokio::test]
async fn an_account_whose_record_is_damaged_comes_back_without_a_way_in() {
    let instance = Instance::new().await;
    account(&instance.ctx, "alice", None).await;
    account(&instance.ctx, "root", None).await;
    instance.change("root", |root| root.is_admin = true).await;
    instance.change("alice", |alice| armed(alice, &Uid::new())).await;
    instance.capture().await;
    instance.store(".conf/users/alice.json", &["not", "a user"]).await;

    let report = instance
        .restore_telling(&[told(AccountKind::User, "alice", AccountOutcome::Disabled)])
        .await;

    assert!(!report.no_administrator);
    let alice = instance.user("alice").await.unwrap();
    assert!(alice.password_hash.is_none() && alice.pubkeys.is_empty() && !alice.is_admin);
    assert!(alice.repos.is_empty());
}

#[tokio::test]
async fn a_group_gets_back_no_member_nor_role() {
    let instance = Instance::new().await;
    let [out, lowered, raised, new] = [(); 4].map(|()| Uid::new());
    let group = |name: &str, members: &[(&Uid, Permission)]| Group {
        uid: Uid::from(format!("{name}-uid")),
        name: name.to_string(),
        members: members.iter().map(|(user, role)| ((*user).clone(), *role)).collect(),
        ..Group::default()
    };
    let key = |name: &str| Group::COLLECTION.key(name).unwrap();
    let held = Group {
        legacy_owners: [out.clone()].into(),
        description: Some("old".to_string()),
        ..group(
            "team",
            &[(&lowered, Permission::Owner), (&raised, Permission::Reporter)],
        )
    };
    instance.store(&key("team"), &held).await;
    instance
        .store(&key("gone"), &group("gone", &[(&out, Permission::Owner)]))
        .await;
    account(&instance.ctx, "root", None).await;
    instance.capture().await;
    instance.delete(&key("gone")).await;
    let now = group(
        "team",
        &[
            (&lowered, Permission::Reporter),
            (&raised, Permission::Owner),
            (&new, Permission::Owner),
        ],
    );
    instance.store(&key("team"), &now).await;

    instance
        .restore_telling(&[
            told(AccountKind::Group, "gone", AccountOutcome::StaysDeleted),
            told(AccountKind::Group, "team", AccountOutcome::Kept(vec![Kept::Members])),
        ])
        .await;

    assert!(instance.group("gone").await.is_none());
    let team = instance.group("team").await.unwrap();
    assert_eq!(team.description.as_deref(), Some("old"));
    assert_eq!(
        team.effective_members(),
        BTreeMap::from([(lowered, Permission::Reporter), (raised, Permission::Reporter)])
    );
}

#[tokio::test]
async fn a_revoked_passkey_stays_revoked_and_another_as_it_is() {
    let instance = Instance::new().await;
    account(&instance.ctx, "root", None).await;
    let passkey = |key: &str, sign_count| Passkey {
        key: key.to_string(),
        sign_count,
        ..Passkey::default()
    };
    let key = |name: &str| Passkey::COLLECTION.key(name).unwrap();
    for name in ["kept", "revoked"] {
        instance.store(&key(name), &passkey(name, 5)).await;
    }
    instance.capture().await;
    instance.store(&key("kept"), &passkey("kept", 9)).await;
    instance.delete(&key("revoked")).await;

    let report = instance.restore_telling(&[]).await;

    let expected = RevokedCredentials {
        kind: CredentialKind::Passkey,
        count: 1,
    };
    assert_eq!(report.revoked, [expected]);
    let (live, cipher) = (instance.live.as_ref(), &instance.ctx.cipher);
    assert!(Passkey::get(live, cipher, "revoked").await.unwrap().0.is_none());
    let kept = Passkey::get(live, cipher, "kept").await.unwrap().0.unwrap();
    assert_eq!(kept.sign_count, 9);
}

#[tokio::test]
async fn a_replaced_key_of_the_instance_stays_and_a_lost_one_comes_back() {
    const REPLACED: &str = ".conf/ssh_host_key.json";
    const LOST: &str = ".conf/signing_key.json";
    let instance = Instance::new().await;
    let old = serde_json::json!({ "openssh": "old" });
    instance.store(REPLACED, &old).await;
    instance.store(LOST, &old).await;
    instance.capture().await;
    instance.store(REPLACED, &serde_json::json!({ "openssh": "new" })).await;
    instance.delete(LOST).await;
    let replaced = instance.live.get(REPLACED).await.unwrap().0;

    let report = instance.restore_telling(&[]).await;

    assert_eq!(report.instance_keys, [REPLACED]);
    assert_eq!(instance.live.get(REPLACED).await.unwrap().0, replaced);
    let (sealed, _) = instance.live.get(LOST).await.unwrap();
    let plain = instance.ctx.cipher.open(LOST, &sealed).unwrap();
    assert_eq!(rmp_serde::from_slice::<serde_json::Value>(&plain).unwrap(), old);
}

/// What a repo holds is only as closed as its config says.
#[tokio::test]
async fn nothing_of_a_repo_is_restored_without_its_config() {
    for whole in [true, false] {
        let instance = Instance::new().await;
        let uid = Uid::new();
        let (live, cipher) = (instance.live.as_ref(), &instance.ctx.cipher);
        let config = RepoConfig {
            full_name: "team/proj".to_string(),
            ..RepoConfig::default()
        };
        let stored = settings::put_repo_config(live, uid.as_str(), &config, None, cipher).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
        let board = format!("repos/{uid}/board/b.json");
        instance.store(&board, &serde_json::json!({ "name": "old" })).await;
        instance.replicate().await;
        instance.capture().await;
        instance.store(&board, &serde_json::json!({ "name": "new" })).await;
        let now = live.get(&board).await.unwrap().0;
        let held = format!(".conf/backups/s1/repos/{uid}/.conf/config.json");
        damage_as_a_record(&instance, &held).await;

        let failures = if whole {
            instance.restore(Mode::Apply).await.failures
        } else {
            let backup = &instance.backup;
            restore_repo(backup, &instance.live, cipher, &uid, Some("s1"), Mode::Apply)
                .await
                .map_or_else(|e| vec![format!("{e:#}")], |report| report.failures)
        };

        assert_eq!(failures.len(), 1, "whole: {whole}, {failures:?}");
        assert_eq!(live.get(&board).await.unwrap().0, now, "whole: {whole}");
    }
}

async fn damage_as_a_record(instance: &Instance, key: &str) {
    let (_, etag) = instance.backup.get(key).await.unwrap();
    assert!(etag.is_some(), "{key}");
    let backup = instance.backup.as_ref();
    let damaged = put_json(backup, key, &["not", "a config"], etag.as_deref(), &instance.ctx.cipher).await;
    assert_eq!(damaged.unwrap(), Cas::Ok);
}
