//! What a deleted account leaves under its name goes to nobody who takes the
//! name afterwards (#1418, CWE-269).

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::NewUser;
use gitquarry_core::auth::domain::{group, user};
use gitquarry_core::auth::entities::{Group, Permission, User};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::account;
use gitquarry_test_support::namespaces::{group_of, lose_group};
use gitquarry_wire::time::format_unix_secs;
use std::collections::BTreeMap;

async fn private_repo(ctx: &AppContext, name: &str, owner: Option<OwnerRef>) -> ResolvedRepo {
    repo::create(ctx, name, None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
}

async fn takes_name(ctx: &AppContext, username: &str) -> bool {
    let new_user = NewUser {
        username,
        email: None,
        pubkey: None,
        password_plain: None,
        is_admin: false,
        repos_field: "",
        locale: Locale::En,
    };
    let created = user::create(ctx, new_user, &mut Vec::new()).await.unwrap();
    created.is_some()
}

async fn takes_name_as_group(ctx: &AppContext, name: &str) -> bool {
    let created = group::create(ctx, name, None, Uid::new(), None, Locale::En).await;
    created.unwrap().is_some()
}

async fn permission(ctx: &AppContext, user: &User, repo: &str) -> Option<Permission> {
    access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, user, repo)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_name_is_not_taken_again_while_its_repos_are_there() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let ana = account(&ctx, "ana", None).await;
    let bob = account(&ctx, "bob", None).await;
    let own = || Some(OwnerRef::User(ana.uid.clone()));
    let kept = private_repo(&ctx, "ana/kept", own()).await;
    let trashed = private_repo(&ctx, "ana/trashed", own()).await;
    repo::delete(&ctx, &trashed, "ana/trashed").await.unwrap();
    user::delete(&ctx, "ana").await.unwrap();

    assert!(!takes_name(&ctx, "ana").await);
    assert!(!takes_name_as_group(&ctx, "ana").await);
    // Only the name with the repos is held back.
    assert!(takes_name(&ctx, "an").await);
    let to_bob = OwnerRef::User(bob.uid.clone());
    repo::rename(&ctx, &kept, "ana/kept", "bob/kept", to_bob, None, Locale::En)
        .await
        .unwrap();
    assert!(!takes_name(&ctx, "ana").await, "a soft-deleted repo can be restored");

    repo::purge(&ctx, &trashed, "ana/trashed").await.unwrap();
    assert!(takes_name(&ctx, "ana").await);
    assert_eq!(permission(&ctx, &bob, "bob/kept").await, Some(Permission::Owner));
}

#[tokio::test]
async fn a_name_a_deleted_group_left_repos_under_is_not_taken_again() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    assert!(takes_name_as_group(&ctx, "acme").await);
    private_repo(&ctx, "acme/proj", None).await;
    group::delete(&ctx, "acme", Locale::En).await.unwrap();

    assert!(!takes_name(&ctx, "acme").await);
    assert!(!takes_name_as_group(&ctx, "acme").await);
}

/// `repo` with what its config says of whose it is replaced.
async fn stored_as(ctx: &AppContext, repo: &ResolvedRepo, owner: Option<OwnerRef>, created_at: Option<u64>) {
    let (config, etag) = repo.remote.get_repo_config().await.unwrap();
    let config = RepoConfig {
        owner,
        created_at,
        ..config
    };
    let backend = ctx.backend();
    let stored = settings::put_repo_config(
        backend.as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    );
    assert_eq!(stored.await.unwrap(), Cas::Ok);
}

async fn owner(repo: &ResolvedRepo) -> Option<OwnerRef> {
    repo.remote.get_repo_config().await.unwrap().0.owner
}

/// An account or group that got the name before creating it was refused.
#[tokio::test]
async fn whoever_already_took_the_name_does_not_own_the_earlier_repos() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let ana = account(&ctx, "ana", None).await;
    private_repo(&ctx, "ana/old", Some(OwnerRef::User(ana.uid.clone()))).await;
    private_repo(&ctx, "ana/of-a-group", Some(OwnerRef::Group(Uid::new()))).await;
    let unowned = private_repo(&ctx, "ana/of-nobody", None).await;
    stored_as(&ctx, &unowned, None, None).await;
    assert_eq!(permission(&ctx, &ana, "ana/old").await, Some(Permission::Owner));

    let successor = User {
        uid: Uid::new(),
        ..ana.clone()
    };
    private_repo(&ctx, "ana/new", Some(OwnerRef::User(successor.uid.clone()))).await;
    for foreign in ["ana/old", "ana/of-a-group", "ana/of-nobody"] {
        assert_eq!(permission(&ctx, &successor, foreign).await, None, "{foreign}");
        let uid = ctx.resolve_repo(foreign).await.unwrap().unwrap().uid;
        let backend = ctx.backend();
        let held = access::holds_repo_grant(backend.as_ref(), &ctx.cipher, &successor, foreign, &uid).await;
        assert!(!held.unwrap(), "{foreign}");
    }
    assert_eq!(permission(&ctx, &successor, "ana/new").await, Some(Permission::Owner));
    assert_eq!(
        permission(&ctx, &successor, "ana/not-yet").await,
        Some(Permission::Owner)
    );

    let member = account(&ctx, "eve", None).await;
    let usurper = Group {
        uid: Uid::new(),
        name: "ana".to_string(),
        members: BTreeMap::from([(member.uid.clone(), Permission::Owner)]),
        ..Group::default()
    };
    let stored = access::put_group(ctx.backend().as_ref(), &ctx.cipher, &usurper, None).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
    assert_eq!(permission(&ctx, &member, "ana/old").await, None);
    assert_eq!(permission(&ctx, &member, "ana/of-nobody").await, None);
}

/// A repo with no owner on record is only of the account that is known to have
/// had the name when it was made (#1418, CWE-708).
#[tokio::test]
async fn a_repo_with_no_owner_is_not_of_a_later_account_of_its_namespace() {
    const MADE: u64 = 1_800_000_000;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let ana = account(&ctx, "ana", None).await;
    let repo = private_repo(&ctx, "ana/proj", None).await;
    let since = |secs| User {
        created_at: Some(format_unix_secs(secs)),
        ..ana.clone()
    };
    let unknown = User {
        created_at: None,
        ..ana.clone()
    };

    for no_owner in [None, Some(OwnerRef::User(Uid::default()))] {
        stored_as(&ctx, &repo, no_owner.clone(), Some(MADE)).await;
        let held = permission(&ctx, &since(MADE - 1), "ana/proj").await;
        assert_eq!(held, Some(Permission::Owner));
        for later in [since(MADE), since(MADE + 1), unknown.clone()] {
            assert_eq!(
                permission(&ctx, &later, "ana/proj").await,
                None,
                "{:?}",
                later.created_at
            );
        }

        // From before repos said when they were made.
        stored_as(&ctx, &repo, no_owner, None).await;
        for anyone in [since(MADE - 1), unknown.clone()] {
            assert_eq!(permission(&ctx, &anyone, "ana/proj").await, None);
        }
    }

    // What was given to somebody by uid stays theirs.
    let mut granted = unknown;
    granted.repos.insert(repo.uid.clone(), Permission::Maintainer);
    assert_eq!(
        permission(&ctx, &granted, "ana/proj").await,
        Some(Permission::Maintainer)
    );
}

#[tokio::test]
async fn a_repo_made_with_no_owner_gets_whoever_has_its_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let ana = account(&ctx, "ana", None).await;
    let made = private_repo(&ctx, "ana/proj", None).await;
    assert_eq!(owner(&made).await, Some(OwnerRef::User(ana.uid)));
    let of_nobody = private_repo(&ctx, "ghost/proj", None).await;
    assert_eq!(owner(&of_nobody).await, None);
}

/// A group is known by its uid, its subgroups and its repos included.
#[tokio::test]
async fn a_group_that_took_the_name_of_another_does_not_get_what_was_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let boss = account(&ctx, "boss", None).await;
    let lead = account(&ctx, "lead", None).await;
    let eve = account(&ctx, "eve", None).await;
    let acme = group_of(&ctx, &boss.uid, "acme", None).await;
    group_of(&ctx, &lead.uid, "team", Some(&acme)).await;
    private_repo(&ctx, "acme/web", None).await;
    private_repo(&ctx, "acme/team/api", None).await;
    let unowned = private_repo(&ctx, "acme/unowned", None).await;
    stored_as(&ctx, &unowned, None, None).await;
    assert_eq!(permission(&ctx, &boss, "acme/team/api").await, Some(Permission::Owner));
    assert_eq!(permission(&ctx, &boss, "acme/unowned").await, None);

    lose_group(&ctx, "acme").await;
    let usurper = Group {
        uid: Uid::new(),
        members: BTreeMap::from([(eve.uid.clone(), Permission::Owner)]),
        ..acme
    };
    let stored = access::put_group(ctx.backend().as_ref(), &ctx.cipher, &usurper, None).await;
    assert_eq!(stored.unwrap(), Cas::Ok);

    for left in ["acme/web", "acme/team/api", "acme/unowned"] {
        assert_eq!(permission(&ctx, &eve, left).await, None, "{left}");
    }
    assert_eq!(permission(&ctx, &eve, "acme/new").await, Some(Permission::Owner));
    assert_eq!(permission(&ctx, &lead, "acme/team/api").await, Some(Permission::Owner));
    let backend = ctx.backend();
    for (who, runs) in [("eve", false), ("lead", true)] {
        let managed = access::can_manage_group_for(backend.as_ref(), &ctx.cipher, who, "acme/team").await;
        assert_eq!(managed.unwrap(), runs, "{who}");
    }
}

/// Its owners reached them through it, and nobody else could tell that they may.
#[tokio::test]
async fn the_repos_of_a_deleted_subgroup_go_to_the_group_it_was_in() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let boss = account(&ctx, "boss", None).await;
    let lead = account(&ctx, "lead", None).await;
    let acme = group_of(&ctx, &boss.uid, "acme", None).await;
    let team = group_of(&ctx, &lead.uid, "team", Some(&acme)).await;
    let api = private_repo(&ctx, "acme/team/api", None).await;

    group::delete(&ctx, "acme/team", Locale::En).await.unwrap();

    assert_eq!(owner(&api).await, Some(OwnerRef::Group(acme.uid.clone())));
    let backend = ctx.backend();
    for (group, repos) in [(&acme, vec![api.uid.clone()]), (&team, Vec::new())] {
        let of_group = OwnerRef::Group(group.uid.clone());
        let listed = settings::list_owned_repo_uids(backend.as_ref(), &of_group).await;
        assert_eq!(listed.unwrap(), repos);
    }
    assert_eq!(permission(&ctx, &boss, "acme/team/api").await, Some(Permission::Owner));
    assert_eq!(permission(&ctx, &lead, "acme/team/api").await, None);

    group_of(&ctx, &lead.uid, "team", Some(&acme)).await;
    assert_eq!(permission(&ctx, &lead, "acme/team/api").await, None);
    assert_eq!(permission(&ctx, &boss, "acme/team/api").await, Some(Permission::Owner));
}

/// `fsck --apply` gives such a repo back to whoever has the namespace of the only
/// name it holds.
#[tokio::test]
async fn a_name_is_not_taken_again_while_a_repo_may_go_back_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let ana = account(&ctx, "ana", None).await;
    let bob = account(&ctx, "bob", None).await;
    let stranded = private_repo(&ctx, "ana/proj", Some(OwnerRef::User(ana.uid))).await;
    private_repo(&ctx, "bob/proj", Some(OwnerRef::User(bob.uid))).await;
    let (mut config, etag) = stranded.remote.get_repo_config().await.unwrap();
    config.full_name = "bob/proj".to_string();
    let backend = ctx.backend();
    let uid = stranded.uid.as_str();
    let stored = settings::put_repo_config(backend.as_ref(), uid, &config, etag.as_deref(), &ctx.cipher);
    assert_eq!(stored.await.unwrap(), Cas::Ok);
    user::delete(&ctx, "ana").await.unwrap();

    assert!(!takes_name(&ctx, "ana").await);
}
