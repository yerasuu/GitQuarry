use gitquarry_core::auth::access::*;
use gitquarry_core::auth::entities::{Group, GroupIndexes, Permission, Team, User};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::settings::{claim_repo_name_self_healing, put_repo_config};
use gitquarry_core::storage::uid::Uid;
use std::sync::Arc;

/// `repos` labels double as deterministic test uids via `Uid`'s
/// `From<String>` — [`Bucket::permission`] claims each repo label under that
/// same uid, so the grant stored here matches the repo it resolves to.
fn user_with_repos(username: &str, repos: &[(&str, Permission)]) -> User {
    User {
        uid: Uid::new(),
        username: username.to_string(),
        email: None,
        pubkeys: Vec::new(),
        gpg_keys: Vec::new(),
        repos: repos.iter().map(|(r, p)| (Uid::from(r.to_string()), *p)).collect(),
        default_permission: None,
        password_hash: None,
        is_admin: false,
        session_epoch: 0,
        is_federation_moderator: false,
        starred: Default::default(),
        watched: Default::default(),
        text_size_default: String::new(),
        theme_default: String::new(),
        density_default: String::new(),
        favorites_public: false,
        totp_secret: None,
        totp_enabled: false,
        totp_recovery_codes: Default::default(),
        totp_last_step: 0,
        locale_default: String::new(),
        storage_quota_bytes: None,
        avatar_content_type: None,
        avatar_object: None,
        secondary_emails: Default::default(),
        saved_filters: Default::default(),
        created_at: None,
        vouched_since: None,
    }
}

fn ruid(label: &str) -> Uid {
    Uid::from(label.to_string())
}

/// `members` below takes `&User`, not raw name strings, since
/// `Group::members`/`Team::members` are uid-keyed — a test needs an actual
/// `User` in hand to reference its uid. `repos` labels double as
/// deterministic test uids via [`ruid`], same as `user_with_repos` — pass
/// full repo-path labels (`"acme/web"`), not group-local ones: `Team::repos`
/// holds full repo uids, not names relative to the group's own namespace.
fn team(name: &str, members: &[&User], permission: Permission, repos: Option<&[&str]>) -> Team {
    Team {
        name: name.to_string(),
        members: members.iter().map(|u| u.uid.clone()).collect(),
        permission,
        repos: repos.map(|rs| rs.iter().map(|r| ruid(r)).collect()),
    }
}

fn group(name: &str, members: &[(&User, Permission)]) -> Group {
    Group {
        uid: Uid::new(),
        name: name.to_string(),
        description: None,
        members: members.iter().map(|(u, p)| (u.uid.clone(), *p)).collect(),
        parent: None,
        storage_quota_bytes: None,
        legacy_owners: Default::default(),
        legacy_teams: Vec::new(),
    }
}

/// A group whose stored record still predates `Group::members` — what a
/// bucket looks like before the `group-members` data migration runs. Every test using
/// this is asserting that the upgrade doesn't silently revoke access.
fn legacy_group(name: &str, owners: &[&User], teams: Vec<Team>) -> Group {
    Group {
        uid: Uid::new(),
        name: name.to_string(),
        description: None,
        members: Default::default(),
        parent: None,
        storage_quota_bytes: None,
        legacy_owners: owners.iter().map(|u| u.uid.clone()).collect(),
        legacy_teams: teams,
    }
}

/// A real local bucket: `effective_permission_for_user` resolves the repo's
/// uid through the repo-name index and the group chain through stored
/// `Group` records, so both have to exist for the decision to see them.
struct Bucket {
    _dir: tempfile::TempDir,
    backend: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
}

impl Bucket {
    async fn with_groups(groups: &[Group]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let backend = gitquarry_test_support::backend(dir.path());
        let cipher = gitquarry_test_support::cipher();
        for group in groups {
            let _ = put_group(&*backend, &cipher, group, None).await.unwrap();
            let _ = group.claim_uid(&*backend, &cipher).await;
        }
        Self {
            _dir: dir,
            backend,
            cipher,
        }
    }

    /// Stores `repo` under [`ruid`]`(repo)` first, of the group its namespace names
    /// or else of `user`, so explicit grants and scoped legacy teams keyed by
    /// that uid apply to it.
    async fn permission(&self, user: &User, repo: &str) -> Option<Permission> {
        claim_repo_name_self_healing(&*self.backend, &self.cipher, repo, &ruid(repo), |_| async { Ok(true) })
            .await
            .unwrap();
        let (namespace, _) = repo.rsplit_once('/').unwrap();
        let (group, _) = get_group(&*self.backend, &self.cipher, namespace).await.unwrap();
        let owner = group.map_or_else(|| OwnerRef::User(user.uid.clone()), |group| OwnerRef::Group(group.uid));
        let config = RepoConfig {
            uid: ruid(repo),
            full_name: repo.to_string(),
            owner: Some(owner),
            ..RepoConfig::default()
        };
        let _ = put_repo_config(&*self.backend, &ruid(repo).to_string(), &config, None, &self.cipher)
            .await
            .unwrap();
        effective_permission_for_user(&*self.backend, &self.cipher, user, repo)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn effective_permission_prefers_explicit_repo_grant_over_group() {
    let alice = user_with_repos("alice", &[("acme/proj", Permission::Developer)]);
    let bucket = Bucket::with_groups(&[group("acme", &[(&alice, Permission::Reporter)])]).await;
    assert_eq!(
        bucket.permission(&alice, "acme/proj").await,
        Some(Permission::Developer)
    );
}

#[tokio::test]
async fn effective_permission_own_namespace_gets_implicit_owner() {
    // No explicit grant, no group named "alice" — just a personal repo
    // under alice's own username, same as `/_new` creates by default.
    let alice = user_with_repos("alice", &[]);
    let bob = user_with_repos("bob", &[]);
    let bucket = Bucket::with_groups(&[]).await;
    assert_eq!(bucket.permission(&alice, "alice/proj").await, Some(Permission::Owner));
    // Someone else's personal namespace grants nothing.
    assert_eq!(bucket.permission(&bob, "alice/proj").await, None);
}

/// The whole point of the direct-membership model: one entry on the group,
/// no per-repo grant, and it covers every repo in the group.
#[tokio::test]
async fn effective_permission_applies_a_group_role_to_every_repo_in_the_group() {
    let alice = user_with_repos("alice", &[]);
    let bucket = Bucket::with_groups(&[group("acme", &[(&alice, Permission::Developer)])]).await;
    assert_eq!(bucket.permission(&alice, "acme/web").await, Some(Permission::Developer));
    assert_eq!(bucket.permission(&alice, "acme/api").await, Some(Permission::Developer));
}

#[tokio::test]
async fn effective_permission_grants_nothing_to_a_non_member() {
    let alice = user_with_repos("alice", &[]);
    let bob = user_with_repos("bob", &[]);
    let bucket = Bucket::with_groups(&[group("acme", &[(&alice, Permission::Developer)])]).await;
    assert_eq!(bucket.permission(&bob, "acme/proj").await, None);
}

/// A repo that was never created still resolves: namespace and group grants
/// don't depend on the repo existing (that's the "can I push to create this"
/// answer), while explicit grants keyed by a repo uid can't match anything.
#[tokio::test]
async fn effective_permission_resolves_a_repo_that_does_not_exist_yet() {
    let alice = user_with_repos("alice", &[("acme/ghost", Permission::Maintainer)]);
    let bucket = Bucket::with_groups(&[group("acme", &[(&alice, Permission::Reporter)])]).await;
    let unclaimed = |repo| effective_permission_for_user(&*bucket.backend, &bucket.cipher, &alice, repo);
    assert_eq!(unclaimed("acme/ghost").await.unwrap(), Some(Permission::Reporter));
    assert_eq!(unclaimed("alice/ghost").await.unwrap(), Some(Permission::Owner));
}

/// Regression: a bucket upgraded before the `group-members` data migration runs still
/// has its membership in `owners`/`teams`, and those must keep granting —
/// reading only `members` there would revoke everyone at once.
#[tokio::test]
async fn effective_permission_still_honors_a_legacy_owner() {
    let alice = user_with_repos("alice", &[]);
    let bucket = Bucket::with_groups(&[legacy_group("acme", &[&alice], vec![])]).await;
    assert_eq!(bucket.permission(&alice, "acme/proj").await, Some(Permission::Owner));
}

#[tokio::test]
async fn effective_permission_still_honors_an_unscoped_legacy_team() {
    let alice = user_with_repos("alice", &[]);
    let acme = legacy_group(
        "acme",
        &[],
        vec![team("everyone", &[&alice], Permission::Developer, None)],
    );
    let bucket = Bucket::with_groups(&[acme]).await;
    assert_eq!(
        bucket.permission(&alice, "acme/proj").await,
        Some(Permission::Developer)
    );
}

/// A legacy team scoped to a subset of the group's repos must not read as a
/// group-wide role — folding it into one would silently escalate its members
/// on every other repo in the group.
#[tokio::test]
async fn effective_permission_keeps_a_scoped_legacy_team_scoped() {
    let alice = user_with_repos("alice", &[]);
    let acme = legacy_group(
        "acme",
        &[],
        vec![team("frontend", &[&alice], Permission::Developer, Some(&["acme/web"]))],
    );
    let bucket = Bucket::with_groups(&[acme]).await;
    assert_eq!(bucket.permission(&alice, "acme/web").await, Some(Permission::Developer));
    assert_eq!(bucket.permission(&alice, "acme/backend").await, None);
}

#[tokio::test]
async fn effective_permission_picks_the_highest_of_the_role_and_the_legacy_grants() {
    let alice = user_with_repos("alice", &[]);
    let mut acme = group("acme", &[(&alice, Permission::Reporter)]);
    acme.legacy_teams = vec![team("writers", &[&alice], Permission::Developer, Some(&["acme/proj"]))];
    let bucket = Bucket::with_groups(&[acme]).await;
    assert_eq!(
        bucket.permission(&alice, "acme/proj").await,
        Some(Permission::Developer)
    );
    // Outside the scoped team's repo list, the group-wide role is all
    // that's left.
    assert_eq!(
        bucket.permission(&alice, "acme/other").await,
        Some(Permission::Reporter)
    );
}

/// A repo inside a subgroup: membership in the outer group carries down, so
/// `acme`'s developers can push `acme/team/web` without being listed on the
/// subgroup at all — that inheritance is the whole reason subgroups exist.
#[tokio::test]
async fn effective_permission_inherits_a_role_from_an_ancestor_group() {
    let alice = user_with_repos("alice", &[]);
    let acme = group("acme", &[(&alice, Permission::Developer)]);
    let team = Group {
        parent: Some(acme.uid.clone()),
        ..group("acme/team", &[])
    };
    let bucket = Bucket::with_groups(&[acme, team]).await;
    assert_eq!(
        bucket.permission(&alice, "acme/team/web").await,
        Some(Permission::Developer)
    );
}

/// The innermost group wins when it grants more — a subgroup can raise a
/// member above what they hold in the parent, never lower it (the chain is
/// a `.max()`, same as every other grant source here).
#[tokio::test]
async fn effective_permission_takes_the_highest_tier_in_the_chain() {
    let alice = user_with_repos("alice", &[]);
    let acme = group("acme", &[(&alice, Permission::Reporter)]);
    let team = Group {
        parent: Some(acme.uid.clone()),
        ..group("acme/team", &[(&alice, Permission::Maintainer)])
    };
    let bucket = Bucket::with_groups(&[acme, team]).await;
    assert_eq!(
        bucket.permission(&alice, "acme/team/web").await,
        Some(Permission::Maintainer)
    );
}

/// Regression: a repo's namespace is everything before its *last* `/`. Split
/// on the first one instead and `acme/team/web` resolves against a namespace
/// of `acme`, which for a personal path (`alice/team/web`) would hand out
/// implicit `Owner` to whoever happens to be named `alice`.
#[tokio::test]
async fn effective_permission_reads_the_namespace_up_to_the_last_slash() {
    let alice = user_with_repos("alice", &[]);
    let bucket = Bucket::with_groups(&[]).await;
    assert_eq!(bucket.permission(&alice, "alice/proj").await, Some(Permission::Owner));
    assert_eq!(bucket.permission(&alice, "alice/team/proj").await, None);
}

#[tokio::test]
async fn effective_permission_falls_back_to_default_permission_when_no_group_matches() {
    let mut alice = user_with_repos("alice", &[]);
    alice.default_permission = Some(Permission::Reporter);
    let bucket = Bucket::with_groups(&[]).await;
    assert_eq!(
        bucket.permission(&alice, "someone/proj").await,
        Some(Permission::Reporter)
    );
}

/// `Owner` in `members` is the only tier that runs the group — a
/// `Maintainer` manages each repo's settings but never the membership that
/// hands out those repos.
#[test]
fn can_manage_group_allows_admin_and_owner_members_only() {
    let mut root = user_with_repos("root", &[]);
    root.is_admin = true;
    let alice = user_with_repos("alice", &[]);
    let mia = user_with_repos("mia", &[]);
    let bob = user_with_repos("bob", &[]);
    let acme = group("acme", &[(&alice, Permission::Owner), (&mia, Permission::Maintainer)]);
    assert!(can_manage_group(Some(&root), std::slice::from_ref(&acme))); // global admin
    assert!(can_manage_group(Some(&alice), std::slice::from_ref(&acme))); // owner member
    assert!(!can_manage_group(Some(&mia), std::slice::from_ref(&acme))); // maintainer member
    assert!(!can_manage_group(Some(&bob), std::slice::from_ref(&acme))); // not a member
}

/// An `Owner` of the parent runs its subgroups too — otherwise a subgroup
/// could lock the group that contains it out of itself.
#[test]
fn can_manage_group_allows_an_owner_of_an_ancestor() {
    let alice = user_with_repos("alice", &[]);
    let acme = group("acme", &[(&alice, Permission::Owner)]);
    let team = group("acme/team", &[]);
    assert!(can_manage_group(Some(&alice), &[acme, team]));
}

#[test]
fn can_manage_group_still_honors_a_legacy_owner() {
    let alice = user_with_repos("alice", &[]);
    let acme = legacy_group("acme", &[&alice], vec![]);
    assert!(can_manage_group(Some(&alice), std::slice::from_ref(&acme)));
}

/// `effective_members` is what the group page renders and what
/// the `group-members` data migration writes back: the union, at the highest tier each
/// user reaches, minus anyone whose only grant is a scoped legacy team
/// (they hold no group-wide tier at all).
#[test]
fn effective_members_folds_the_legacy_fields_at_the_highest_tier() {
    let alice = user_with_repos("alice", &[]);
    let mia = user_with_repos("mia", &[]);
    let scoped_only = user_with_repos("scoped", &[]);
    let mut acme = group("acme", &[(&alice, Permission::Reporter)]);
    acme.legacy_owners = std::collections::BTreeSet::from([mia.uid.clone()]);
    acme.legacy_teams = vec![
        team("everyone", &[&alice], Permission::Developer, None),
        team("frontend", &[&scoped_only], Permission::Maintainer, Some(&["acme/web"])),
    ];
    let members = acme.effective_members();
    assert_eq!(members.get(&alice.uid), Some(&Permission::Developer));
    assert_eq!(members.get(&mia.uid), Some(&Permission::Owner));
    assert_eq!(members.get(&scoped_only.uid), None);
}

#[test]
fn permission_tiers_order_low_to_high() {
    assert!(Permission::Guest < Permission::Reporter);
    assert!(Permission::Reporter < Permission::Developer);
    assert!(Permission::Developer < Permission::Maintainer);
    assert!(Permission::Maintainer < Permission::Owner);
}

/// Live `.conf/users/*.json`/`.conf/groups/*.json` data predates this
/// ladder and still stores the old `Permission::{Read,Write}` names —
/// the `#[serde(alias = ...)]` on `Reporter`/`Developer` must keep those
/// deserializing to the equivalent new tier, not just accept the new
/// tier names going forward.
#[test]
fn old_read_write_json_strings_still_deserialize() {
    assert_eq!(
        serde_json::from_str::<Permission>("\"read\"").unwrap(),
        Permission::Reporter
    );
    assert_eq!(
        serde_json::from_str::<Permission>("\"write\"").unwrap(),
        Permission::Developer
    );
    assert_eq!(
        serde_json::from_str::<Permission>("\"reporter\"").unwrap(),
        Permission::Reporter
    );
    assert_eq!(
        serde_json::from_str::<Permission>("\"owner\"").unwrap(),
        Permission::Owner
    );
}

#[test]
fn can_manage_repo_settings_needs_maintainer_or_admin() {
    assert!(can_manage_repo_settings(Some(Permission::Maintainer), false));
    assert!(can_manage_repo_settings(Some(Permission::Owner), false));
    assert!(!can_manage_repo_settings(Some(Permission::Developer), false));
    assert!(!can_manage_repo_settings(None, false));
    assert!(can_manage_repo_settings(None, true)); // global admin, no repo grant at all
}

#[test]
fn can_manage_repo_members_needs_owner_or_admin() {
    assert!(can_manage_repo_members(Some(Permission::Owner), false));
    assert!(!can_manage_repo_members(Some(Permission::Maintainer), false)); // settings power, not membership
    assert!(!can_manage_repo_members(None, false));
    assert!(can_manage_repo_members(None, true));
}
