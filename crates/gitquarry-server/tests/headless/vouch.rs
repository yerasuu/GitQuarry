//! `gitquarry user vouch`: an operator's word for an account from before 0.9.0,
//! within what the bucket shows of who had its name (CWE-708).

use crate::instance::Instance;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::storage::audit::{self, AuditEntry};
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, settings};
use gitquarry_test_support::{account, namespaces::owned_repo};
use s3db::Collection;
use serde::Serialize;

/// 2025-03-01T10:00:00Z.
const CREATED: u64 = 1_740_823_200;
const CREATED_AT: &str = "2025-03-01T10:00:00Z";
const DAY: u64 = 86_400;

/// An instance with the undated accounts `names`.
async fn with_undated(dir: &std::path::Path, names: &[&str]) -> Instance {
    let instance = Instance::new(dir, "");
    instance.ok(&["init"], "");
    let ctx = instance.ctx().await;
    for name in names {
        let user = account(&ctx, name, None).await;
        store(&ctx, |user| user.created_at = None, &user).await;
    }
    instance
}

async fn store(ctx: &AppContext, change: impl FnOnce(&mut User), user: &User) {
    let backend = ctx.backend();
    let (read, etag) = access::get_user(backend.as_ref(), &ctx.cipher, &user.username)
        .await
        .unwrap();
    let mut read = read.unwrap();
    change(&mut read);
    let stored = access::put_user(backend.as_ref(), &ctx.cipher, &read, etag.as_deref()).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

async fn user(instance: &Instance, name: &str) -> User {
    let ctx = instance.ctx().await;
    let read = access::get_user(ctx.backend().as_ref(), &ctx.cipher, name).await;
    read.unwrap().0.unwrap()
}

/// Puts `entry` in the audit trail as recorded in March 2025 at `at`.
async fn recorded(instance: &Instance, at: u64, entry: &impl Serialize) {
    let ctx = instance.ctx().await;
    let month = Collection::new_owned(".conf/audit/2025-03".to_string()).without_history();
    let name = format!("{:020}-{:08x}", at * 1000, 7);
    let stored = month.put(ctx.backend().as_ref(), &ctx.cipher, &name, entry, None).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

fn entry(at: u64, action: &str, target: &str) -> AuditEntry {
    AuditEntry {
        at: audit::format_unix_secs(at),
        actor: "root".to_string(),
        action: action.to_string(),
        target: target.to_string(),
        detail: None,
    }
}

async fn said(instance: &Instance, at: u64, action: &str, target: &str) {
    recorded(instance, at, &entry(at, action, target)).await;
}

/// What is audited of vouching, oldest first.
async fn audited(instance: &Instance) -> Vec<(String, String, String)> {
    let ctx = instance.ctx().await;
    let mut entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    entries.reverse();
    entries
        .into_iter()
        .filter(|entry| entry.action.contains("vouch"))
        .map(|entry| (entry.action, entry.target, entry.detail.unwrap()))
        .collect()
}

/// The config of a new repo `name` with its owner and date replaced.
async fn repo(instance: &Instance, name: &str, owner: Option<OwnerRef>, created_at: Option<u64>) {
    let ctx = instance.ctx().await;
    let repo = owned_repo(&ctx, name).await;
    let (config, etag) = repo.remote.get_repo_config().await.unwrap();
    let config = RepoConfig {
        owner,
        created_at,
        ..config
    };
    let backend = ctx.backend();
    let uid = repo.uid.as_str();
    let stored = settings::put_repo_config(backend.as_ref(), uid, &config, etag.as_deref(), &ctx.cipher).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

#[tokio::test]
async fn an_account_is_vouched_for_since_its_recorded_creation_and_that_is_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_undated(dir.path(), &["bob"]).await;
    said(&instance, CREATED, "user.add_user", "bob").await;
    repo(&instance, "bob/later", None, Some(CREATED + DAY)).await;
    repo(&instance, "bob/before", None, Some(CREATED - DAY)).await;
    let holds = async |name| {
        let ctx = instance.ctx().await;
        let bob = user(&instance, "bob").await;
        let held = access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, &bob, name).await;
        held.unwrap()
    };

    let plan = instance.ok(&["user", "vouch", "bob"], "");
    assert!(plan.contains(&format!("vouched-since\t{CREATED_AT}\n")), "{plan}");
    assert!(
        plan.contains("gains-repo\tbob/later\n") && !plan.contains("bob/before"),
        "{plan}"
    );
    assert_eq!(user(&instance, "bob").await.vouched_since, None);
    assert_eq!(holds("bob/later").await, None);
    assert_eq!(audited(&instance).await, []);

    instance.ok(&["user", "vouch", "bob", "--apply"], "");
    let bob = user(&instance, "bob").await;
    assert_eq!(bob.vouched_since.as_deref(), Some(CREATED_AT));
    assert_eq!(bob.created_at, None);
    assert_eq!(holds("bob/later").await, Some(Permission::Owner));
    assert_eq!(holds("bob/before").await, None);
    let show = instance.ok(&["user", "show", "bob"], "");
    assert!(
        show.contains(&format!("created\tunknown\nvouched-since\t{CREATED_AT}\n")),
        "{show}"
    );
    let error = instance.refused(&["user", "vouch", "bob", "--since", "2025-04-01", "--apply"], "");
    assert!(error.contains("already vouched for"), "{error}");

    instance.ok(&["user", "unvouch", "bob"], "");
    assert_eq!(holds("bob/later").await, Some(Permission::Owner));
    instance.ok(&["user", "unvouch", "bob", "--apply"], "");
    assert_eq!(user(&instance, "bob").await.vouched_since, None);
    assert_eq!(holds("bob/later").await, None);
    let error = instance.refused(&["user", "unvouch", "bob", "--apply"], "");
    assert!(error.contains("nobody vouched for 'bob'"), "{error}");
    let uid = &bob.uid;
    let entry = |action: &str, detail: String| (action.to_string(), "bob".to_string(), detail);
    assert_eq!(
        audited(&instance).await,
        [
            entry("user.vouch", format!("since={CREATED_AT} by=audit-trail uid={uid}")),
            entry("user.unvouch", format!("since={CREATED_AT} uid={uid}")),
        ]
    );
}

#[tokio::test]
async fn a_date_from_when_the_name_was_somebody_elses_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let names = ["deleted", "group", "maybe", "recorded", "undated", "left", "unknown"];
    let instance = with_undated(dir.path(), &names).await;
    said(&instance, CREATED - DAY, "user.add_user", "deleted").await;
    said(&instance, CREATED, "user.delete_user", " deleted").await;
    said(&instance, CREATED + 1, "group.delete_group", "group").await;
    said(&instance, CREATED + 2, "user.unconfirmed", "maybe").await;
    said(&instance, CREATED + 3, "user.add_user", "recorded").await;
    let other = || Some(OwnerRef::User(Uid::new()));
    repo(&instance, "left/theirs", other(), Some(CREATED)).await;
    repo(&instance, "undated/theirs", other(), None).await;

    for (name, why) in [
        ("deleted", "an account of this name was deleted"),
        ("group", "a group had this name"),
        ("maybe", "may have been created"),
        ("recorded", "an account of this name was created"),
        ("left", "left/theirs was made then"),
    ] {
        for since in ["2025-02-28", "2025-03-01T09:59:59Z"] {
            let error = instance.refused(&["user", "vouch", name, "--since", since, "--apply"], "");
            assert!(
                error.contains("may have been somebody else's until 2025-03-01T10:00:0"),
                "{error}"
            );
            assert!(error.contains(why), "{error}");
        }
        assert_eq!(user(&instance, name).await.vouched_since, None, "{name}");
    }
    for name in ["deleted", "group", "maybe", "left", "undated", "unknown"] {
        let error = instance.refused(&["user", "vouch", name, "--apply"], "");
        assert!(error.contains("doesn't tell when"), "{name}: {error}");
        // The whole day, to its last second.
        instance.ok(&["user", "vouch", name, "--since", "2025-03-01", "--apply"], "");
        let vouched = user(&instance, name).await.vouched_since;
        assert_eq!(vouched.as_deref(), Some("2025-03-01T23:59:59Z"), "{name}");
    }
    let out = instance.run(&["user", "vouch", "recorded"], "");
    let notes = String::from_utf8(out.stderr).unwrap();
    assert!(!notes.contains("is for you to know"), "{notes}");
    let out = instance.run(&["user", "vouch", "recorded", "--since", "2025-03-02"], "");
    assert!(out.status.success());
}

#[tokio::test]
async fn a_damaged_entry_of_the_trail_is_held_against_every_name() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_undated(dir.path(), &["bob"]).await;
    said(&instance, CREATED, "user.add_user", "bob").await;
    recorded(&instance, CREATED + DAY, &"not an entry").await;

    let error = instance.refused(&["user", "vouch", "bob", "--apply"], "");
    assert!(error.contains("can't be read"), "{error}");
    let error = instance.refused(&["user", "vouch", "bob", "--since", "2025-03-01", "--apply"], "");
    assert!(error.contains("until 2025-03-02T10:00:00Z"), "{error}");
    instance.ok(&["user", "vouch", "bob", "--since", "2025-03-02", "--apply"], "");
}

#[tokio::test]
async fn a_recorded_creation_is_never_changed_and_a_date_has_to_be_one() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_undated(dir.path(), &["bob"]).await;
    let eve = account(&instance.ctx().await, "eve", None).await;
    let error = instance.refused(&["user", "vouch", "eve", "--since", "2025-03-01", "--apply"], "");
    assert!(error.contains("never changed"), "{error}");
    let after = user(&instance, "eve").await;
    assert_eq!((after.created_at, after.vouched_since), (eve.created_at, None));

    for since in [
        "2025-02-30",
        "2025-3-1",
        "yesterday",
        "",
        "2025-03-01T10:00:00",
        "2025-03-01T10:00:00+02:00",
        "1969-12-31",
    ] {
        let error = instance.refused(&["user", "vouch", "bob", "--since", since, "--apply"], "");
        assert!(error.contains("--since takes a date"), "{since}: {error}");
    }
    let error = instance.refused(&["user", "vouch", "bob", "--since", "2999-01-01", "--apply"], "");
    assert!(error.contains("yet to come"), "{error}");
    let error = instance.refused(&["user", "vouch", "nobody", "--since", "2025-03-01"], "");
    assert!(error.contains("no account is called 'nobody'"), "{error}");
    assert_eq!(user(&instance, "bob").await.vouched_since, None);
}

#[tokio::test]
async fn all_the_accounts_with_a_recorded_creation_are_listed_and_then_vouched_for() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_undated(dir.path(), &["ann", "bob", "cat"]).await;
    account(&instance.ctx().await, "dated", None).await;
    said(&instance, CREATED, "user.add_user", "ann").await;
    said(&instance, CREATED + 1, "user.delete_user", "bob").await;
    let digest_of = |list: &str| {
        let line = list.lines().find_map(|line| line.strip_prefix("plan-digest\t"));
        line.unwrap().to_string()
    };

    let list = instance.ok(&["user", "vouch", "--all"], "");
    assert!(list.contains(&format!("\nann\t{CREATED_AT}\t")), "{list}");
    assert!(
        list.contains("\nbob\t-\tneeds --since, not before 2025-03-01T10:00:01Z"),
        "{list}"
    );
    assert!(list.contains("\ncat\t-\tneeds --since\n"), "{list}");
    assert!(!list.contains("dated\t"), "{list}");
    let reviewed = digest_of(&list);
    instance.refused(&["user", "vouch", "--all", "--apply"], "");
    assert_eq!(user(&instance, "ann").await.vouched_since, None);

    said(&instance, CREATED + 2, "user.add_user", "cat").await;
    let apply = |digest: &str| ["user", "vouch", "--all", "--apply", "--plan-digest", digest].map(str::to_string);
    let stale = apply(&reviewed);
    let error = instance.refused(&stale.each_ref().map(String::as_str), "");
    assert!(error.contains("nothing was written"), "{error}");
    assert_eq!(user(&instance, "ann").await.vouched_since, None);

    let current = apply(&digest_of(&instance.ok(&["user", "vouch", "--all"], "")));
    instance.ok(&current.each_ref().map(String::as_str), "");
    for (name, since) in [
        ("ann", Some(CREATED_AT)),
        ("bob", None),
        ("cat", Some("2025-03-01T10:00:02Z")),
        ("dated", None),
    ] {
        assert_eq!(user(&instance, name).await.vouched_since.as_deref(), since, "{name}");
    }
    assert_eq!(audited(&instance).await.len(), 2);
}
