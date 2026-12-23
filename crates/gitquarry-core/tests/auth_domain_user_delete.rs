//! Deleting a user leaves no sealed copy of their credentials in the bucket
//! (#338): `User::delete` archives the record under `.conf/users/.history/`,
//! as every deletion by an earlier version did.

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

async fn serve_federation(state: std::sync::Arc<gitquarry_federation::state::FederationState>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = gitquarry_federation::web::router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A federation token names its owner by username, so one left behind
/// would belong to the next account created as `alice` (#396).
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
            owner,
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
