//! The redirect a move leaves under the repo's former name: it follows the
//! repo by uid, and ends for good once anything else takes the name.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::group;
use gitquarry_core::domain::{repo, repo_redirect};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{account, ctx};
use std::sync::Arc;

const OLD: &str = "acme/proj";
const NEW: &str = "bob/proj";
const THIRD: &str = "bob/renamed";

struct Lab {
    dir: tempfile::TempDir,
    ctx: AppContext,
    uid: Uid,
    acme: OwnerRef,
    bob: OwnerRef,
}

impl Lab {
    /// The group `acme` with its private [`OLD`], in a bucket that also has bob.
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let bob = account(&ctx, "bob", None).await.uid;
        let _ = group::create(&ctx, "acme", None, bob.clone(), None, Locale::En)
            .await
            .unwrap()
            .unwrap();
        let acme = OwnerRef::Group(acme(&ctx).await.uid);
        let created = repo::create(&ctx, OLD, None, Some(acme.clone()), None, Visibility::Private).await;
        let uid = created.unwrap().expect("the name is free").uid;
        Lab {
            dir,
            ctx,
            uid,
            acme,
            bob: OwnerRef::User(bob),
        }
    }

    async fn rename(&self, ctx: &AppContext, from: &str, to: &str, owner: &OwnerRef) -> anyhow::Result<Option<String>> {
        let resolved = ctx.resolve_repo(from).await.unwrap().expect("a repo is called that");
        repo::rename(ctx, &resolved, from, to, owner.clone(), None, Locale::En).await
    }

    async fn moved(&self, from: &str, to: &str, owner: &OwnerRef) {
        self.rename(&self.ctx, from, to, owner).await.unwrap().unwrap();
    }

    /// The uid and current name of the repo `former` redirects to.
    async fn redirect(&self, former: &str) -> Option<(Uid, String)> {
        repo_redirect::moved(&self.ctx, former)
            .await
            .unwrap()
            .map(|moved| (moved.resolved.uid, moved.full_name))
    }

    /// A new repo of bob's called `name`.
    async fn successor(&self, ctx: &AppContext, name: &str) -> gitquarry_core::app::ResolvedRepo {
        repo::create(ctx, name, None, Some(self.bob.clone()), None, Visibility::Private)
            .await
            .unwrap()
            .expect("the name is free")
    }

    /// The repo an entry in the bucket points `former` at, answered or not.
    async fn stored(&self, former: &str) -> Option<Uid> {
        settings::repo_redirect(self.ctx.backend.as_ref(), &self.ctx.cipher, former)
            .await
            .unwrap()
    }

    async fn purge(&self, repo: &gitquarry_core::app::ResolvedRepo, name: &str) {
        repo::delete(&self.ctx, repo, name).await.unwrap();
        repo::purge(&self.ctx, repo, name).await.unwrap();
    }

    /// The same bucket, which refuses to delete under `prefix`.
    fn refusing_deletes(&self, prefix: &str) -> AppContext {
        AppContext {
            backend: Undeletable::over(Arc::clone(&self.ctx.backend), prefix),
            ..ctx(&self.dir.path().join("stuck"))
        }
    }
}

async fn acme(ctx: &AppContext) -> gitquarry_core::auth::entities::Group {
    gitquarry_core::auth::access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap()
        .0
        .unwrap()
}

#[tokio::test]
async fn a_moved_repo_is_found_under_its_former_name() {
    let lab = Lab::new().await;
    assert_eq!(lab.redirect(OLD).await, None);

    lab.moved(OLD, NEW, &lab.bob).await;

    assert_eq!(lab.redirect(OLD).await, Some((lab.uid.clone(), NEW.to_string())));
    assert_eq!(lab.redirect(NEW).await, None);
    let opened = lab.ctx.resolve_repo(OLD).await.unwrap();
    assert!(opened.is_none(), "the former name opens the repo by itself");
}

#[tokio::test]
async fn every_former_name_leads_to_where_the_repo_is_now() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    lab.moved(NEW, THIRD, &lab.bob).await;

    assert_eq!(lab.redirect(OLD).await, Some((lab.uid.clone(), THIRD.to_string())));
    assert_eq!(lab.redirect(NEW).await, Some((lab.uid.clone(), THIRD.to_string())));
}

#[tokio::test]
async fn a_repo_moved_back_no_longer_redirects_from_its_name() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    lab.moved(NEW, OLD, &lab.acme).await;

    assert_eq!(lab.redirect(OLD).await, None);
    assert_eq!(lab.redirect(NEW).await, Some((lab.uid.clone(), OLD.to_string())));
}

#[tokio::test]
async fn a_new_repo_under_the_former_name_ends_the_redirect_for_good() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;

    let successor = lab.successor(&lab.ctx, OLD).await;
    assert_eq!(lab.redirect(OLD).await, None);

    // The name is free again, and must not go back to the repo that left it.
    repo::delete(&lab.ctx, &successor, OLD).await.unwrap();
    repo::purge(&lab.ctx, &successor, OLD).await.unwrap();
    assert_eq!(lab.redirect(OLD).await, None);
}

#[tokio::test]
async fn a_repo_moved_onto_the_former_name_ends_the_redirect_for_good() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    lab.successor(&lab.ctx, "bob/other").await;

    lab.moved("bob/other", OLD, &lab.acme).await;
    assert_eq!(lab.redirect(OLD).await, None);

    lab.moved(OLD, "bob/other", &lab.bob).await;
    let other = lab.ctx.resolve_repo("bob/other").await.unwrap().unwrap().uid;
    assert_eq!(lab.redirect(OLD).await, Some((other, "bob/other".to_string())));
}

#[tokio::test]
async fn a_new_repo_is_never_redirected_away_from_when_the_redirect_cant_be_removed() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    let stuck = lab.refusing_deletes(".conf/index/repo-redirect/");

    lab.successor(&stuck, OLD).await;

    let leftover = settings::repo_redirect(lab.ctx.backend.as_ref(), &lab.ctx.cipher, OLD).await;
    assert_eq!(leftover.unwrap(), Some(lab.uid.clone()), "the redirect was removed");
    assert_eq!(lab.redirect(OLD).await, None);
}

#[tokio::test]
async fn a_group_under_the_former_name_ends_the_redirect_for_good() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    let OwnerRef::User(bob) = &lab.bob else { unreachable!() };

    let parent = acme(&lab.ctx).await;
    let _ = group::create(&lab.ctx, "proj", None, bob.clone(), Some(&parent), Locale::En)
        .await
        .unwrap()
        .expect("the path is free");
    assert_eq!(lab.redirect(OLD).await, None);

    group::delete(&lab.ctx, OLD, Locale::En).await.unwrap();
    assert_eq!(lab.redirect(OLD).await, None);
}

#[tokio::test]
async fn a_deleted_repo_is_not_redirected_to() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    let resolved = lab.ctx.resolve_repo(NEW).await.unwrap().unwrap();

    repo::delete(&lab.ctx, &resolved, NEW).await.unwrap();
    assert_eq!(lab.redirect(OLD).await, None);

    repo::restore(&lab.ctx, &resolved).await.unwrap();
    assert_eq!(lab.redirect(OLD).await, Some((lab.uid.clone(), NEW.to_string())));

    repo::delete(&lab.ctx, &resolved, NEW).await.unwrap();
    repo::purge(&lab.ctx, &resolved, NEW).await.unwrap();
    assert_eq!(lab.redirect(OLD).await, None);
}

#[tokio::test]
async fn purging_a_repo_removes_the_redirects_to_it_and_no_other() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    lab.moved(NEW, THIRD, &lab.bob).await;
    let other = lab.successor(&lab.ctx, "bob/other").await;
    lab.moved("bob/other", "bob/elsewhere", &lab.bob).await;
    let resolved = lab.ctx.resolve_repo(THIRD).await.unwrap().unwrap();

    lab.purge(&resolved, THIRD).await;

    assert_eq!(lab.stored(OLD).await, None);
    assert_eq!(lab.stored(NEW).await, None);
    assert_eq!(lab.stored("bob/other").await, Some(other.uid));
}

/// The redirect was to go when the name was taken; if it couldn't, the name
/// being free again must not bring it back.
#[tokio::test]
async fn a_redirect_that_outlived_its_name_being_taken_ends_with_the_repo_that_took_it() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    let stuck = lab.refusing_deletes(".conf/index/repo-redirect/");
    let successor = lab.successor(&stuck, OLD).await;
    assert_eq!(lab.stored(OLD).await, Some(lab.uid.clone()));

    lab.purge(&successor, OLD).await;

    assert_eq!(lab.redirect(OLD).await, None);
}

#[tokio::test]
async fn a_redirect_that_outlived_its_name_being_taken_ends_with_the_group_that_took_it() {
    let lab = Lab::new().await;
    lab.moved(OLD, NEW, &lab.bob).await;
    let OwnerRef::User(bob) = &lab.bob else { unreachable!() };
    let stuck = lab.refusing_deletes(".conf/index/repo-redirect/");
    let parent = acme(&lab.ctx).await;
    let _ = group::create(&stuck, "proj", None, bob.clone(), Some(&parent), Locale::En)
        .await
        .unwrap()
        .expect("the path is free");
    assert_eq!(lab.stored(OLD).await, Some(lab.uid.clone()));

    group::delete(&lab.ctx, OLD, Locale::En).await.unwrap();

    assert_eq!(lab.redirect(OLD).await, None);
}

/// The claim that stays opens nothing, and `fsck --apply` releases it later:
/// the redirect is there before and after.
#[tokio::test]
async fn a_former_name_that_couldnt_be_released_redirects_all_the_same() {
    let lab = Lab::new().await;
    let stuck = lab.refusing_deletes(".conf/index/repo-name/");
    lab.rename(&stuck, OLD, NEW, &lab.bob).await.unwrap_err();
    let backend = lab.ctx.backend.as_ref();
    let claim = settings::repo_name_claim(backend, &lab.ctx.cipher, OLD).await;
    assert_eq!(claim.unwrap(), Some(lab.uid.clone()));

    assert_eq!(lab.redirect(OLD).await, Some((lab.uid.clone(), NEW.to_string())));

    let former = settings::former_repo_name(backend, &lab.ctx.cipher, OLD.to_string()).await;
    let released = settings::release_former_repo_name(backend, &lab.ctx.cipher, &former.unwrap().unwrap()).await;
    assert_eq!(released.unwrap(), settings::FormerNameOutcome::Released);
    assert_eq!(lab.redirect(OLD).await, Some((lab.uid.clone(), NEW.to_string())));
}
