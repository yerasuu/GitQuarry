//! How long an expired token is kept, and what is left of it afterwards.

use super::auth_token_copies::archived_requests;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::sweep_expired;
use gitquarry_core::auth::entities::PersonalAccessToken;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::token_audit::{self, TokenEvent};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{audit, list_all_keys};
use gitquarry_test_support::{account, expired_days_ago, git_tokens, namespaces::owned_repo};
use s3db::{Collection, Entity};
use std::collections::BTreeSet;
use std::path::Path;

struct Env {
    ctx: AppContext,
    alice: Uid,
}

impl Env {
    /// `alice` with `tokens` of them.
    async fn with(dir: &Path, tokens: usize) -> (Env, Vec<PersonalAccessToken>) {
        let ctx = gitquarry_test_support::ctx(dir);
        let alice = account(&ctx, "alice", None).await.uid;
        let app = owned_repo(&ctx, "alice/app").await.uid;
        let made = git_tokens(&ctx, &alice, &app, tokens).await;
        (Env { ctx, alice }, made)
    }

    async fn listed(&self) -> BTreeSet<Uid> {
        access::list_tokens_for_owner(self.ctx.latest_backend().as_ref(), &self.ctx.cipher, &self.alice)
            .await
            .unwrap()
            .into_iter()
            .map(|token| token.uid)
            .collect()
    }

    /// Every key under `.conf/` that names `token` or the hash of its secret, but for
    /// its archived trail and the records s3db keeps of every delete, which hold a
    /// time and nothing deleted.
    async fn left_of(&self, token: &PersonalAccessToken) -> Vec<String> {
        let mut keys = list_all_keys(self.ctx.latest_backend().as_ref(), ".conf/")
            .await
            .unwrap();
        keys.retain(|key| key.contains(token.uid.as_str()) || key.contains(&token.token_hash));
        let archived_trail = format!(".conf/index/pat-audit/{}/.history/", token.uid);
        keys.retain(|key| !key.contains("/.deleted/") && !key.starts_with(&archived_trail));
        keys
    }

    async fn expirations(&self) -> Vec<audit::AuditEntry> {
        let mut entries = audit::list_recent(&self.ctx.latest_backend(), &self.ctx.cipher)
            .await
            .unwrap();
        entries.retain(|entry| entry.action == "pat.expire");
        entries
    }
}

#[tokio::test]
async fn the_sweep_deletes_what_expired_ninety_days_ago_and_nothing_newer() {
    let dir = tempfile::tempdir().unwrap();
    let (env, tokens) = Env::with(dir.path(), 5).await;
    let [old, recent, no_expiry, unreadable, live] = tokens.as_slice() else {
        panic!("five tokens");
    };
    expired_days_ago(&env.ctx, &old.uid, 90).await;
    expired_days_ago(&env.ctx, &recent.uid, 89).await;
    for (token, expires_at) in [(no_expiry, None), (unreadable, Some("1999".to_string()))] {
        let backend = env.ctx.backend();
        let (stored, etag) = PersonalAccessToken::get(backend.as_ref(), &env.ctx.cipher, token.uid.as_str())
            .await
            .unwrap();
        let mut stored = stored.unwrap();
        stored.expires_at = expires_at;
        let _ = stored
            .put(backend.as_ref(), &env.ctx.cipher, etag.as_deref())
            .await
            .unwrap();
    }
    let event = TokenEvent {
        action: "contents.commit".to_string(),
        request_id: Some("only-here".to_string()),
        ..TokenEvent::default()
    };
    token_audit::record(env.ctx.backend().as_ref(), &env.ctx.cipher, &old.uid, event).await;
    assert!(!env.left_of(old).await.is_empty());

    assert_eq!(sweep_expired(&env.ctx).await.unwrap(), 1);

    let kept = [recent, no_expiry, unreadable, live].map(|token| token.uid.clone());
    assert_eq!(env.listed().await, BTreeSet::from(kept));
    let left = env.left_of(old).await;
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(archived_requests(&env.ctx, &old.uid).await, ["only-here"]);
    let trail = env.expirations().await;
    let [entry] = trail.as_slice() else {
        panic!("{trail:?}");
    };
    assert_eq!(
        (entry.actor.as_str(), entry.target.as_str()),
        ("system", old.uid.as_str())
    );
    let detail = entry.detail.as_deref().unwrap();
    assert!(detail.contains(&format!("owner={}", env.alice)), "{detail}");
    assert!(detail.contains("expires_at=2"), "{detail}");
    assert!(!detail.contains(&old.token_hash), "{detail}");

    // It says so once.
    assert_eq!(sweep_expired(&env.ctx).await.unwrap(), 0);
    assert_eq!(env.expirations().await.len(), 1);
}

/// Its owner is gone and nobody else can see it.
#[tokio::test]
async fn the_sweep_reaches_a_token_that_no_index_names() {
    let dir = tempfile::tempdir().unwrap();
    let (env, tokens) = Env::with(dir.path(), 1).await;
    let old = &tokens[0];
    expired_days_ago(&env.ctx, &old.uid, 400).await;
    let index = Collection::new_owned(format!(".conf/index/pat-owner/{}", env.alice)).without_history();
    index
        .delete_without_archive(env.ctx.backend().as_ref(), &env.ctx.cipher, old.uid.as_str())
        .await
        .unwrap();
    assert_eq!(sweep_expired(&env.ctx).await.unwrap(), 1);
    assert!(env.left_of(old).await.is_empty());
}

/// The copies there are the only ones its source may still have.
#[tokio::test]
async fn the_sweep_leaves_a_replica_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (env, tokens) = Env::with(dir.path(), 1).await;
    expired_days_ago(&env.ctx, &tokens[0].uid, 400).await;
    let backend = env.ctx.backend();
    let _ = backend
        .put_cas(replica_mark::KEY, b"a mark".to_vec(), None)
        .await
        .unwrap();
    assert_eq!(sweep_expired(&env.ctx).await.unwrap(), 0);
    assert_eq!(env.listed().await.len(), 1);
}
