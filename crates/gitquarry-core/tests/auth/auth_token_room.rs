//! How many tokens an account may have.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, EXPIRED_KEPT_DAYS, Lifetime, MAX_TOKENS_PER_ACCOUNT, TooManyTokens};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::storage::list_all_keys;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{account, expired_days_ago, git_tokens, namespaces::owned_repo};
use s3db::{Collection, Entity};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

type Made = anyhow::Result<Option<(PersonalAccessToken, String)>>;

struct Env {
    ctx: AppContext,
    alice: Uid,
    app: Uid,
}

impl Env {
    /// `alice` with `tokens` of them.
    async fn with(dir: &Path, tokens: usize) -> (Env, Vec<PersonalAccessToken>) {
        let ctx = gitquarry_test_support::ctx(dir);
        let alice = account(&ctx, "alice", None).await.uid;
        let app = owned_repo(&ctx, "alice/app").await.uid;
        let made = git_tokens(&ctx, &alice, &app, tokens).await;
        (Env { ctx, alice, app }, made)
    }

    fn scopes(&self) -> BTreeMap<Uid, Permission> {
        BTreeMap::from([(self.app.clone(), Permission::Reporter)])
    }

    async fn make(&self) -> Made {
        pat::create(&self.ctx, &self.alice, "one more", self.scopes(), Lifetime::Default).await
    }

    async fn listed(&self) -> BTreeSet<Uid> {
        access::list_tokens_for_owner(self.ctx.latest_backend().as_ref(), &self.ctx.cipher, &self.alice)
            .await
            .unwrap()
            .into_iter()
            .map(|token| token.uid)
            .collect()
    }
}

#[track_caller]
fn refused(made: &Made) -> String {
    let error = made.as_ref().expect_err("it is made");
    let max = MAX_TOKENS_PER_ACCOUNT;
    assert_eq!(error.downcast_ref(), Some(&TooManyTokens { max }), "{error:#}");
    assert!(pat::created_nothing(made));
    error.to_string()
}

#[tokio::test]
async fn an_account_gets_a_hundred_tokens_and_another_once_it_revokes_one() {
    let dir = tempfile::tempdir().unwrap();
    let (env, tokens) = Env::with(dir.path(), 99).await;
    env.make().await.unwrap().unwrap();
    let full = env.listed().await;
    assert_eq!(full.len(), 100);

    let why = refused(&env.make().await);
    assert!(why.contains("100 tokens") && why.contains("revoke"), "{why}");
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoRead]),
        ..ApiGrant::default()
    };
    let api = pat::create_api(&env.ctx, &env.alice, "api", env.scopes(), grant, Lifetime::Default).await;
    refused(&api);
    assert_eq!(env.listed().await, full);

    // Nobody else is held back by it.
    let bob = account(&env.ctx, "bob", None).await.uid;
    git_tokens(&env.ctx, &bob, &env.app, 1).await;

    pat::revoke(&env.ctx, &env.alice, tokens[0].uid.as_str(), false)
        .await
        .unwrap();
    env.make().await.unwrap().unwrap();
    refused(&env.make().await);
}

#[tokio::test]
async fn of_two_tokens_made_at_once_for_the_last_place_one_is() {
    let dir = tempfile::tempdir().unwrap();
    let (env, _) = Env::with(dir.path(), 99).await;
    let (one, other) = tokio::join!(env.make(), env.make());
    let (made, not) = if one.is_ok() { (one, other) } else { (other, one) };
    made.unwrap().unwrap();
    refused(&not);
    assert_eq!(env.listed().await.len(), 100);
}

/// No lock of this process says that another one, a command on the server or the
/// other colour of a deploy, is making a token.
#[tokio::test]
async fn a_token_another_process_makes_meanwhile_takes_the_last_place() {
    let dir = tempfile::tempdir().unwrap();
    let (env, before) = Env::with(dir.path(), 99).await;
    let elsewhere = Env {
        ctx: AppContext {
            backend: Arc::clone(&env.ctx.backend),
            ..gitquarry_test_support::ctx(&dir.path().join("elsewhere"))
        },
        alice: env.alice.clone(),
        app: env.app.clone(),
    };
    // Its tokens are counted by then, and its own is about to be stored.
    let racing = Arc::new(Interrupted::new(
        Arc::clone(&env.ctx.backend),
        Before::PutUnder,
        ".conf/txn/",
        async move {
            elsewhere.make().await.unwrap().unwrap();
        },
    ));
    let here = Env {
        ctx: AppContext {
            backend: Arc::clone(&racing) as _,
            ..gitquarry_test_support::ctx(&dir.path().join("here"))
        },
        alice: env.alice.clone(),
        app: env.app.clone(),
    };
    refused(&here.make().await);
    assert!(racing.happened().await);

    let listed = env.listed().await;
    assert_eq!(listed.len(), 100);
    // Nor is anything left of the one that was taken back.
    let backend = env.ctx.latest_backend();
    let hashes = list_all_keys(backend.as_ref(), ".conf/pat.index/").await.unwrap();
    assert_eq!(hashes.len(), 100, "{hashes:?}");
    let archived = PersonalAccessToken::COLLECTION
        .list_deleted_names(backend.as_ref())
        .await
        .unwrap();
    assert!(archived.is_empty(), "{archived:?}");
    assert!(before.iter().all(|token| listed.contains(&token.uid)));
}

/// A revocation cut half way leaves its entry in the owner's index.
#[tokio::test]
async fn an_index_entry_of_a_token_that_is_gone_takes_no_place() {
    let dir = tempfile::tempdir().unwrap();
    let (env, _) = Env::with(dir.path(), 98).await;
    let index = Collection::new_owned(format!(".conf/index/pat-owner/{}", env.alice)).without_history();
    for _ in 0..3 {
        let _ = index
            .put(
                env.ctx.backend().as_ref(),
                &env.ctx.cipher,
                Uid::new().as_str(),
                &(),
                None,
            )
            .await
            .unwrap();
    }
    for _ in 0..2 {
        env.make().await.unwrap().unwrap();
    }
    refused(&env.make().await);
}

#[tokio::test]
async fn an_expired_token_counts_until_it_is_due_to_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (env, tokens) = Env::with(dir.path(), 100).await;
    expired_days_ago(&env.ctx, &tokens[0].uid, EXPIRED_KEPT_DAYS - 1).await;
    refused(&env.make().await);
    expired_days_ago(&env.ctx, &tokens[0].uid, EXPIRED_KEPT_DAYS).await;
    env.make().await.unwrap().unwrap();
}
