//! Restoring a lost reservation while the server gives the same value away.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access::{self, Holder, Reservation, Reserved, Restored};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::{User, UserIndexes};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{account, ctx};
use std::sync::Arc;

const EMAIL: &str = "alice@example.com";

/// Restores alice's `reserved`, whose lost claim lives at `key`, with `meanwhile`
/// landing right before it is written. Returns whether the claim is there after.
async fn restore_during(
    ctx: &Arc<AppContext>,
    reserved: Reserved,
    key: &str,
    meanwhile: impl Future<Output = ()> + Send + 'static,
) -> (Restored, bool) {
    let _ = ctx.backend.delete(key).await.unwrap();
    let raced = Interrupted::new(Arc::clone(&ctx.backend), Before::Put, key, meanwhile);
    let lost = Reservation {
        holder: Holder::User("alice".to_string()),
        reserved,
    };
    let restored = access::restore_reservation(&raced, &ctx.cipher, &lost).await.unwrap();
    assert!(raced.happened().await);
    (restored, ctx.backend.get(key).await.unwrap().1.is_some())
}

#[tokio::test]
async fn a_name_a_repo_takes_meanwhile_is_not_reserved_too() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    account(&ctx, "alice", None).await;
    let key = access::namespace_reservation_key("alice").unwrap();
    let server = Arc::clone(&ctx);
    let repo = async move {
        let uid = Uid::from("some-uid".to_string());
        settings::claim_repo_name_self_healing(server.backend.as_ref(), &server.cipher, "alice", &uid, |_| async {
            Ok(true)
        })
        .await
        .unwrap();
    };
    let outcome = restore_during(&ctx, Reserved::Namespace, &key, repo).await;
    assert_eq!(outcome, (Restored::Taken, false));
}

#[tokio::test]
async fn an_address_another_account_adds_meanwhile_stays_theirs() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    account(&ctx, "alice", Some(EMAIL)).await;
    account(&ctx, "bob", None).await;
    let key = User::EMAIL_INDEX.key(EMAIL).unwrap();
    let server = Arc::clone(&ctx);
    let bob = async move {
        let _ = user::add_secondary_email(&server, "bob", EMAIL, Locale::En)
            .await
            .unwrap();
    };
    let outcome = restore_during(&ctx, Reserved::Email(EMAIL.to_string()), &key, bob).await;
    assert_eq!(outcome, (Restored::Taken, false));
    let found = access::resolve_by_any_email(ctx.backend.as_ref(), &ctx.cipher, EMAIL)
        .await
        .unwrap();
    assert_eq!(found.unwrap().username, "bob");
}

#[tokio::test]
async fn an_address_its_owner_drops_meanwhile_is_left_free() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    account(&ctx, "alice", Some(EMAIL)).await;
    let key = User::EMAIL_INDEX.key(EMAIL).unwrap();
    let server = Arc::clone(&ctx);
    let alice = async move {
        let _ = user::set_email(&server, "alice", None, Locale::En).await.unwrap();
    };
    let (_, kept) = restore_during(&ctx, Reserved::Email(EMAIL.to_string()), &key, alice).await;
    assert!(!kept);
}
