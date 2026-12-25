//! `domain::repo::transfer_target` and `domain::repo::can_move_out_of`:
//! where an actor may move a repo to, and out of.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::User;
use gitquarry_core::domain::repo::{can_move_out_of, transfer_target};
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_i18n::Locale;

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
    let alice = user(&ctx, "alice", false).await;
    let bob = user(&ctx, "bob", false).await;
    let dave = user(&ctx, "dave", false).await;
    group_owned_by(&ctx, "org", &bob).await;
    let org = group_named(&ctx, "org").await;
    let _ = group::create(&ctx, "team", None, dave.uid.clone(), Some(&org), Locale::En)
        .await
        .unwrap()
        .unwrap();

    assert!(can_move_out_of(&ctx, &alice, "alice").await.unwrap());
    assert!(!can_move_out_of(&ctx, &alice, "bob").await.unwrap());
    assert!(!can_move_out_of(&ctx, &alice, "org").await.unwrap());
    assert!(!can_move_out_of(&ctx, &alice, "org/team").await.unwrap());
    assert!(can_move_out_of(&ctx, &bob, "org").await.unwrap());
    assert!(can_move_out_of(&ctx, &bob, "org/team").await.unwrap());
    assert!(can_move_out_of(&ctx, &dave, "org/team").await.unwrap());
    assert!(!can_move_out_of(&ctx, &dave, "org").await.unwrap());
    assert!(can_move_out_of(&ctx, &root, "org").await.unwrap());
    assert!(can_move_out_of(&ctx, &root, "alice").await.unwrap());
}
