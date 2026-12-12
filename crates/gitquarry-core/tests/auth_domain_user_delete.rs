//! Deleting a user leaves no sealed copy of their credentials in the bucket
//! (#338): s3db archives a deleted record under `.conf/users/.history/`.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::list_all_keys;
use gitquarry_i18n::Locale;
use gitquarry_test_support::account;

/// Every key under `.conf/users` whose name or opened object contains `secret`.
async fn keys_holding(ctx: &AppContext, secret: &str) -> Vec<String> {
    let backend = ctx.backend();
    let mut found = Vec::new();
    for key in list_all_keys(backend.as_ref(), ".conf/users").await.unwrap() {
        let (sealed, _etag) = backend.get(&key).await.unwrap();
        let plain = ctx.cipher.open(&key, &sealed).unwrap();
        if key.contains(secret) || plain.windows(secret.len()).any(|window| window == secret.as_bytes()) {
            found.push(key);
        }
    }
    found
}

/// Creates `username` with a password and a TOTP seed, returning both as stored.
async fn user_with_credentials(ctx: &AppContext, username: &str) -> (String, String) {
    account(ctx, username, None).await;
    user::set_password(ctx, username, Some("correct horse battery"), Locale::En)
        .await
        .unwrap();
    user::enable_totp(ctx, username, Locale::En).await.unwrap();
    let stored = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap()
        .0
        .unwrap();
    (stored.password_hash.unwrap(), stored.totp_secret.unwrap())
}

#[tokio::test]
async fn deleting_a_user_leaves_no_copy_of_their_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (password_hash, totp_secret) = user_with_credentials(&ctx, "alice").await;
    assert_eq!(keys_holding(&ctx, &totp_secret).await.len(), 1);

    user::delete(&ctx, "alice").await.unwrap();

    assert_eq!(keys_holding(&ctx, &totp_secret).await, Vec::<String>::new());
    assert_eq!(keys_holding(&ctx, &password_hash).await, Vec::<String>::new());
}

#[tokio::test]
async fn deleting_a_user_purges_the_copy_an_earlier_deletion_left() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (_, old_secret) = user_with_credentials(&ctx, "old").await;
    // Deleted the way a server without the purge did, keeping the archive.
    User::delete(ctx.backend().as_ref(), &ctx.cipher, "old").await.unwrap();
    assert!(!keys_holding(&ctx, &old_secret).await.is_empty());
    let (_, kept_secret) = user_with_credentials(&ctx, "kept").await;
    account(&ctx, "bob", None).await;

    user::delete(&ctx, "bob").await.unwrap();

    assert_eq!(keys_holding(&ctx, &old_secret).await, Vec::<String>::new());
    assert_eq!(
        keys_holding(&ctx, &kept_secret).await.len(),
        1,
        "a live user is left alone"
    );
}
