//! `domain::repo::transfer_target` and `domain::repo::can_move_out_of`:
//! where an actor may move a repo to, and out of.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::domain::repo::{self, can_move_out_of, transfer_target};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::namespaces::owned_repo;

async fn user(ctx: &AppContext, name: &str, is_admin: bool) -> User {
    gitquarry_test_support::user(ctx, name, is_admin).await;
    access::get_user(ctx.backend().as_ref(), &ctx.cipher, name)
        .await
        .unwrap()
        .0
        .unwrap()
}

async fn group_owned_by(ctx: &AppContext, name: &str, owner: &User) -> OwnerRef {
    let _ = group::create(ctx, name, None, owner.uid.clone(), None, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let group = access::get_group(ctx.backend().as_ref(), &ctx.cipher, name)
        .await
        .unwrap()
        .0
        .unwrap();
    OwnerRef::Group(group.uid)
}

#[tokio::test]
async fn a_user_may_move_only_into_their_own_namespace_or_a_group_they_manage() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = user(&ctx, "alice", false).await;
    let bob = user(&ctx, "bob", false).await;
    let mine = group_owned_by(&ctx, "mine", &alice).await;
    group_owned_by(&ctx, "theirs", &bob).await;

    assert_eq!(
        transfer_target(&ctx, &alice, "alice").await.unwrap(),
        Some(OwnerRef::User(alice.uid.clone()))
    );
    assert_eq!(transfer_target(&ctx, &alice, "mine").await.unwrap(), Some(mine));
    assert_eq!(transfer_target(&ctx, &alice, "bob").await.unwrap(), None);
    assert_eq!(transfer_target(&ctx, &alice, "theirs").await.unwrap(), None);
    assert_eq!(transfer_target(&ctx, &alice, "ghost").await.unwrap(), None);
}

#[tokio::test]
async fn an_admin_may_move_into_any_existing_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let root = user(&ctx, "root", true).await;
    let bob = user(&ctx, "bob", false).await;
    let theirs = group_owned_by(&ctx, "theirs", &bob).await;

    assert_eq!(
        transfer_target(&ctx, &root, "bob").await.unwrap(),
        Some(OwnerRef::User(bob.uid.clone()))
    );
    assert_eq!(transfer_target(&ctx, &root, "theirs").await.unwrap(), Some(theirs));
    assert_eq!(transfer_target(&ctx, &root, "ghost").await.unwrap(), None);
}

async fn group_named(ctx: &AppContext, name: &str) -> gitquarry_core::auth::entities::Group {
    access::get_group(ctx.backend().as_ref(), &ctx.cipher, name)
        .await
        .unwrap()
        .0
        .unwrap()
}

/// A repo-level `Owner` grant says nothing about the namespace, so only the
/// namespace's own owner (or an admin) may hand its repos to someone else.
#[tokio::test]
async fn only_the_namespace_owner_or_an_admin_may_move_a_repo_out_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let root = user(&ctx, "root", true).await;
    user(&ctx, "alice", false).await;
    let bob = user(&ctx, "bob", false).await;
    let dave = user(&ctx, "dave", false).await;
    group_owned_by(&ctx, "org", &bob).await;
    let org = group_named(&ctx, "org").await;
    let _ = group::create(&ctx, "team", None, dave.uid.clone(), Some(&org), Locale::En)
        .await
        .unwrap()
        .unwrap();

    let own = owned_repo(&ctx, "alice/proj").await.uid;
    let bobs = owned_repo(&ctx, "bob/proj").await.uid;
    let orgs = owned_repo(&ctx, "org/proj").await.uid;
    let teams = owned_repo(&ctx, "org/team/proj").await.uid;
    for uid in [&bobs, &orgs] {
        let granted = repo::set_permission(&ctx, uid, "alice", Some(Permission::Owner), Locale::En).await;
        assert_eq!(granted.unwrap(), Cas::Ok);
    }
    let alice = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice").await;
    let alice = alice.unwrap().0.unwrap();

    for (who, uid, may) in [
        (&alice, &own, true),
        (&alice, &bobs, false),
        (&alice, &orgs, false),
        (&alice, &teams, false),
        (&bob, &orgs, true),
        (&bob, &teams, true),
        (&dave, &teams, true),
        (&dave, &orgs, false),
        (&root, &orgs, true),
        (&root, &own, true),
    ] {
        assert_eq!(can_move_out_of(&ctx, who, uid).await.unwrap(), may, "{}", who.username);
    }

    // Whoever takes the name of a deleted account, even with a grant on the repo.
    let successor = User {
        uid: Uid::new(),
        ..alice
    };
    assert!(!can_move_out_of(&ctx, &successor, &own).await.unwrap());
}
