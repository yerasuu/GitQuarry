//! What the webhook consumer remembers of each repo's subscriptions, apart from
//! `webhooks_delivery`: any webhook changed in the same process makes it forget
//! them all.

use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo;
use gitquarry_core::domain::webhook::{self, NewWebhook, SecretChoice};
use gitquarry_core::events::{RefUpdate, RepoEvent};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::list_all_keys;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::webhooks::delivery::{Engine, SystemClock};
use gitquarry_core::webhooks::{Resolver, WebhookEvent};
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::Arc;

/// How many repos it remembers.
const CAPACITY: usize = 4096;

struct Public;

#[async_trait::async_trait]
impl Resolver for Public {
    async fn lookup(&self, _host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(vec!["93.184.216.34".parse().unwrap()])
    }
}

fn push(uid: &Uid) -> RepoEvent {
    RepoEvent::Push {
        repo_uid: uid.clone(),
        refs: vec![RefUpdate {
            refname: "refs/heads/main".to_string(),
            old: None,
            new: Some("1111111111111111111111111111111111111111".to_string()),
        }],
        pusher: None,
    }
}

async fn repo_with_webhook(ctx: &AppContext, name: &str) -> Uid {
    let repo = repo::create(ctx, name, None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let new = NewWebhook {
        url: "https://receiver.example/hook",
        events: BTreeSet::from([WebhookEvent::Push]),
        secret: SecretChoice::Own("a-secret-of-this-test-0123456789"),
        created_by: "alice",
    };
    webhook::create(ctx, &repo.uid, new, &Public).await.unwrap();
    repo.uid
}

#[tokio::test]
async fn one_repo_too_many_drops_only_the_oldest() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let engine = Engine::new(Arc::clone(&ctx), Arc::new(Public), Arc::new(SystemClock));
    let oldest = repo_with_webhook(&ctx, "alice/oldest").await;
    let recent = repo_with_webhook(&ctx, "alice/recent").await;
    for uid in [&oldest, &recent] {
        assert_eq!(engine.enqueue(&push(uid)).await.unwrap(), 1);
        // Behind the engine's back, so that only what it remembers has the webhook.
        for key in list_all_keys(ctx.backend().as_ref(), &format!("repos/{uid}/webhooks/"))
            .await
            .unwrap()
        {
            let _ = ctx.backend().delete(&key).await.unwrap();
        }
    }

    for _ in 2..=CAPACITY {
        assert_eq!(engine.enqueue(&push(&Uid::new())).await.unwrap(), 0);
    }

    assert_eq!(engine.enqueue(&push(&recent)).await.unwrap(), 1, "forgotten");
    assert_eq!(engine.enqueue(&push(&oldest)).await.unwrap(), 0, "still remembered");
}
