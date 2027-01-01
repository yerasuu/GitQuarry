use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Group, GroupIndexes, Permission, Team, User, UserIndexes};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::migrations;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, settings};
use gitquarry_test_support::{backend, cipher};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// How many a server applies by itself to a bucket an older release created.
const AT_STARTUP: usize = migrations::PREVIOUS_RELEASE_REVISION as usize;

async fn store_user(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, username: &str) -> User {
    let user = User {
        uid: Uid::new(),
        username: username.to_string(),
        ..Default::default()
    };
    let _ = access::put_user(backend.as_ref(), cipher, &user, None).await.unwrap();
    user.claim_uid(backend.as_ref(), cipher).await.unwrap();
    user
}

/// A group exactly as an older release stored it: membership in `owners` and
/// `teams`, nothing in `members`, no `user-group` index pointer.
async fn store_legacy_group(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    name: &str,
    owners: &[&User],
    teams: Vec<Team>,
) -> Group {
    let group = Group {
        uid: Uid::new(),
        name: name.to_string(),
        legacy_owners: owners.iter().map(|u| u.uid.clone()).collect(),
        legacy_teams: teams,
        ..Default::default()
    };
    let _ = access::put_group(backend.as_ref(), cipher, &group, None).await.unwrap();
    group.claim_uid(backend.as_ref(), cipher).await.unwrap();
    group
}

#[tokio::test]
async fn a_fresh_bucket_reports_version_zero_and_every_migration_pending() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    assert_eq!(
        migrations::stored_version(backend.as_ref(), &cipher)
            .await
            .unwrap()
            .version,
        0
    );
    assert_eq!(
        migrations::pending(backend.as_ref(), &cipher).await.unwrap().len(),
        migrations::MIGRATIONS.len()
    );
}

/// The dry run must not touch anything — it's what `gitquarry migrate`
/// prints before an operator decides to deploy.
#[tokio::test]
async fn plan_reports_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let alice = store_user(&backend, &cipher, "alice").await;
    store_legacy_group(&backend, &cipher, "acme", &[&alice], Vec::new()).await;

    let planned = migrations::plan(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    let group_members = planned.iter().find(|(m, _)| m.name == "group-members").unwrap();
    assert!(group_members.1.changed > 0);

    let stored = access::get_group(backend.as_ref(), &cipher, "acme")
        .await
        .unwrap()
        .0
        .unwrap();
    assert!(stored.members.is_empty());
    assert_eq!(stored.legacy_owners.len(), 1);
    assert_eq!(
        migrations::stored_version(backend.as_ref(), &cipher)
            .await
            .unwrap()
            .version,
        0
    );
}

#[tokio::test]
async fn run_pending_folds_legacy_membership_and_stamps_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let alice = store_user(&backend, &cipher, "alice").await;
    let bob = store_user(&backend, &cipher, "bob").await;
    store_legacy_group(
        &backend,
        &cipher,
        "acme",
        &[&alice],
        vec![Team {
            name: "everyone".to_string(),
            members: BTreeSet::from([bob.uid.clone()]),
            permission: Permission::Developer,
            repos: None,
        }],
    )
    .await;

    let applied = migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    assert_eq!(applied.len(), AT_STARTUP);
    assert!(applied.iter().all(|(_, outcome)| outcome.incomplete == 0));

    let stored = access::get_group(backend.as_ref(), &cipher, "acme")
        .await
        .unwrap()
        .0
        .unwrap();
    assert_eq!(stored.members.get(&alice.uid), Some(&Permission::Owner));
    assert_eq!(stored.members.get(&bob.uid), Some(&Permission::Developer));
    assert!(stored.legacy_owners.is_empty());
    assert!(stored.legacy_teams.is_empty());

    // Both members are now findable without scanning every group.
    for uid in [&alice.uid, &bob.uid] {
        let mine = access::list_groups_for_user(backend.as_ref(), &cipher, uid)
            .await
            .unwrap();
        assert_eq!(mine.len(), 1, "{uid} should belong to one group");
    }
    assert_eq!(
        migrations::stored_version(backend.as_ref(), &cipher)
            .await
            .unwrap()
            .version,
        migrations::PREVIOUS_RELEASE_REVISION
    );
}

/// A team that only covered some of the group's repos must not become a
/// group-wide role — that would hand its members that tier on every other
/// repo in the group. It becomes an explicit per-repo grant instead.
#[tokio::test]
async fn a_scoped_team_becomes_a_per_repo_grant_not_a_group_role() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let alice = store_user(&backend, &cipher, "alice").await;
    let web = Uid::new();
    store_legacy_group(
        &backend,
        &cipher,
        "acme",
        &[],
        vec![Team {
            name: "frontend".to_string(),
            members: BTreeSet::from([alice.uid.clone()]),
            permission: Permission::Maintainer,
            repos: Some(BTreeSet::from([web.clone()])),
        }],
    )
    .await;

    migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();

    let group = access::get_group(backend.as_ref(), &cipher, "acme")
        .await
        .unwrap()
        .0
        .unwrap();
    assert!(group.members.is_empty(), "a scoped team grants nothing group-wide");
    let stored = access::get_user(backend.as_ref(), &cipher, "alice")
        .await
        .unwrap()
        .0
        .unwrap();
    assert_eq!(stored.repos.get(&web), Some(&Permission::Maintainer));
}

/// An existing higher grant survives: the migration only ever raises, which
/// is also what makes re-running it safe.
#[tokio::test]
async fn a_scoped_team_never_lowers_a_grant_the_user_already_holds() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let web = Uid::new();
    let alice = User {
        uid: Uid::new(),
        username: "alice".to_string(),
        repos: BTreeMap::from([(web.clone(), Permission::Owner)]),
        ..Default::default()
    };
    let _ = access::put_user(backend.as_ref(), &cipher, &alice, None).await.unwrap();
    alice.claim_uid(backend.as_ref(), &cipher).await.unwrap();
    store_legacy_group(
        &backend,
        &cipher,
        "acme",
        &[],
        vec![Team {
            name: "readers".to_string(),
            members: BTreeSet::from([alice.uid.clone()]),
            permission: Permission::Reporter,
            repos: Some(BTreeSet::from([web.clone()])),
        }],
    )
    .await;

    migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();

    let stored = access::get_user(backend.as_ref(), &cipher, "alice")
        .await
        .unwrap()
        .0
        .unwrap();
    assert_eq!(stored.repos.get(&web), Some(&Permission::Owner));
}

/// Idempotence is the contract every migration here has to meet: the version
/// is stamped only after a pass finishes, so a crash or a second instance
/// re-runs it.
#[tokio::test]
async fn running_twice_changes_nothing_the_second_time() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let alice = store_user(&backend, &cipher, "alice").await;
    store_legacy_group(&backend, &cipher, "acme", &[&alice], Vec::new()).await;

    migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    let after_first = access::get_group(backend.as_ref(), &cipher, "acme")
        .await
        .unwrap()
        .0
        .unwrap();

    assert!(
        migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap()
            .is_empty(),
        "a stamped bucket has nothing pending"
    );
    let after_second = access::get_group(backend.as_ref(), &cipher, "acme")
        .await
        .unwrap()
        .0
        .unwrap();
    assert_eq!(after_first, after_second);
}

/// The audit trail is what tells an operator which release touched the
/// bucket, so it has to name the migration, not just count it.
#[tokio::test]
async fn the_stamp_records_what_was_applied() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    let state = migrations::stored_version(backend.as_ref(), &cipher).await.unwrap();
    assert_eq!(state.version, migrations::PREVIOUS_RELEASE_REVISION);
    assert_eq!(state.applied.len(), AT_STARTUP);
    assert_eq!(state.applied[0].name, "group-members");
    assert!(!state.applied[0].at.is_empty());
}

/// Every entry in the registry must have a runner arm behind it — a new
/// migration added to the list without one would otherwise stamp itself as
/// applied while doing nothing.
#[tokio::test]
async fn every_registered_migration_is_dispatchable() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let planned = migrations::plan(&backend, &cipher, migrations::Step::Contract)
        .await
        .unwrap();
    assert_eq!(planned.len(), migrations::MIGRATIONS.len());
    assert_eq!(
        migrations::MIGRATIONS.last().map(|m| m.version),
        Some(migrations::CURRENT_DATA_VERSION),
        "CURRENT_DATA_VERSION must match the highest registered migration"
    );
}

/// A grant held in `User::repos` with no repo permission index entry — what
/// the admin user page wrote before 0.6.0 — must end up listed on the repo.
#[tokio::test]
async fn an_unindexed_grant_is_indexed_and_a_second_run_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let repo_uid = Uid::new();
    let mut alice = store_user(&backend, &cipher, "alice").await;
    alice.repos.insert(repo_uid.clone(), Permission::Developer);
    let (_, etag) = access::get_user(backend.as_ref(), &cipher, "alice").await.unwrap();
    let _ = access::put_user(backend.as_ref(), &cipher, &alice, etag.as_deref())
        .await
        .unwrap();
    assert!(
        access::list_repo_permissions(&backend, &cipher, &repo_uid)
            .await
            .unwrap()
            .items
            .is_empty()
    );

    let planned = migrations::plan(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    let index = planned.iter().find(|(m, _)| m.name == "repo-permission-index").unwrap();
    assert_eq!(index.1.changed, 1);
    assert!(
        access::list_repo_permissions(&backend, &cipher, &repo_uid)
            .await
            .unwrap()
            .items
            .is_empty()
    );

    migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    let granted: Vec<String> = access::list_repo_permissions(&backend, &cipher, &repo_uid)
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|(u, p)| format!("{}:{p:?}", u.username))
        .collect();
    assert_eq!(granted, ["alice:Developer"]);

    let rerun = gitquarry_core::migrations::repo_permission_index::run(&backend, &cipher, migrations::Mode::Apply)
        .await
        .unwrap();
    assert_eq!(rerun.changed, 0);
}

#[derive(Debug, Clone)]
enum Fault {
    /// It loses its CAS to another writer.
    Loses,
    Fails,
    /// Not a write: every read after the first one fails.
    FailsReadAgain,
    /// Not a write: another process stores this record right after the first read.
    ChangesOnceRead(Vec<u8>),
}

/// The bucket, where the first write under `prefix` meets `fault`.
#[derive(Debug)]
struct FaultyOnce {
    inner: Arc<dyn Backend>,
    prefix: String,
    fault: Fault,
    armed: AtomicBool,
}

impl FaultyOnce {
    fn over(inner: &Arc<dyn Backend>, prefix: &str, fault: Fault) -> Arc<dyn Backend> {
        Arc::new(FaultyOnce {
            inner: Arc::clone(inner),
            prefix: prefix.to_string(),
            fault,
            armed: AtomicBool::new(true),
        })
    }

    fn is_first(&self, key: &str) -> bool {
        key.starts_with(&self.prefix) && self.armed.swap(false, Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Backend for FaultyOnce {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        if matches!(self.fault, Fault::FailsReadAgain) && key.starts_with(&self.prefix) && !self.is_first(key) {
            anyhow::bail!("the store is having a bad day");
        }
        let read = self.inner.get(key).await?;
        if let Fault::ChangesOnceRead(record) = &self.fault
            && self.is_first(key)
        {
            replace(&self.inner, key, record.clone()).await;
        }
        Ok(read)
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        match self.fault {
            Fault::Loses if self.is_first(key) => Ok(Cas::Conflict),
            Fault::Fails if self.is_first(key) => anyhow::bail!("the store is having a bad day"),
            _ => self.inner.put_cas(key, body, expected_etag).await,
        }
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_scoped_grant_that_loses_its_write_is_made_by_the_next_pass() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let alice = store_user(&backend, &cipher, "alice").await;
    let web = Uid::new();
    store_legacy_group(
        &backend,
        &cipher,
        "acme",
        &[],
        vec![Team {
            name: "frontend".to_string(),
            members: BTreeSet::from([alice.uid.clone()]),
            permission: Permission::Maintainer,
            repos: Some(BTreeSet::from([web.clone()])),
        }],
    )
    .await;

    let busy = FaultyOnce::over(&backend, ".conf/users/alice", Fault::Loses);
    let interrupted = migrations::run_pending(&busy, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    assert_eq!(interrupted.last().unwrap().1.incomplete, 1);
    migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();

    let (stored, _etag) = access::get_user(backend.as_ref(), &cipher, "alice").await.unwrap();
    assert_eq!(stored.unwrap().repos.get(&web), Some(&Permission::Maintainer));
}

/// An explicit grant wins over the group's, so one made for the team would
/// have left the owner with the team's tier.
#[tokio::test]
async fn a_scoped_team_never_lowers_what_the_group_already_gives() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let alice = store_user(&backend, &cipher, "alice").await;
    let web = Uid::new();
    let acme = store_legacy_group(&backend, &cipher, "acme", &[&alice], Vec::new()).await;
    let sites = store_legacy_group(
        &backend,
        &cipher,
        "acme/sites",
        &[],
        vec![Team {
            name: "readers".to_string(),
            members: BTreeSet::from([alice.uid.clone()]),
            permission: Permission::Reporter,
            repos: Some(BTreeSet::from([web.clone()])),
        }],
    )
    .await;
    let (stored, etag) = access::get_group(backend.as_ref(), &cipher, "acme/sites")
        .await
        .unwrap();
    let nested = Group {
        parent: Some(acme.uid),
        ..stored.unwrap()
    };
    let _ = access::put_group(backend.as_ref(), &cipher, &nested, etag.as_deref())
        .await
        .unwrap();
    let config = RepoConfig {
        uid: web.clone(),
        full_name: "acme/sites/web".to_string(),
        owner: Some(OwnerRef::Group(sites.uid)),
        ..Default::default()
    };
    let _ = settings::put_repo_config(backend.as_ref(), web.as_str(), &config, None, &cipher)
        .await
        .unwrap();
    let claimed =
        settings::claim_repo_name_self_healing(backend.as_ref(), &cipher, "acme/sites/web", &web, |_| async {
            Ok(false)
        })
        .await
        .unwrap();
    assert!(claimed);
    let tier = || access::effective_permission_for(backend.as_ref(), &cipher, "alice", "acme/sites/web");
    assert_eq!(tier().await.unwrap(), Some(Permission::Owner));

    migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();

    assert_eq!(tier().await.unwrap(), Some(Permission::Owner));
}

/// A group answers only for the repos in its namespace, so once one is moved
/// away its teams no longer reach it, and the migration must not bring that
/// access back. One moved into a subgroup is still reached.
#[tokio::test]
async fn a_scoped_team_grants_nothing_on_a_repo_that_left_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let alice = store_user(&backend, &cipher, "alice").await;
    let mut repos = BTreeSet::new();
    for full_name in ["bob/web", "acme-labs/web", "acme/sites/web"] {
        let uid = Uid::new();
        let config = RepoConfig {
            full_name: full_name.to_string(),
            ..Default::default()
        };
        let _ = settings::put_repo_config(backend.as_ref(), uid.as_str(), &config, None, &cipher)
            .await
            .unwrap();
        settings::claim_repo_name_self_healing(backend.as_ref(), &cipher, full_name, &uid, |_| async { Ok(false) })
            .await
            .unwrap();
        repos.insert(uid);
    }
    store_legacy_group(
        &backend,
        &cipher,
        "acme",
        &[],
        vec![Team {
            name: "frontend".to_string(),
            members: BTreeSet::from([alice.uid.clone()]),
            permission: Permission::Maintainer,
            repos: Some(repos),
        }],
    )
    .await;

    for migrated in [false, true] {
        if migrated {
            migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
                .await
                .unwrap();
            assert_eq!(version(&backend, &cipher).await, migrations::PREVIOUS_RELEASE_REVISION);
        }
        for (full_name, expected) in [
            ("bob/web", None),
            ("acme-labs/web", None),
            ("acme/sites/web", Some(Permission::Maintainer)),
        ] {
            let tier = access::effective_permission_for(backend.as_ref(), &cipher, "alice", full_name)
                .await
                .unwrap();
            assert_eq!(tier, expected, "{full_name}, migrated: {migrated}");
        }
    }
}

async fn version(backend: &Arc<dyn Backend>, cipher: &Cipher) -> u32 {
    migrations::stored_version(backend.as_ref(), cipher)
        .await
        .unwrap()
        .version
}

#[tokio::test]
async fn an_unreadable_record_keeps_its_migration_pending() {
    for (damaged, stamped) in [(".conf/groups/acme.json", 0), (".conf/users/alice.json", 1)] {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend(dir.path());
        let cipher = cipher();
        store_user(&backend, &cipher, "alice").await;
        store_legacy_group(&backend, &cipher, "acme", &[], Vec::new()).await;
        let (good, etag) = backend.get(damaged).await.unwrap();
        assert!(etag.is_some(), "{damaged} is where the record is");
        let _ = backend
            .put_cas(damaged, b"damaged".to_vec(), etag.as_deref())
            .await
            .unwrap();

        let applied = migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap();
        assert_eq!(applied.last().unwrap().1.incomplete, 1, "{damaged}");
        assert_eq!(version(&backend, &cipher).await, stamped, "{damaged}");

        let (_, etag) = backend.get(damaged).await.unwrap();
        let _ = backend.put_cas(damaged, good, etag.as_deref()).await.unwrap();
        migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap();
        assert_eq!(version(&backend, &cipher).await, migrations::PREVIOUS_RELEASE_REVISION);
    }
}

#[tokio::test]
async fn an_index_entry_that_cannot_be_written_keeps_its_migration_pending() {
    for (index, stamped) in [(".conf/index/user-group/", 0), (".conf/index/repo-permission/", 1)] {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend(dir.path());
        let cipher = cipher();
        let mut alice = store_user(&backend, &cipher, "alice").await;
        alice.repos.insert(Uid::new(), Permission::Reporter);
        let (_, etag) = access::get_user(backend.as_ref(), &cipher, "alice").await.unwrap();
        let _ = access::put_user(backend.as_ref(), &cipher, &alice, etag.as_deref())
            .await
            .unwrap();
        store_legacy_group(&backend, &cipher, "acme", &[&alice], Vec::new()).await;

        let faulty = FaultyOnce::over(&backend, index, Fault::Fails);
        let applied = migrations::run_pending(&faulty, &cipher, migrations::Step::Rolling)
            .await
            .unwrap();
        assert_eq!(applied.last().unwrap().1.incomplete, 1, "{index}");
        assert_eq!(version(&backend, &cipher).await, stamped, "{index}");
    }
}

async fn replace(backend: &Arc<dyn Backend>, key: &str, with: Vec<u8>) -> Vec<u8> {
    let (held, etag) = backend.get(key).await.unwrap();
    assert!(etag.is_some(), "{key} is where the record is");
    let _ = backend.put_cas(key, with, etag.as_deref()).await.unwrap();
    held
}

async fn store_repo(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, full_name: &str) -> Uid {
    let uid = Uid::new();
    let config = RepoConfig {
        uid: uid.clone(),
        full_name: full_name.to_string(),
        ..Default::default()
    };
    let _ = settings::put_repo_config(backend.as_ref(), uid.as_str(), &config, None, cipher)
        .await
        .unwrap();
    uid
}

async fn grants_of_alice(backend: &Arc<dyn Backend>, cipher: &Cipher) -> BTreeMap<Uid, Permission> {
    let (alice, _etag) = access::get_user(backend.as_ref(), cipher, "alice").await.unwrap();
    alice.unwrap().repos
}

/// Whether a repo is still in the group, and what its other groups give there,
/// is unknown while a record is damaged. A grant made anyway could give access to
/// a repo that left, or lower the owner of a parent group to the team's tier.
#[tokio::test]
async fn a_scoped_grant_waits_for_the_records_that_decide_it() {
    for damaged in ["repo inside", "repo that left", "parent group", "user"] {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend(dir.path());
        let cipher = cipher();
        let alice = store_user(&backend, &cipher, "alice").await;
        let inside = store_repo(&backend, &cipher, "acme/sites/web").await;
        let left = store_repo(&backend, &cipher, "bob/web").await;
        store_legacy_group(&backend, &cipher, "acme", &[], Vec::new()).await;
        let readers = Team {
            name: "readers".to_string(),
            members: BTreeSet::from([alice.uid.clone()]),
            permission: Permission::Reporter,
            repos: Some(BTreeSet::from([inside.clone(), left.clone()])),
        };
        let sites = store_legacy_group(&backend, &cipher, "acme/sites", &[], vec![readers]).await;
        let granted = BTreeMap::from([(inside.clone(), Permission::Reporter)]);
        let (key, meanwhile) = match damaged {
            "repo inside" => (format!("repos/{inside}/.conf/config.json"), Some(BTreeMap::new())),
            "repo that left" => (format!("repos/{left}/.conf/config.json"), Some(granted.clone())),
            "parent group" => (".conf/groups/acme.json".to_string(), Some(BTreeMap::new())),
            _ => (".conf/users/alice.json".to_string(), None),
        };
        let good = replace(&backend, &key, b"damaged".to_vec()).await;

        let planned = migrations::plan(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap();
        if meanwhile.is_some() {
            assert_eq!(grants_of_alice(&backend, &cipher).await, BTreeMap::new(), "{damaged}");
        }
        let applied = migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap_or_else(|e| panic!("a damaged {damaged} stops the start: {e:#}"));

        assert!(applied.last().unwrap().1.incomplete > 0, "{damaged}");
        assert_eq!(planned[0].1, applied[0].1, "the dry run with a damaged {damaged}");
        assert_eq!(version(&backend, &cipher).await, 0, "{damaged}");
        let (group, _etag) = access::get_group(backend.as_ref(), &cipher, "acme/sites")
            .await
            .unwrap();
        assert_eq!(group.unwrap().legacy_teams, sites.legacy_teams, "{damaged}");
        if let Some(meanwhile) = meanwhile {
            assert_eq!(grants_of_alice(&backend, &cipher).await, meanwhile, "{damaged}");
        }

        replace(&backend, &key, good).await;
        migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap();
        assert_eq!(version(&backend, &cipher).await, migrations::PREVIOUS_RELEASE_REVISION);
        assert_eq!(grants_of_alice(&backend, &cipher).await, granted, "{damaged}");
    }
}

#[tokio::test]
async fn a_damaged_group_does_not_keep_the_others_of_its_members_from_migrating() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let alice = store_user(&backend, &cipher, "alice").await;
    let broken = store_legacy_group(&backend, &cipher, "broken", &[&alice], Vec::new()).await;
    access::index_user_group(backend.as_ref(), &cipher, &alice.uid, &broken.uid)
        .await
        .unwrap();
    store_legacy_group(&backend, &cipher, "acme", &[&alice], Vec::new()).await;
    let good = replace(&backend, ".conf/groups/broken.json", b"damaged".to_vec()).await;

    let applied = migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();

    assert_eq!(applied.last().unwrap().1.incomplete, 1);
    assert_eq!(version(&backend, &cipher).await, 0);
    let (acme, _etag) = access::get_group(backend.as_ref(), &cipher, "acme").await.unwrap();
    assert_eq!(acme.unwrap().members.get(&alice.uid), Some(&Permission::Owner));

    replace(&backend, ".conf/groups/broken.json", good).await;
    migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    assert_eq!(version(&backend, &cipher).await, migrations::PREVIOUS_RELEASE_REVISION);
    let groups = access::list_groups_for_user(backend.as_ref(), &cipher, &alice.uid)
        .await
        .unwrap();
    let names: Vec<_> = groups.iter().map(|group| group.name.as_str()).collect();
    assert_eq!(names, ["acme", "broken"]);
}

#[tokio::test]
async fn a_group_that_cannot_be_folded_keeps_its_access_and_its_migration_pending() {
    for fault in [Fault::Fails, Fault::FailsReadAgain] {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend(dir.path());
        let cipher = cipher();
        let alice = store_user(&backend, &cipher, "alice").await;
        let acme = store_legacy_group(&backend, &cipher, "acme", &[&alice], Vec::new()).await;
        store_legacy_group(&backend, &cipher, "other", &[&alice], Vec::new()).await;
        let stored = async |name: &str| {
            let (group, _etag) = access::get_group(backend.as_ref(), &cipher, name).await.unwrap();
            group.unwrap()
        };

        let faulty = FaultyOnce::over(&backend, ".conf/groups/acme", fault.clone());
        let applied = migrations::run_pending(&faulty, &cipher, migrations::Step::Rolling)
            .await
            .unwrap_or_else(|e| panic!("{fault:?} stops the start: {e:#}"));

        assert_eq!(applied.last().unwrap().1.incomplete, 1, "{fault:?}");
        assert_eq!(version(&backend, &cipher).await, 0, "{fault:?}");
        assert_eq!(stored("acme").await, acme, "{fault:?}");
        assert_eq!(acme.role_of(&alice.uid), Some(Permission::Owner));
        assert!(stored("other").await.legacy_owners.is_empty(), "{fault:?}");

        migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap();
        assert_eq!(version(&backend, &cipher).await, migrations::PREVIOUS_RELEASE_REVISION);
        let folded = stored("acme").await;
        assert!(folded.legacy_owners.is_empty(), "{fault:?}");
        assert_eq!(folded.members, BTreeMap::from([(alice.uid.clone(), Permission::Owner)]));
    }
}

/// A process of an older release still edits teams while the migration runs.
#[tokio::test]
async fn a_scoped_team_changed_after_the_listing_is_not_folded_without_its_grants() {
    for change in ["member", "repo", "team"] {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend(dir.path());
        let cipher = cipher();
        let alice = store_user(&backend, &cipher, "alice").await;
        let bob = store_user(&backend, &cipher, "bob").await;
        let web = store_repo(&backend, &cipher, "acme/web").await;
        let api = store_repo(&backend, &cipher, "acme/api").await;
        let team = |name: &str, member: &User, repo: &Uid| Team {
            name: name.to_string(),
            members: BTreeSet::from([member.uid.clone()]),
            permission: Permission::Developer,
            repos: Some(BTreeSet::from([repo.clone()])),
        };
        let listed = store_legacy_group(&backend, &cipher, "acme", &[], vec![team("web", &bob, &web)]).await;

        let mut changed = listed.clone();
        let (gains, on) = match change {
            "member" => {
                changed.legacy_teams[0].members.insert(alice.uid.clone());
                (&alice, &web)
            }
            "repo" => {
                changed.legacy_teams[0].repos.as_mut().unwrap().insert(api.clone());
                (&bob, &api)
            }
            _ => {
                changed.legacy_teams.push(team("api", &alice, &api));
                (&alice, &api)
            }
        };
        let key = ".conf/groups/acme.json";
        let (sealed, etag) = backend.get(key).await.unwrap();
        let _ = access::put_group(backend.as_ref(), &cipher, &changed, etag.as_deref())
            .await
            .unwrap();
        let sealed_change = replace(&backend, key, sealed).await;

        let raced = FaultyOnce::over(&backend, key, Fault::ChangesOnceRead(sealed_change));
        let applied = migrations::run_pending(&raced, &cipher, migrations::Step::Rolling)
            .await
            .unwrap();

        assert_eq!(applied.last().unwrap().1.incomplete, 1, "{change}");
        assert_eq!(version(&backend, &cipher).await, 0, "{change}");
        let (kept, _etag) = access::get_group(backend.as_ref(), &cipher, "acme").await.unwrap();
        assert_eq!(kept.unwrap(), changed, "{change}");

        migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap();
        assert_eq!(version(&backend, &cipher).await, migrations::PREVIOUS_RELEASE_REVISION);
        let (user, _etag) = access::get_user(backend.as_ref(), &cipher, &gains.username)
            .await
            .unwrap();
        assert_eq!(user.unwrap().repos.get(on), Some(&Permission::Developer), "{change}");
        let (folded, _etag) = access::get_group(backend.as_ref(), &cipher, "acme").await.unwrap();
        let folded = folded.unwrap();
        assert!(folded.legacy_teams.is_empty(), "{change}");
        assert!(
            folded.members.is_empty(),
            "{change}: a scoped team grants nothing group-wide"
        );
    }
}
