//! "Sync now" and "publish now" asked for before a repo is deleted, whose turn
//! comes after: neither contacts the remote.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo as core_repo;
use gitquarry_mirror_external::access::{ExternalMirror, SyncDirection};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::sync_one_mirror_now;
use gitquarry_mirror_external::publish::run::publish_mirror_now;
use gitquarry_mirror_external::publish::{self, MirrorToken, PublishMirror};
use gitquarry_test_support::store_publish_mirror;
use std::time::Duration;
use tokio::net::TcpListener;

const NAME: &str = "alice/source";

struct Fixture {
    _root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    forge: TcpListener,
    mirror: ExternalMirror,
    publish: PublishMirror,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let ctx = gitquarry_test_support::ctx(root.path());
        let forge = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
            .await
            .unwrap();
        settings.mirror_extra_hosts.push("http://127.0.0.1".to_string());
        let _ = gitquarry_core::storage::settings::put_settings(
            ctx.backend().as_ref(),
            &settings,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await
        .unwrap();
        let repo = gitquarry_test_support::repo(&ctx, NAME).await;
        let remote_url = format!("http://{}/acme/target.git", forge.local_addr().unwrap());
        let token = MirrorToken::new("test-token-1459".to_string());
        let mirror = ExternalMirror {
            remote_url: remote_url.clone(),
            token: token.clone(),
            enabled: true,
            direction: SyncDirection::PushOnly,
            label: "target".to_string(),
            ..Default::default()
        };
        let mirror = domain::create(&ctx, &repo.uid, mirror).await.unwrap();
        let publish = PublishMirror {
            label: "public".to_string(),
            remote_url,
            token,
            publish_branches: ["main".to_string()].into(),
            ..Default::default()
        };
        let publish = publish::create(&ctx, &repo.uid, publish).await.unwrap();
        Fixture {
            _root: root,
            ctx,
            repo,
            forge,
            mirror,
            publish,
        }
    }

    /// What both answer, asked while a sweep has the repo's mirrors to itself
    /// and `change` happens before it ends.
    async fn asked_before(&self, change: impl Future<Output = ()>) -> [String; 2] {
        let sweep = self.ctx.locks.lock(&format!("mirror-sweep/{}", self.repo.uid)).await;
        let sync = sync_one_mirror_now(&self.ctx, &self.repo, &self.mirror);
        let publish = publish_mirror_now(&self.ctx, &self.repo, &self.publish);
        let (mut sync, mut publish) = (std::pin::pin!(sync), std::pin::pin!(publish));
        tokio::select! {
            biased;
            _ = &mut sync => panic!("the sync didn't wait for the sweep"),
            _ = &mut publish => panic!("the publish didn't wait for the sweep"),
            () = change => {}
        }
        drop(sweep);
        let both = async { [sync.await.unwrap_err(), publish.await.map(|_run| ()).unwrap_err()] };
        tokio::time::timeout(Duration::from_secs(60), both)
            .await
            .expect("one of them reached the remote, which never answers")
            .map(|e| e.to_string())
    }

    async fn nobody_reached_the_remote(&self) -> bool {
        tokio::time::timeout(Duration::from_secs(1), self.forge.accept())
            .await
            .is_err()
    }
}

#[tokio::test]
async fn what_was_asked_for_before_the_repo_was_deleted_contacts_no_remote() {
    let f = Fixture::new().await;

    let refused = f
        .asked_before(async { core_repo::delete(&f.ctx, &f.repo, NAME).await.unwrap() })
        .await;

    assert!(
        refused.iter().all(|error| error.contains("the repo is deleted")),
        "{refused:?}"
    );
    assert!(f.nobody_reached_the_remote().await);
}

/// The name leads to the new repo by then, but what was asked for was for the
/// old one.
#[tokio::test]
async fn a_new_repo_with_the_name_of_a_purged_one_revives_none_of_its_mirrors() {
    let f = Fixture::new().await;

    let refused = f
        .asked_before(async {
            core_repo::delete(&f.ctx, &f.repo, NAME).await.unwrap();
            core_repo::purge(&f.ctx, &f.repo, NAME).await.unwrap();
            let new = gitquarry_test_support::repo(&f.ctx, NAME).await;
            assert_ne!(new.uid, f.repo.uid);
            assert!(domain::list(&f.ctx, &new.uid).await.unwrap().is_empty());
        })
        .await;

    assert!(refused[0].contains("no such external mirror"), "{refused:?}");
    assert!(refused[1].contains("nothing is written to the remote"), "{refused:?}");
    assert!(f.nobody_reached_the_remote().await);
}

#[tokio::test]
async fn what_was_asked_for_before_its_mirror_was_disabled_contacts_no_remote() {
    let mut f = Fixture::new().await;
    f.publish.enabled = true;
    let uid = &f.repo.uid;
    store_publish_mirror(&f.ctx, uid, &f.publish.id, &f.publish).await;

    let refused = f
        .asked_before(async {
            let mut mirror = f.mirror.clone();
            mirror.enabled = false;
            crate::store(&f.ctx, &f.repo, &mirror).await;
            let mut publish = f.publish.clone();
            publish.enabled = false;
            store_publish_mirror(&f.ctx, uid, &publish.id, &publish).await;
        })
        .await;

    assert!(
        refused.iter().all(|error| error.contains("was disabled")),
        "{refused:?}"
    );
    assert!(f.nobody_reached_the_remote().await);
}
