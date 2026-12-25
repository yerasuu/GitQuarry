//! A transfer that can't release the repo's old name: whoever owned the repo
//! under it must not get in through it.

use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::settings::{self, FormerNameOutcome};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::{Undeletable, refusing_deletes};
use gitquarry_test_support::{account, ctx};
use std::sync::Arc;

const OLD: &str = "alice/proj";
const NEW: &str = "bob/proj";
/// The claim on [`OLD`].
const OLD_CLAIM: &str = ".conf/index/repo-name/YWxpY2UvcHJvag.json";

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

    /// What `gitquarry fsck --apply` does, on a bucket that may be `backend`.
    async fn release(&self, backend: &dyn Backend, name: &str) -> Option<FormerNameOutcome> {
        let cipher = &self.healthy.cipher;
        let former = settings::former_repo_name(backend, cipher, name.to_string()).await;
        let former = former.unwrap()?;
        Some(
            settings::release_former_repo_name(backend, cipher, &former)
                .await
                .unwrap(),
        )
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

#[tokio::test]
async fn a_released_former_name_is_free_for_someone_else() {
    let lab = Lab::new().await;
    lab.transfer_keeping_the_old_name().await.unwrap_err();
    let backend = lab.healthy.backend.as_ref();
    assert!(backend.get(OLD_CLAIM).await.unwrap().1.is_some());

    assert_eq!(lab.release(backend, OLD).await, Some(FormerNameOutcome::Released));

    assert_eq!(lab.claim_on(OLD).await, None);
    assert_eq!(lab.opened_by(NEW).await, Some(lab.uid.clone()));
    assert_eq!(lab.release(backend, OLD).await, None);
    let alice = Some(lab.alice.clone());
    let successor = repo::create(&lab.healthy, OLD, None, alice, None, Visibility::Private).await;
    assert!(successor.unwrap().is_some());
}

/// The repo goes back to its old name between the check and the delete.
#[tokio::test]
async fn a_move_back_to_the_former_name_during_its_release_keeps_it() {
    let lab = Lab::new().await;
    lab.transfer_keeping_the_old_name().await.unwrap_err();
    let (healthy, alice) = (
        AppContext {
            backend: Arc::clone(&lab.healthy.backend),
            ..ctx(&lab.dir.path().join("server"))
        },
        lab.alice.clone(),
    );
    let busy = Interrupted::new(
        Arc::clone(&lab.healthy.backend),
        Before::Delete,
        OLD_CLAIM,
        async move {
            let resolved = healthy.resolve_repo(NEW).await.unwrap().unwrap();
            let moved = repo::rename(&healthy, &resolved, NEW, OLD, alice, None, Locale::En).await;
            assert!(moved.unwrap().is_some());
        },
    );

    assert_eq!(lab.release(&busy, OLD).await, Some(FormerNameOutcome::NotFormer));

    assert!(busy.happened().await);
    assert_eq!(lab.opened_by(OLD).await, Some(lab.uid.clone()));
}

/// A move claims its new name before it stores it, so meanwhile the new name
/// looks like a former one.
#[tokio::test]
async fn releasing_names_during_a_move_does_not_take_its_new_one() {
    const NEWER: &str = "bob/newer";
    let lab = Lab::new().await;
    lab.rename(&lab.healthy, OLD, NEW, &lab.bob).await.unwrap().unwrap();
    let (bucket, cipher) = (Arc::clone(&lab.healthy.backend), Arc::clone(&lab.healthy.cipher));
    let config = format!("repos/{}/.conf/config.json", lab.uid);
    let busy = Arc::new(Interrupted::new(Arc::clone(&bucket), Before::Put, config, async move {
        let former = settings::former_repo_name(bucket.as_ref(), &cipher, NEWER.to_string()).await;
        let former = former.unwrap().expect("claimed and not stored yet");
        settings::release_former_repo_name(bucket.as_ref(), &cipher, &former)
            .await
            .unwrap();
    }));
    let server = AppContext {
        backend: Arc::clone(&busy) as Arc<dyn Backend>,
        ..ctx(&lab.dir.path().join("server"))
    };

    lab.rename(&server, NEW, NEWER, &lab.bob).await.unwrap().unwrap();

    assert!(busy.happened().await);
    assert_eq!(lab.opened_by(NEWER).await, Some(lab.uid.clone()));
    assert_eq!(lab.claim_on(NEW).await, None);
}

/// The one that asks read the repo's config just before another process moved
/// it, and its cache still has that.
#[tokio::test]
async fn a_cached_config_does_not_make_the_current_name_a_former_one() {
    let lab = Lab::new().await;
    let cli = AppContext {
        backend: Arc::clone(&lab.healthy.backend),
        ..ctx(&lab.dir.path().join("cli"))
    };
    let cached = refusing_deletes(cli, "no key starts like this");
    assert_eq!(cached.resolve_repo(OLD).await.unwrap().unwrap().uid, lab.uid);
    lab.transfer_keeping_the_old_name().await.unwrap_err();

    assert_eq!(
        lab.release(cached.backend.as_ref(), NEW).await,
        Some(FormerNameOutcome::NotFormer)
    );

    assert_eq!(lab.opened_by(NEW).await, Some(lab.uid.clone()));
}

/// The move that left it couldn't confirm the new name, which is gone or
/// another repo's.
#[tokio::test]
async fn the_only_claim_a_repo_has_left_is_kept() {
    let lab = Lab::new().await;
    lab.transfer_keeping_the_old_name().await.unwrap_err();
    let backend = lab.healthy.backend.as_ref();
    settings::release_repo_name(backend, &lab.healthy.cipher, NEW, &lab.uid)
        .await
        .unwrap();
    assert_eq!(lab.release(backend, OLD).await, Some(FormerNameOutcome::OnlyClaim));

    let bob = Some(lab.bob.clone());
    let other = repo::create(&lab.healthy, NEW, None, bob, None, Visibility::Private).await;
    let other = other.unwrap().unwrap().uid;
    assert_eq!(lab.release(backend, OLD).await, Some(FormerNameOutcome::OnlyClaim));

    assert_eq!(lab.claim_on(OLD).await, Some(lab.uid.clone()));
    assert_eq!(lab.claim_on(NEW).await, Some(other));
}
