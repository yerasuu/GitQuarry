//! What taking the instance admin role off somebody does to their tokens, and that
//! none of those over the instance is there when they get it back.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::domain::user::{self, AdminTokensKept};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CreateIn, Level, Permissions, Subject};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::refusing_deletes;
use gitquarry_test_support::{account, namespaces::owned_repo, set_admin, stored_by_names};
use s3db::{Collection, Entity};
use std::collections::{BTreeMap, BTreeSet};

fn older(scopes: &[ApiScope]) -> ApiGrant {
    ApiGrant {
        scopes: scopes.iter().copied().collect(),
        ..ApiGrant::default()
    }
}

fn reads_users_and_code() -> ApiGrant {
    let levels = BTreeMap::from([(Subject::Contents, Level::Read), (Subject::AdminUsers, Level::Read)]);
    Permissions {
        levels,
        ..Permissions::default()
    }
    .into()
}

fn creates(create_in: CreateIn) -> ApiGrant {
    let levels = BTreeMap::from([(Subject::RepoCreate, Level::Write)]);
    Permissions {
        levels,
        create_in: Some(create_in),
        adds_created: true,
        ..Permissions::default()
    }
    .into()
}

async fn made(ctx: &AppContext, owner: &Uid, repo: &Uid, grant: ApiGrant) -> PersonalAccessToken {
    let repos = BTreeMap::from([(repo.clone(), Permission::Owner)]);
    let made = pat::create_api(ctx, owner, "agent", repos, grant, Lifetime::Default).await;
    made.unwrap().unwrap().0
}

async fn stored(ctx: &AppContext, token: &PersonalAccessToken) -> Option<PersonalAccessToken> {
    access::get_pat(ctx.latest_backend().as_ref(), &ctx.cipher, token.uid.as_str())
        .await
        .unwrap()
}

async fn is_admin(ctx: &AppContext, username: &str) -> bool {
    let read = access::get_user(ctx.latest_backend().as_ref(), &ctx.cipher, username).await;
    read.unwrap().0.unwrap().is_admin
}

/// The uids of the tokens it revoked, with how it ended.
async fn role(ctx: &AppContext, username: &str, on: bool) -> (BTreeSet<Uid>, anyhow::Result<()>) {
    let mut revoked = Vec::new();
    let set = user::set_admin(ctx, username, on, &mut revoked, Locale::En).await;
    (revoked.into_iter().map(|token| token.uid).collect(), set)
}

#[tokio::test]
async fn an_admin_who_stops_being_one_loses_every_token_over_the_instance_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let root = account(&ctx, "root", None).await.uid;
    let app = owned_repo(&ctx, "alice/app").await.uid;
    for name in ["alice", "root"] {
        role(&ctx, name, true).await.1.unwrap();
    }
    let by_permission = made(&ctx, &alice, &app, reads_users_and_code()).await;
    let by_scope = made(&ctx, &alice, &app, older(&[ApiScope::AdminWrite, ApiScope::RepoRead])).await;
    let unlisted = made(&ctx, &alice, &app, older(&[ApiScope::AdminRead])).await;
    // As a write of the index that was lost leaves it.
    let index = Collection::new_owned(format!(".conf/index/pat-owner/{alice}")).without_history();
    index
        .delete(ctx.backend().as_ref(), &ctx.cipher, unlisted.uid.as_str())
        .await
        .unwrap();
    let listed = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &alice).await;
    assert_eq!(listed.unwrap().len(), 2);
    let anywhere = made(&ctx, &alice, &app, creates(CreateIn::Instance)).await;
    let by_repo_admin = made(&ctx, &alice, &app, older(&[ApiScope::RepoAdmin])).await;
    let as_stored_before = made(&ctx, &alice, &app, older(&[ApiScope::RepoAdmin])).await;
    let backend = ctx.backend();
    stored_by_names(
        backend.as_ref(),
        &ctx.cipher,
        &as_stored_before.uid,
        &[ApiScope::RepoAdmin],
    )
    .await;
    let in_own = made(&ctx, &alice, &app, creates(CreateIn::Own)).await;
    let ordinary = made(&ctx, &alice, &app, older(&[ApiScope::RepoWrite])).await;
    let of_root = made(&ctx, &root, &app, reads_users_and_code()).await;

    // Saying again that they are one takes nothing from them.
    let (revoked, set) = role(&ctx, "alice", true).await;
    set.unwrap();
    assert!(revoked.is_empty(), "{revoked:?}");

    let (revoked, set) = role(&ctx, "alice", false).await;
    set.unwrap();
    let gone = [
        &by_permission,
        &by_scope,
        &unlisted,
        &anywhere,
        &by_repo_admin,
        &as_stored_before,
    ];
    assert_eq!(revoked, gone.iter().map(|token| token.uid.clone()).collect());
    assert!(!is_admin(&ctx, "alice").await);

    let (revoked, set) = role(&ctx, "alice", false).await;
    set.unwrap();
    assert!(revoked.is_empty() && !is_admin(&ctx, "alice").await, "{revoked:?}");

    role(&ctx, "alice", true).await.1.unwrap();
    for token in gone {
        assert!(stored(&ctx, token).await.is_none());
    }
    for token in [&in_own, &ordinary, &of_root] {
        assert!(stored(&ctx, token).await.is_some());
    }
}

#[tokio::test]
async fn nobody_is_an_admin_again_before_the_tokens_left_from_the_last_time_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let app = owned_repo(&ctx, "alice/app").await.uid;
    role(&ctx, "alice", true).await.1.unwrap();
    let token = made(&ctx, &alice, &app, reads_users_and_code()).await;
    let refusing = refusing_deletes(gitquarry_test_support::ctx(dir.path()), ".conf/pat/");

    // The role goes even so, and with it all the token could do over the instance.
    for on in [false, false, true, true] {
        let (revoked, set) = role(&refusing, "alice", on).await;
        let error = set.unwrap_err();
        assert!(error.is::<AdminTokensKept>(), "{on}: {error:#}");
        assert!(revoked.is_empty(), "{on}: {revoked:?}");
        assert!(!is_admin(&ctx, "alice").await, "{on}");
        assert!(stored(&ctx, &token).await.is_some());
    }

    let (revoked, set) = role(&ctx, "alice", true).await;
    set.unwrap();
    assert_eq!(revoked, BTreeSet::from([token.uid.clone()]));
    assert!(is_admin(&ctx, "alice").await);
    assert!(stored(&ctx, &token).await.is_none());
}

/// Releases up to 0.8.0 let everybody's `repo:admin` token say that it creates
/// anywhere, so having one is no sign of a role taken off.
#[tokio::test]
async fn becoming_an_admin_costs_nobody_their_older_repo_admin_token() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let app = owned_repo(&ctx, "alice/app").await.uid;
    let token = made(&ctx, &alice, &app, older(&[ApiScope::RepoAdmin])).await;
    stored_by_names(ctx.backend().as_ref(), &ctx.cipher, &token.uid, &[ApiScope::RepoAdmin]).await;

    let (revoked, set) = role(&ctx, "alice", true).await;
    set.unwrap();
    assert!(revoked.is_empty(), "{revoked:?}");

    let (revoked, set) = role(&ctx, "alice", false).await;
    set.unwrap();
    assert_eq!(revoked, BTreeSet::from([token.uid]));
}

/// As an earlier version left it, or a request that was making the token while the
/// role was taken off.
#[tokio::test]
async fn a_token_over_the_instance_of_somebody_who_is_no_admin_goes_when_they_become_one() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let app = owned_repo(&ctx, "alice/app").await.uid;
    set_admin(&ctx, "alice", true).await;
    let token = made(&ctx, &alice, &app, reads_users_and_code()).await;
    let anywhere = made(&ctx, &alice, &app, creates(CreateIn::Instance)).await;
    set_admin(&ctx, "alice", false).await;
    let damaged = PersonalAccessToken::COLLECTION.key(Uid::new().as_str()).unwrap();
    let put = ctx.backend().put_cas(&damaged, b"not a token".to_vec(), None).await;
    assert_eq!(put.unwrap(), Cas::Ok);

    let (revoked, set) = role(&ctx, "alice", true).await;

    set.unwrap();
    assert_eq!(revoked, BTreeSet::from([token.uid.clone(), anywhere.uid.clone()]));
    assert!(is_admin(&ctx, "alice").await);
    assert!(stored(&ctx, &token).await.is_none() && stored(&ctx, &anywhere).await.is_none());
}
