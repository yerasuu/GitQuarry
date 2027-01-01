//! No federation token an earlier account left stays once another is created under
//! its name (#1231).

use super::auth_domain_user_delete::{with_federation, with_federation_at};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::token_revocations;
use gitquarry_core::auth::domain::user::{self, NewUser};
use gitquarry_core::storage::{Cas, list_all_keys};
use gitquarry_federation::entities::AccessToken;
use gitquarry_i18n::Locale;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::undeletable::refusing_deletes;
use gitquarry_wire::Uid;
use s3db::Entity;
use std::collections::BTreeSet;
use std::sync::Arc;

async fn token_of(ctx: &AppContext, owner: &str) -> (Uid, String) {
    let repos = BTreeSet::from([Uid::new()]);
    let backend = ctx.backend();
    let token_owner = gitquarry_test_support::token_owner(owner);
    let created = gitquarry_federation::domain::token::create(
        backend.as_ref(),
        &ctx.cipher,
        &token_owner,
        "ci",
        repos,
        true,
        None,
    );
    let (token, secret) = created.await.unwrap().unwrap();
    (token.uid, secret)
}

async fn resolves(ctx: &AppContext, secret: &str) -> bool {
    gitquarry_federation::access::resolve_by_token(ctx.backend().as_ref(), &ctx.cipher, secret)
        .await
        .unwrap()
        .is_some()
}

async fn create_alice(ctx: &AppContext, revoked: &mut Vec<Uid>) -> anyhow::Result<Option<Cas>> {
    let alice = NewUser {
        username: "alice",
        email: None,
        pubkey: None,
        password_plain: None,
        is_admin: false,
        repos_field: "",
        locale: Locale::En,
    };
    user::create(ctx, alice, revoked).await
}

async fn assert_no_alice(ctx: &AppContext) {
    let backend = ctx.backend();
    let (alice, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    assert!(alice.is_none());
    let reserved = access::namespace_reserved(backend.as_ref(), &ctx.cipher, "alice").await;
    assert!(!reserved.unwrap());
}

async fn assert_a_new_account_inherits_nothing(ctx: &AppContext) {
    let mut left = Vec::new();
    for _ in 0..2 {
        left.push(token_of(ctx, "alice").await);
    }
    let (_, of_bob) = token_of(ctx, "bob").await;

    let mut revoked = Vec::new();
    let created = create_alice(ctx, &mut revoked).await;

    assert_eq!(created.unwrap(), Some(Cas::Ok));
    for (uid, secret) in &left {
        assert!(!resolves(ctx, secret).await);
        assert!(revoked.contains(uid), "{revoked:?}");
    }
    assert_eq!(revoked.len(), left.len());
    assert!(resolves(ctx, &of_bob).await, "bob's token must survive");
}

#[tokio::test]
async fn a_new_account_inherits_no_token_with_federation_off() {
    let dir = tempfile::tempdir().unwrap();
    assert_a_new_account_inherits_nothing(&gitquarry_test_support::ctx(dir.path())).await;
}

#[tokio::test]
async fn a_new_account_inherits_no_token_with_federation_on() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = with_federation(gitquarry_test_support::ctx(dir.path())).await;
    assert_a_new_account_inherits_nothing(&ctx).await;
}

#[tokio::test]
async fn no_account_is_created_while_federation_is_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = with_federation_at(
        gitquarry_test_support::ctx(dir.path()),
        "http://127.0.0.1:1".to_string(),
    );

    let error = create_alice(&ctx, &mut Vec::new()).await.unwrap_err();

    assert!(error.to_string().starts_with("user not created"), "{error:#}");
    assert!(format!("{error:#}").contains("federation is unreachable"), "{error:#}");
    assert_no_alice(&ctx).await;
}

/// Federation revokes to the end what core stopped waiting for, so whoever reads
/// the error must not take the tokens for untouched (#1240).
#[tokio::test]
async fn a_federation_that_got_the_request_and_never_answers_is_not_called_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    let calm = gitquarry_test_support::ctx(dir.path());
    gitquarry_test_support::account(&calm, "bob", None).await;
    let mute = axum::Router::new().fallback(std::future::pending::<()>);
    let ctx = gitquarry_test_support::federation_served_by(calm, mute).await;

    let not_created = create_alice(&ctx, &mut Vec::new()).await.unwrap_err();
    let not_deleted = user::delete(&ctx, "bob").await.unwrap_err();

    for error in [not_created, not_deleted] {
        let told = format!("{error:#}");
        assert!(!told.contains("unreachable"), "{told}");
        assert!(told.contains("may be revoked already"), "{told}");
    }
    assert_no_alice(&ctx).await;
}

#[tokio::test]
async fn no_account_is_created_over_a_token_the_bucket_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(gitquarry_test_support::ctx(dir.path()), ".conf/tokens/");
    let (_, secret) = token_of(&ctx, "alice").await;

    let mut revoked = Vec::new();
    create_alice(&ctx, &mut revoked).await.unwrap_err();

    assert_no_alice(&ctx).await;
    assert!(resolves(&ctx, &secret).await);
    assert_eq!(revoked, Vec::<Uid>::new());
}

/// What the audit trail gets of a change to `owner` that ended in `error`.
fn trail_of(owner: &str, revoked: &[Uid], error: &anyhow::Error) -> Vec<String> {
    token_revocations::to_audit(owner, revoked, Some(error))
        .into_iter()
        .map(|entry| format!("{} {} {}", entry.action, entry.target, entry.detail))
        .collect()
}

/// `ctx` over `endpoint`, with a federation of its own if `is_federated`.
async fn over(endpoint: &FakeS3, ctx: AppContext, is_federated: bool) -> AppContext {
    let ctx = endpoint.serve(ctx);
    if is_federated { with_federation(ctx).await } else { ctx }
}

/// The token is gone, so no retry finds it to audit it (#1339, #1390).
#[tokio::test]
async fn a_token_whose_delete_the_bucket_never_confirms_is_audited_as_unconfirmed() {
    for is_federated in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = FakeS3::start().await;
        let ctx = over(&endpoint, gitquarry_test_support::ctx(dir.path()), is_federated).await;
        gitquarry_test_support::account(&ctx, "bob", None).await;
        let (of_alice, alices) = token_of(&ctx, "alice").await;
        let (of_bob, bobs) = token_of(&ctx, "bob").await;
        let mut revoked = Vec::new();

        // On an endpoint without conditional deletes, a delete is a `PUT` of a marker.
        endpoint.lose_put_reply_at(AccessToken::COLLECTION.key(of_alice.as_str()).unwrap());
        let not_created = create_alice(&ctx, &mut revoked).await.unwrap_err();
        endpoint.lose_put_reply_at(AccessToken::COLLECTION.key(of_bob.as_str()).unwrap());
        let not_deleted = user::delete(&ctx, "bob").await.unwrap_err();

        assert_no_alice(&ctx).await;
        for secret in [alices, bobs] {
            assert!(!resolves(&ctx, &secret).await);
        }
        let unconfirmed = |uid, owner| {
            let detail = format!("action=revoke, owner={owner}, no answer from the bucket");
            [format!("federation_token.unconfirmed {uid} {detail}")]
        };
        assert_eq!(
            trail_of("alice", &revoked, &not_created),
            unconfirmed(of_alice, "alice"),
            "federated: {is_federated}"
        );
        assert_eq!(
            trail_of("bob", &[], &not_deleted),
            unconfirmed(of_bob, "bob"),
            "federated: {is_federated}"
        );
    }
}

/// Federation revokes them, so only its answer can say which.
#[tokio::test]
async fn the_tokens_federation_revoked_for_a_failed_deletion_are_audited_once() {
    let dir = tempfile::tempdir().unwrap();
    let calm = gitquarry_test_support::ctx(dir.path());
    gitquarry_test_support::account(&calm, "bob", None).await;
    let mut tokens = Vec::new();
    for _ in 0..3 {
        tokens.push(token_of(&calm, "bob").await.0.to_string());
    }
    tokens.sort();
    let kept = tokens.pop().unwrap();
    let ctx = with_federation(refusing_deletes(calm, &format!(".conf/tokens/{kept}"))).await;

    let mut trail = Vec::new();
    for _ in 0..2 {
        let error = user::delete(&ctx, "bob").await.unwrap_err();
        trail.extend(trail_of("bob", &[], &error));
    }

    trail.retain(|entry| entry.starts_with("federation_token.revoke "));
    trail.sort();
    let revoked = |uid: &String| format!("federation_token.revoke {uid} owner=bob");
    assert_eq!(trail, tokens.iter().map(revoked).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_token_whose_delete_the_bucket_denies_is_not_audited() {
    for is_federated in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = FakeS3::start().await;
        let ctx = over(&endpoint, gitquarry_test_support::ctx(dir.path()), is_federated).await;
        let (uid, secret) = token_of(&ctx, "alice").await;
        let mut revoked = Vec::new();

        endpoint.refuse_writes_from(AccessToken::COLLECTION.key(uid.as_str()).unwrap());
        let error = create_alice(&ctx, &mut revoked).await.unwrap_err();

        assert!(resolves(&ctx, &secret).await);
        assert_eq!(
            trail_of("alice", &revoked, &error),
            Vec::<String>::new(),
            "federated: {is_federated}"
        );
    }
}

/// During an update core may be the newer one: that federation names what it
/// revoked, but not a token it stopped at that may be gone (#1390).
#[tokio::test]
async fn a_failed_answer_of_an_older_federation_is_audited_as_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let older = axum::Router::new().fallback(|| async {
        let body = r#"{"revoked":1,"tokens":["t1"],"copies_kept":false}"#;
        (axum::http::StatusCode::INTERNAL_SERVER_ERROR, body)
    });
    let ctx = gitquarry_test_support::federation_served_by(gitquarry_test_support::ctx(dir.path()), older).await;
    let mut revoked = Vec::new();

    let error = create_alice(&ctx, &mut revoked).await.unwrap_err();

    assert_eq!(
        trail_of("alice", &revoked, &error),
        [
            "federation_token.revoke t1 owner=alice",
            "federation_token.unconfirmed alice action=revoke, owner=alice, no answer from federation",
        ]
    );
}

/// Asking for a name that is taken must not cost its holder their tokens.
#[tokio::test]
async fn a_creation_refused_for_the_name_leaves_its_holders_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    assert_eq!(create_alice(&ctx, &mut Vec::new()).await.unwrap(), Some(Cas::Ok));
    let (_, secret) = token_of(&ctx, "alice").await;

    let mut revoked = Vec::new();
    let created = create_alice(&ctx, &mut revoked).await;

    assert_eq!(created.unwrap(), None);
    assert!(resolves(&ctx, &secret).await);
    assert_eq!(revoked, Vec::<Uid>::new());
}

/// Every key of the bucket that names `hash`, as an index entry does.
async fn keys_naming(ctx: &AppContext, hash: &str) -> Vec<String> {
    let mut keys = list_all_keys(ctx.backend().as_ref(), ".conf/").await.unwrap();
    keys.retain(|key| key.contains(hash));
    keys
}

/// The entry opens nothing without its token, so it is no reason to keep the
/// account, and the next purge releases it (#1233).
async fn assert_deleted_over_an_index_entry_that_stays(calm: AppContext, refusing: AppContext) {
    gitquarry_test_support::account(&calm, "alice", None).await;
    let mut left = Vec::new();
    for _ in 0..2 {
        left.push(token_of(&calm, "alice").await.1);
    }

    let error = user::delete(&refusing, "alice").await.unwrap_err();

    assert!(error.is::<user::ArchivedCredentialsKept>(), "{error:#}");
    assert_no_alice(&calm).await;
    for secret in &left {
        assert!(!resolves(&calm, secret).await);
        let hash = gitquarry_federation::access::hash_token(secret);
        assert_eq!(keys_naming(&calm, &hash).await.len(), 1);
    }

    gitquarry_test_support::account(&calm, "bob", None).await;
    user::delete(&calm, "bob").await.unwrap();

    for secret in &left {
        let hash = gitquarry_federation::access::hash_token(secret);
        assert_eq!(keys_naming(&calm, &hash).await, Vec::<String>::new());
    }
    let copies = list_all_keys(calm.backend().as_ref(), ".conf/tokens/.history/").await;
    assert_eq!(copies.unwrap(), Vec::<String>::new());
}

fn refusing_index_deletes(calm: &AppContext, root: &std::path::Path) -> AppContext {
    let same_bucket = AppContext {
        backend: Arc::clone(&calm.backend),
        ..gitquarry_test_support::ctx(root)
    };
    refusing_deletes(same_bucket, ".conf/tokens.index/")
}

#[tokio::test]
async fn an_index_entry_that_stays_does_not_keep_the_account_with_federation_off() {
    let dir = tempfile::tempdir().unwrap();
    let calm = gitquarry_test_support::ctx(dir.path());
    let refusing = refusing_index_deletes(&calm, &dir.path().join("other"));
    assert_deleted_over_an_index_entry_that_stays(calm, refusing).await;
}

#[tokio::test]
async fn an_index_entry_that_stays_does_not_keep_the_account_with_federation_on() {
    let dir = tempfile::tempdir().unwrap();
    let calm = gitquarry_test_support::ctx(dir.path());
    let refusing = with_federation(refusing_index_deletes(&calm, &dir.path().join("other"))).await;
    let calm = with_federation(calm).await;
    assert_deleted_over_an_index_entry_that_stays(calm, refusing).await;
}
