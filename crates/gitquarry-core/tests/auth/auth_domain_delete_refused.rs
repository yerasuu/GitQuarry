//! An account or credential the bucket refuses to delete is reported as
//! still there, and nothing that depends on it is released (#849).

use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::domain::{group, passkey, user};
use gitquarry_core::auth::entities::{Passkey, Permission};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::refusing_deletes;
use gitquarry_test_support::{account, ctx};
use std::collections::BTreeMap;

const EMAIL: &str = "alice@example.com";

#[tokio::test]
async fn a_user_the_bucket_keeps_keeps_its_name_and_email() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(ctx(dir.path()), ".conf/users/alice.json");
    account(&ctx, "alice", Some(EMAIL)).await;

    let err = user::delete(&ctx, "alice").await.unwrap_err();

    assert!(err.to_string().contains("may still exist"), "{err:#}");
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let reserved = access::namespace_reserved(backend.as_ref(), cipher, "alice").await;
    assert!(reserved.unwrap());
    let found = access::resolve_by_email(backend.as_ref(), cipher, EMAIL).await;
    assert_eq!(found.unwrap().map(|u| u.username).as_deref(), Some("alice"));
}

#[tokio::test]
async fn a_group_the_bucket_keeps_keeps_its_name_and_members() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(ctx(dir.path()), ".conf/groups/acme.json");
    let owner = Uid::new();
    let _ = group::create(&ctx, "acme", None, owner.clone(), None, Locale::En)
        .await
        .unwrap()
        .unwrap();

    let err = group::delete(&ctx, "acme", Locale::En).await.unwrap_err();

    assert!(err.to_string().contains("still exists"), "{err:#}");
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let reserved = access::namespace_reserved(backend.as_ref(), cipher, "acme").await;
    assert!(reserved.unwrap());
    let groups = access::list_groups_for_user(backend.as_ref(), cipher, &owner).await;
    assert_eq!(groups.unwrap().len(), 1);
}

#[tokio::test]
async fn deleting_a_group_that_does_not_exist_leaves_the_user_of_that_name_alone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    account(&ctx, "alice", None).await;

    group::delete(&ctx, "alice", Locale::En).await.unwrap();

    let reserved = access::namespace_reserved(ctx.backend().as_ref(), &ctx.cipher, "alice").await;
    assert!(reserved.unwrap());
}

#[tokio::test]
async fn a_token_the_bucket_keeps_is_not_reported_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(ctx(dir.path()), ".conf/pat/");
    let owner = account(&ctx, "alice", None).await.uid;
    let scopes = BTreeMap::from([(Uid::new(), Permission::Developer)]);
    let (token, secret) = pat::create(&ctx, &owner, "laptop", scopes, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();

    let err = pat::revoke(&ctx, &owner, token.uid.as_str(), false).await.unwrap_err();

    assert!(err.to_string().contains("still active"), "{err:#}");
    // Still listed, so the owner can see it and retry.
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let resolved = access::resolve_by_secret(backend.as_ref(), cipher, &secret).await;
    assert!(resolved.unwrap().is_some());
    let listed = access::list_tokens_for_owner(backend.as_ref(), cipher, &owner).await;
    assert_eq!(listed.unwrap().len(), 1);
}

#[tokio::test]
async fn a_passkey_the_bucket_keeps_is_not_reported_removed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(ctx(dir.path()), ".conf/passkeys/");
    let alice = account(&ctx, "alice", None).await;
    let credential = gitquarry_auth_crypto::webauthn::NewCredential {
        credential_id: b"alice-key".to_vec(),
        public_key: vec![1; 32],
        algorithm: -8,
        sign_count: 0,
        user_verified: true,
        backup_eligible: false,
    };
    let Passkey { key, .. } = passkey::register(&ctx, &alice, credential, "laptop").await.unwrap();

    let err = passkey::remove(&ctx, &alice, &key, Locale::En).await.unwrap_err();

    assert!(err.to_string().contains("can still sign in"), "{err:#}");
    assert_eq!(passkey::list(&ctx, &alice.uid).await.unwrap().len(), 1);
}
