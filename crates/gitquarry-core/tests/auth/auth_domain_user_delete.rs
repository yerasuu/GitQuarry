//! Deleting a user leaves no sealed copy of their credentials in the bucket
//! (#338): `User::delete` archives the record under `.conf/users/.history/`,
//! as every deletion by an earlier version did. Nor does it leave their avatar
//! (#1190).

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::{Undeletable, refusing_deletes};
use gitquarry_test_support::{account, avatar, avatar_owners};
use s3db::Entity;
use std::sync::{Arc, Mutex};

/// Every key of a user or a federation token whose name or opened object contains `secret`.
async fn keys_holding(ctx: &AppContext, secret: &str) -> Vec<String> {
    let backend = ctx.backend();
    let mut found = Vec::new();
    let mut keys = list_all_keys(backend.as_ref(), ".conf/users").await.unwrap();
    keys.extend(list_all_keys(backend.as_ref(), ".conf/tokens").await.unwrap());
    for key in keys {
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
    let _ = user::set_password(ctx, username, Some("correct horse battery"), Locale::En)
        .await
        .unwrap();
    let _ = user::enable_totp(ctx, username, Locale::En).await.unwrap();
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

/// The purge of deleted users leaves out the names in use (#1280).
#[tokio::test]
async fn a_new_account_does_not_keep_the_copy_of_the_one_that_had_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (password_hash, _) = user_with_credentials(&ctx, "alice").await;
    User::delete(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    access::release_namespace(ctx.backend().as_ref(), "alice").await;
    assert_eq!(keys_holding(&ctx, &password_hash).await.len(), 1);

    account(&ctx, "alice", None).await;

    assert_eq!(keys_holding(&ctx, &password_hash).await, Vec::<String>::new());
}

/// The name is taken again before the purge, by an account that couldn't delete
/// the copy itself (#1280).
#[tokio::test]
async fn deleting_a_user_purges_their_copies_also_when_the_name_is_taken_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let calm = gitquarry_test_support::ctx(dir.path());
    let (password_hash, _) = user_with_credentials(&calm, "alice").await;
    User::delete(calm.backend().as_ref(), &calm.cipher, "alice")
        .await
        .unwrap();
    access::release_namespace(calm.backend().as_ref(), "alice").await;
    let refusing = AppContext {
        backend: Undeletable::over(Arc::clone(&calm.backend), ".conf/users/.history/"),
        ..gitquarry_test_support::ctx(&dir.path().join("refusing"))
    };
    account(&refusing, "alice", None).await;
    assert_eq!(keys_holding(&calm, &password_hash).await.len(), 1);
    let raced = Arc::new(Interrupted::new(
        Arc::clone(&calm.backend),
        Before::Put,
        ".conf/index/signing-epoch.json",
        async move { drop(account(&refusing, "alice", None).await) },
    ));
    let ctx = AppContext {
        backend: Arc::clone(&raced) as Arc<dyn Backend>,
        ..gitquarry_test_support::ctx(&dir.path().join("raced"))
    };

    user::delete(&ctx, "alice").await.unwrap();

    assert!(raced.happened().await);
    let (again, _etag) = access::get_user(calm.backend().as_ref(), &calm.cipher, "alice")
        .await
        .unwrap();
    assert!(again.is_some());
    assert_eq!(keys_holding(&calm, &password_hash).await, Vec::<String>::new());
}

async fn serve_federation(state: std::sync::Arc<gitquarry_federation::state::FederationState>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = gitquarry_federation::web::router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A token must not outlive its account, nor wait for the next `alice` (#396).
#[tokio::test]
async fn deleting_a_user_revokes_their_federation_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let federation_dir = tempfile::tempdir().unwrap();
    let federation = gitquarry_test_support::federation_state(federation_dir.path(), "http://127.0.0.1:1");
    let mut ctx = gitquarry_test_support::ctx(dir.path());
    ctx.federation = Some(gitquarry_core::app::FederationLink {
        base_url: serve_federation(std::sync::Arc::clone(&federation)).await,
        internal_token: "unused".to_string(),
        http: gitquarry_wire::ipc::loopback_client().unwrap(),
        peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
    });
    account(&ctx, "alice", None).await;
    account(&ctx, "bob", None).await;
    let repos = std::collections::BTreeSet::from([gitquarry_wire::Uid::new()]);
    let mut secrets = Vec::new();
    for owner in ["alice", "alice", "bob"] {
        let (_, secret) = gitquarry_federation::domain::token::create(
            federation.backend.as_ref(),
            &federation.cipher,
            &gitquarry_test_support::token_owner(owner),
            "ci",
            repos.clone(),
            false,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        secrets.push(secret);
    }

    user::delete(&ctx, "alice").await.unwrap();

    let resolves = |secret: String| {
        let federation = std::sync::Arc::clone(&federation);
        async move {
            gitquarry_federation::access::resolve_by_token(federation.backend.as_ref(), &federation.cipher, &secret)
                .await
                .unwrap()
                .is_some()
        }
    };
    assert!(!resolves(secrets[0].clone()).await);
    assert!(!resolves(secrets[1].clone()).await);
    assert!(resolves(secrets[2].clone()).await, "bob's token must survive");
}

#[tokio::test]
async fn a_user_is_kept_when_their_federation_tokens_cannot_be_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = gitquarry_test_support::ctx(dir.path());
    ctx.federation = Some(gitquarry_core::app::FederationLink {
        base_url: "http://127.0.0.1:1".to_string(),
        internal_token: "unused".to_string(),
        http: gitquarry_wire::ipc::loopback_client().unwrap(),
        peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
    });
    account(&ctx, "alice", None).await;

    user::delete(&ctx, "alice").await.unwrap_err();

    assert!(
        access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap()
            .0
            .is_some()
    );
}

/// Turning federation off leaves its tokens in the bucket, for when it is turned on
/// again.
#[tokio::test]
async fn deleting_a_user_revokes_their_federation_tokens_with_federation_off() {
    use gitquarry_federation::{access as federation_access, domain::token};
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    assert!(ctx.federation.is_none());
    account(&ctx, "alice", None).await;
    account(&ctx, "bob", None).await;
    let backend = ctx.backend();
    let repos = std::collections::BTreeSet::from([gitquarry_wire::Uid::new()]);
    let mut made = Vec::new();
    for owner in ["alice", "alice", "bob"] {
        let token_owner = gitquarry_test_support::token_owner(owner);
        let created = token::create(
            backend.as_ref(),
            &ctx.cipher,
            &token_owner,
            "ci",
            repos.clone(),
            false,
            None,
        );
        made.push(created.await.unwrap().unwrap());
    }

    user::delete(&ctx, "alice").await.unwrap();

    for (token, secret) in &made {
        let resolved = federation_access::resolve_by_token(backend.as_ref(), &ctx.cipher, secret)
            .await
            .unwrap();
        assert_eq!(resolved.is_some(), token.owner == "bob", "{}", token.owner);
    }
    let listed = token::list_for_owner(
        backend.as_ref(),
        &ctx.cipher,
        &gitquarry_test_support::token_owner("alice"),
    )
    .await
    .unwrap();
    assert!(listed.is_empty());
    // Neither an index entry nor an archived copy with a revoked token's hash is left.
    for (token, _secret) in made.iter().filter(|(token, _)| token.owner == "alice") {
        assert_eq!(keys_holding(&ctx, &token.token_hash).await, Vec::<String>::new());
        let keys = list_all_keys(backend.as_ref(), ".conf/").await.unwrap();
        assert!(!keys.iter().any(|key| key.contains(&token.token_hash)), "{keys:?}");
    }
}

#[tokio::test]
async fn a_user_is_kept_when_a_token_in_the_bucket_cannot_be_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let ctx =
        gitquarry_test_support::undeletable::refusing_deletes(gitquarry_test_support::ctx(dir.path()), ".conf/tokens/");
    account(&ctx, "alice", None).await;
    let backend = ctx.backend();
    let repos = std::collections::BTreeSet::from([gitquarry_wire::Uid::new()]);
    gitquarry_federation::domain::token::create(
        backend.as_ref(),
        &ctx.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "ci",
        repos,
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();

    user::delete(&ctx, "alice").await.unwrap_err();

    let (user, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    assert!(user.is_some());
}

#[tokio::test]
async fn deleting_a_user_deletes_their_avatar_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    for name in ["alice", "alice2", "bob"] {
        account(&ctx, name, None).await;
    }
    avatar(&ctx, "alice").await;
    avatar(&ctx, "alice2").await;

    user::delete(&ctx, "alice").await.unwrap();
    // Neither has an avatar to delete.
    user::delete(&ctx, "bob").await.unwrap();
    user::delete(&ctx, "nobody").await.unwrap();

    assert_eq!(avatar_owners(ctx.backend().as_ref()).await, ["alice2"]);
}

#[tokio::test]
async fn a_user_the_bucket_keeps_keeps_their_avatar() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(gitquarry_test_support::ctx(dir.path()), ".conf/users/alice.json");
    account(&ctx, "alice", None).await;
    avatar(&ctx, "alice").await;

    user::delete(&ctx, "alice").await.unwrap_err();

    assert_eq!(avatar_owners(ctx.backend().as_ref()).await, ["alice"]);
}

/// From then on the name, and the avatar stored under it, can be another account's.
#[tokio::test]
async fn the_avatar_is_deleted_before_the_name_is_free() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    account(&ctx, "alice", None).await;
    avatar(&ctx, "alice").await;
    let left = Arc::new(Mutex::new(None));
    let (bucket, seen) = (ctx.backend(), Arc::clone(&left));
    let ctx = AppContext {
        backend: Arc::new(Interrupted::new(
            ctx.backend(),
            Before::Delete,
            access::namespace_reservation_key("alice").unwrap(),
            async move {
                let owners = avatar_owners(bucket.as_ref()).await;
                *seen.lock().unwrap() = Some(owners);
            },
        )),
        ..ctx
    };

    user::delete(&ctx, "alice").await.unwrap();

    assert_eq!(*left.lock().unwrap(), Some(Vec::new()));
}

/// Still the account's data, so whoever deleted it has to know, and so has the
/// log. The account is gone all the same.
#[test]
fn an_avatar_the_bucket_keeps_is_told_and_logged() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(gitquarry_test_support::ctx(dir.path()), "avatars/");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        account(&ctx, "alice", Some("alice@example.com")).await;
        account(&ctx, "bob", None).await;
        avatar(&ctx, "alice").await;
        avatar(&ctx, "bob").await;
    });

    let logged = gitquarry_test_support::warnings(|| {
        runtime.block_on(async {
            let error = user::delete(&ctx, "alice").await.unwrap_err();
            assert!(format!("{error:#}").contains("avatar"), "{error:#}");
            user::remove_avatar(&ctx, "bob", Locale::En).await.unwrap_err();
        });
    });

    for name in ["alice", "bob"] {
        assert!(logged.contains(&format!("username=\"{name}\"")), "{logged}");
    }
    runtime.block_on(async {
        let backend = ctx.backend();
        let (user, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
        assert!(user.is_none());
        assert!(
            !access::namespace_reserved(backend.as_ref(), &ctx.cipher, "alice")
                .await
                .unwrap()
        );
        let (bob, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, "bob").await.unwrap();
        assert_eq!(bob.unwrap().avatar_content_type, None);
    });
}

/// The copy opens nothing, so it doesn't keep the account, which a retry would
/// find in the same state for as long as the bucket keeps it.
#[tokio::test]
async fn a_user_is_deleted_although_the_bucket_keeps_a_copy_of_a_federation_token() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(gitquarry_test_support::ctx(dir.path()), ".conf/tokens/.history/");
    account(&ctx, "alice", None).await;
    let backend = ctx.backend();
    let repos = std::collections::BTreeSet::from([gitquarry_wire::Uid::new()]);
    let (_, secret) = gitquarry_federation::domain::token::create(
        backend.as_ref(),
        &ctx.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "ci",
        repos,
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();

    let error = user::delete(&ctx, "alice").await.unwrap_err();

    assert!(error.is::<user::ArchivedCredentialsKept>(), "{error:#}");
    let (user, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    assert!(user.is_none());
    let token = gitquarry_federation::access::resolve_by_token(backend.as_ref(), &ctx.cipher, &secret).await;
    assert!(token.unwrap().is_none());
}

/// `ctx` with federation on, in this process and over the same bucket.
pub(super) async fn with_federation(ctx: AppContext) -> AppContext {
    let dir = tempfile::tempdir().unwrap();
    let state = gitquarry_federation::state::FederationState {
        backend: ctx.backend(),
        cipher: Arc::clone(&ctx.cipher),
        ..Arc::unwrap_or_clone(gitquarry_test_support::federation_state(
            dir.path(),
            "http://127.0.0.1:1",
        ))
    };
    with_federation_at(ctx, serve_federation(Arc::new(state)).await)
}

pub(super) fn with_federation_at(ctx: AppContext, base_url: String) -> AppContext {
    AppContext {
        federation: Some(gitquarry_core::app::FederationLink {
            base_url,
            internal_token: "unused".to_string(),
            http: gitquarry_wire::ipc::loopback_client().unwrap(),
            peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
        }),
        ..ctx
    }
}

/// Each token's copy stays, and none of them is a reason to stop at it.
#[tokio::test]
async fn a_user_is_deleted_although_federation_cannot_purge_a_copy_of_their_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(gitquarry_test_support::ctx(dir.path()), ".conf/tokens/.history/");
    let ctx = with_federation(ctx).await;
    account(&ctx, "alice", None).await;
    let backend = ctx.backend();
    let repos = std::collections::BTreeSet::from([gitquarry_wire::Uid::new()]);
    let mut secrets = Vec::new();
    for _ in 0..3 {
        let owner = gitquarry_test_support::token_owner("alice");
        let created = gitquarry_federation::domain::token::create(
            backend.as_ref(),
            &ctx.cipher,
            &owner,
            "ci",
            repos.clone(),
            false,
            None,
        );
        secrets.push(created.await.unwrap().unwrap().1);
    }

    let error = user::delete(&ctx, "alice").await.unwrap_err();

    assert!(error.is::<user::ArchivedCredentialsKept>(), "{error:#}");
    let (user, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    assert!(user.is_none());
    for secret in &secrets {
        let token = gitquarry_federation::access::resolve_by_token(backend.as_ref(), &ctx.cipher, secret).await;
        assert!(token.unwrap().is_none());
    }
}

/// One built before it said which tokens it revoked, at the same wire version.
#[tokio::test]
async fn an_older_federation_still_decides_whether_a_user_is_deleted() {
    use axum::http::StatusCode;
    for (status, body, is_deleted) in [
        (StatusCode::OK, r#"{"revoked":2}"#, true),
        (StatusCode::INTERNAL_SERVER_ERROR, "couldn't revoke the tokens", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(move || async move { (status, body) });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ctx = with_federation_at(gitquarry_test_support::ctx(dir.path()), base_url);
        account(&ctx, "alice", None).await;

        let deleted = user::delete(&ctx, "alice").await;

        assert_eq!(deleted.is_ok(), is_deleted, "{deleted:?}");
        let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap();
        assert_eq!(user.is_none(), is_deleted);
    }
}

/// The record says nothing of where its image is, which is named after the user.
#[tokio::test]
async fn deleting_a_user_deletes_the_avatar_an_earlier_version_stored() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    account(&ctx, "alice", None).await;
    let picture = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(picture.path(), b"png").unwrap();
    ctx.avatar_remote()
        .upload_avatar("alice", picture.path())
        .await
        .unwrap();
    let backend = ctx.backend();
    let (alice, etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    let mut alice = alice.unwrap();
    alice.avatar_content_type = Some("image/png".to_string());
    let put = access::put_user(backend.as_ref(), &ctx.cipher, &alice, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);

    user::delete(&ctx, "alice").await.unwrap();

    assert!(avatar_owners(backend.as_ref()).await.is_empty());
}

/// The image to delete is that of the record deleted, not of the one read first.
#[tokio::test]
async fn deleting_a_user_deletes_the_avatar_uploaded_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let calm = Arc::new(gitquarry_test_support::ctx(dir.path()));
    account(&calm, "alice", None).await;
    avatar(&calm, "alice").await;
    let uploading = Arc::clone(&calm);
    let bucket = Arc::new(Interrupted::new(
        calm.backend(),
        Before::Delete,
        ".conf/users/alice.json",
        async move { avatar(&uploading, "alice").await },
    ));
    let ctx = AppContext {
        backend: Arc::clone(&bucket) as _,
        cipher: Arc::clone(&calm.cipher),
        ..gitquarry_test_support::ctx(&dir.path().join("busy"))
    };

    user::delete(&ctx, "alice").await.unwrap();

    assert!(bucket.happened().await);
    assert!(avatar_owners(calm.backend().as_ref()).await.is_empty());
}
