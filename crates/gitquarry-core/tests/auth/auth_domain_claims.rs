//! Losing a create on a bucket without native transactions (S3) must leave
//! the winner's namespace, email and key claims alone (#849).

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::{group, user};
use gitquarry_core::auth::entities::{User, UserIndexes};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::without_transactions;
use gitquarry_test_support::{account, ctx};
use std::sync::Arc;

const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBI0nMr+cSaXUL1TPRVN35CkOEigmuVzAYqDCPMHnCcO alice@example.com";
const EMAIL: &str = "alice@example.com";

async fn add_alice(ctx: &AppContext) -> Option<Cas> {
    let new_user = user::NewUser {
        username: "alice",
        email: Some(EMAIL.to_string()),
        pubkey: Some(KEY),
        password_plain: None,
        is_admin: false,
        repos_field: "",
        locale: Locale::En,
    };
    user::create(ctx, new_user, &mut Vec::new()).await.unwrap()
}

async fn assert_alice_keeps_her_claims(ctx: &AppContext) {
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let backend = backend.as_ref();
    let name = |user: Option<User>| user.map(|u| u.username);
    let fingerprint = access::key_fingerprint(KEY).unwrap();
    assert!(access::namespace_reserved(backend, cipher, "alice").await.unwrap());
    let by_email = access::resolve_by_email(backend, cipher, EMAIL).await.unwrap();
    assert_eq!(name(by_email).as_deref(), Some("alice"));
    let by_key = access::resolve_by_fingerprint(backend, cipher, &fingerprint)
        .await
        .unwrap();
    assert_eq!(name(by_key).as_deref(), Some("alice"));
}

#[tokio::test]
async fn adding_a_user_again_leaves_the_existing_one_its_claims() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = without_transactions(ctx(dir.path()));
    assert_eq!(add_alice(&ctx).await, Some(Cas::Ok));

    assert_eq!(add_alice(&ctx).await, None);

    assert_alice_keeps_her_claims(&ctx).await;
}

#[tokio::test]
async fn of_several_creates_at_once_one_wins_and_keeps_its_claims() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(without_transactions(ctx(dir.path())));
    let mut attempts = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let ctx = Arc::clone(&ctx);
        attempts.spawn(async move { add_alice(&ctx).await });
    }
    let won = attempts.join_all().await.into_iter().flatten().count();

    assert_eq!(won, 1);
    assert_alice_keeps_her_claims(&ctx).await;
}

#[tokio::test]
async fn adding_a_subgroup_again_leaves_its_path_reserved() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = without_transactions(ctx(dir.path()));
    let creator = Uid::new();
    let add = async |name: &str, parent| {
        group::create(&ctx, name, None, creator.clone(), parent, Locale::En)
            .await
            .unwrap()
    };
    assert_eq!(add("acme", None).await, Some(Cas::Ok));
    let (acme, _etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap();
    assert_eq!(add("team", acme.as_ref()).await, Some(Cas::Ok));

    assert_eq!(add("team", acme.as_ref()).await, None);

    let reserved = access::namespace_reserved(ctx.backend().as_ref(), &ctx.cipher, "acme/team").await;
    assert!(reserved.unwrap());
}

/// `reserve_namespace` writes what every entry looked like before claims
/// were told apart by attempt.
#[tokio::test]
async fn a_reservation_stored_by_an_earlier_version_still_holds() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = without_transactions(ctx(dir.path()));
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let reserved = access::reserve_namespace(backend.as_ref(), cipher, "alice", "user").await;
    assert!(reserved.unwrap());

    assert_eq!(add_alice(&ctx).await, None);

    let reserved = access::namespace_reserved(backend.as_ref(), cipher, "alice").await;
    assert!(reserved.unwrap());
}

/// The claim outlived an edit that never stored the address.
#[tokio::test]
async fn an_email_claim_left_by_an_unfinished_edit_is_taken_up() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = without_transactions(ctx(dir.path()));
    let mut unfinished = account(&ctx, "alice", None).await;
    unfinished.email = Some(EMAIL.to_string());
    let claimed = unfinished.claim_email(ctx.backend().as_ref(), &ctx.cipher).await;
    assert!(claimed.unwrap());

    let set = user::set_email(&ctx, "alice", Some(EMAIL), Locale::En).await;

    assert_eq!(set.unwrap(), Cas::Ok);
    let found = access::resolve_by_email(ctx.backend().as_ref(), &ctx.cipher, EMAIL).await;
    assert_eq!(found.unwrap().map(|u| u.username).as_deref(), Some("alice"));
}

#[tokio::test]
async fn setting_the_same_email_twice_at_once_keeps_its_claim() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(without_transactions(ctx(dir.path())));
    account(&ctx, "alice", None).await;
    let mut edits = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let ctx = Arc::clone(&ctx);
        edits.spawn(async move { user::set_email(&ctx, "alice", Some(EMAIL), Locale::En).await.unwrap() });
    }
    assert!(edits.join_all().await.contains(&Cas::Ok));

    let found = access::resolve_by_email(ctx.backend().as_ref(), &ctx.cipher, EMAIL).await;
    assert_eq!(found.unwrap().map(|u| u.username).as_deref(), Some("alice"));
}
