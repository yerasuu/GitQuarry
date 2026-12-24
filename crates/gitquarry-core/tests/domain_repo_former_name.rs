//! A transfer that can't release the repo's old name: whoever owned the repo
//! under it must not get in through it.

use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{account, ctx};
use std::sync::Arc;

const OLD: &str = "alice/proj";
const NEW: &str = "bob/proj";

struct Lab {
    dir: tempfile::TempDir,
    healthy: AppContext,
    uid: Uid,
    alice: OwnerRef,
    bob: OwnerRef,
}

impl Lab {
    /// alice's private [`OLD`], in a bucket that also has bob.
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let healthy = ctx(dir.path());
        let alice = OwnerRef::User(account(&healthy, "alice", None).await.uid);
        let bob = OwnerRef::User(account(&healthy, "bob", None).await.uid);
        let created = repo::create(&healthy, OLD, None, Some(alice.clone()), None, Visibility::Private).await;
        let uid = created.unwrap().expect("the name is free").uid;
        Lab {
            dir,
            healthy,
            uid,
            alice,
            bob,
        }
    }

    async fn rename(&self, ctx: &AppContext, from: &str, to: &str, owner: &OwnerRef) -> anyhow::Result<Option<String>> {
        let resolved = ctx.resolve_repo(from).await.unwrap().expect("a repo is called that");
        repo::rename(ctx, &resolved, from, to, owner.clone(), None, Locale::En).await
    }

    /// Transfers the repo to bob in a bucket that won't delete name claims.
    async fn transfer_keeping_the_old_name(&self) -> anyhow::Result<Option<String>> {
        let stuck = AppContext {
            backend: Undeletable::over(Arc::clone(&self.healthy.backend), ".conf/index/repo-name/"),
            ..ctx(&self.dir.path().join("stuck"))
        };
        self.rename(&stuck, OLD, NEW, &self.bob).await
    }

    async fn opened_by(&self, name: &str) -> Option<Uid> {
        self.healthy.resolve_repo(name).await.unwrap().map(|repo| repo.uid)
    }

    async fn claim_on(&self, name: &str) -> Option<Uid> {
        settings::repo_name_claim(self.healthy.backend.as_ref(), &self.healthy.cipher, name)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_name_left_behind_by_a_transfer_opens_nothing() {
    let lab = Lab::new().await;

    let moved = lab.transfer_keeping_the_old_name().await;

    assert_eq!(lab.opened_by(OLD).await, None);
    assert_eq!(lab.opened_by(NEW).await, Some(lab.uid.clone()));
    let error = moved.expect_err("the old name wasn't released").to_string();
    assert!(error.contains("moved to bob/proj"), "{error}");
    assert!(error.contains("alice/proj couldn't be released"), "{error}");
}

/// What the error and `fsck` tell the operator to do.
#[tokio::test]
async fn moving_the_repo_back_and_away_frees_a_name_left_behind() {
    let lab = Lab::new().await;
    lab.transfer_keeping_the_old_name().await.unwrap_err();
    assert_eq!(lab.claim_on(OLD).await, Some(lab.uid.clone()));

    lab.rename(&lab.healthy, NEW, OLD, &lab.alice).await.unwrap().unwrap();
    assert_eq!(lab.opened_by(OLD).await, Some(lab.uid.clone()));
    lab.rename(&lab.healthy, OLD, NEW, &lab.bob).await.unwrap().unwrap();

    assert_eq!(lab.claim_on(OLD).await, None);
    assert_eq!(lab.opened_by(NEW).await, Some(lab.uid.clone()));
}

#[tokio::test]
async fn purging_a_repo_leaves_a_name_another_one_took() {
    let lab = Lab::new().await;
    let gone = lab.healthy.resolve_repo(OLD).await.unwrap().unwrap();
    lab.rename(&lab.healthy, OLD, NEW, &lab.bob).await.unwrap().unwrap();
    let successor = repo::create(
        &lab.healthy,
        OLD,
        None,
        Some(lab.alice.clone()),
        None,
        Visibility::Private,
    )
    .await;
    let successor = successor.unwrap().unwrap().uid;
    repo::delete(&lab.healthy, &gone, NEW).await.unwrap();

    // Submitted from a page that still had the repo's old name.
    repo::purge(&lab.healthy, &gone, OLD).await.unwrap();

    assert_eq!(lab.opened_by(OLD).await, Some(successor));
}
