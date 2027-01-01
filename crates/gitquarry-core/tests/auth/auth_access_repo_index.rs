// `repo_index` itself is a private submodule of `auth::access` (see that
// module's doc comment); its public items are re-exported at
// `auth::access::*`, which is the path visible from outside the crate.
use gitquarry_core::auth::access::*;
use gitquarry_core::auth::entities::{Permission, User, UserIndexes};
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::storage::uid::Uid;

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

#[tokio::test]
async fn repo_permission_index_lists_only_the_granted_user() {
    let dir = tempfile::tempdir().unwrap();
    let backend = gitquarry_test_support::backend(dir.path());
    let cipher = gitquarry_test_support::cipher();
    let repo_uid = Uid::new();

    let mut alice = user_with_repos("alice", &[]);
    alice.repos.insert(repo_uid.clone(), Permission::Developer);
    let _ = put_user(backend.as_ref(), &cipher, &alice, None).await.unwrap();
    let _ = alice.claim_uid(backend.as_ref(), &cipher).await;
    add_repo_permission_index(backend.as_ref(), &cipher, &repo_uid, &alice.uid).await;

    let bob = user_with_repos("bob", &[]); // no permission on repo_uid at all
    let _ = put_user(backend.as_ref(), &cipher, &bob, None).await.unwrap();
    let _ = bob.claim_uid(backend.as_ref(), &cipher).await;

    let granted = list_repo_permissions(&backend, &cipher, &repo_uid).await.unwrap().items;
    assert_eq!(granted.len(), 1);
    assert_eq!(granted[0].0.username, "alice");
    assert_eq!(granted[0].1, Permission::Developer);
}

#[tokio::test]
async fn removing_a_permission_drops_it_from_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let backend = gitquarry_test_support::backend(dir.path());
    let cipher = gitquarry_test_support::cipher();
    let repo_uid = Uid::new();
    let alice = user_with_repos("alice", &[]);
    add_repo_permission_index(backend.as_ref(), &cipher, &repo_uid, &alice.uid).await;
    remove_repo_permission_index(backend.as_ref(), &cipher, &repo_uid, &alice.uid).await;
    assert!(
        list_repo_permissions(&backend, &cipher, &repo_uid)
            .await
            .unwrap()
            .items
            .is_empty()
    );
}

#[tokio::test]
async fn clear_repo_permission_index_drops_every_entry_for_that_repo() {
    let dir = tempfile::tempdir().unwrap();
    let backend = gitquarry_test_support::backend(dir.path());
    let cipher = gitquarry_test_support::cipher();
    let repo_uid = Uid::new();
    let alice = user_with_repos("alice", &[]);
    let bob = user_with_repos("bob", &[]);
    add_repo_permission_index(backend.as_ref(), &cipher, &repo_uid, &alice.uid).await;
    add_repo_permission_index(backend.as_ref(), &cipher, &repo_uid, &bob.uid).await;
    clear_repo_permission_index(backend.as_ref(), &cipher, &repo_uid)
        .await
        .unwrap();
    assert!(
        list_repo_permissions(&backend, &cipher, &repo_uid)
            .await
            .unwrap()
            .items
            .is_empty()
    );
}

/// Only an account whose record decrypts may be left out and counted: one that
/// doesn't is a wrong key or corruption (#1061).
#[tokio::test]
async fn a_granted_user_that_cannot_be_decrypted_fails_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let backend = gitquarry_test_support::backend(dir.path());
    let cipher = gitquarry_test_support::cipher();
    let repo_uid = Uid::new();
    for name in ["alice", "bob"] {
        let mut user = user_with_repos(name, &[]);
        user.repos.insert(repo_uid.clone(), Permission::Developer);
        let _ = put_user(backend.as_ref(), &cipher, &user, None).await.unwrap();
        assert!(user.claim_uid(backend.as_ref(), &cipher).await.unwrap());
        add_repo_permission_index(backend.as_ref(), &cipher, &repo_uid, &user.uid).await;
    }
    let key = ".conf/users/bob.json";
    let overwrite = async |bytes: Vec<u8>| {
        let (_, etag) = backend.get(key).await.unwrap();
        let _ = backend.put_cas(key, bytes, etag.as_deref()).await.unwrap();
    };

    let not_a_user = cipher.seal(key, b"not a record", CompressionStrategy::None).unwrap();
    overwrite(not_a_user).await;
    let granted = list_repo_permissions(&backend, &cipher, &repo_uid).await.unwrap();
    assert_eq!((granted.items.len(), granted.unreadable), (1, 1));

    overwrite(b"garbage".to_vec()).await;
    let listed = list_repo_permissions(&backend, &cipher, &repo_uid).await;
    assert!(listed.is_err(), "{} listed", listed.unwrap().items.len());
}
