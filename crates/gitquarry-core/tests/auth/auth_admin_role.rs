//! What taking the instance admin role off somebody does to their tokens, and that
//! none of those over the instance is there when they get it back; and what giving it
//! takes off the older ones that `repo:admin` lets create repos anywhere.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{
    self, Edit, EditOutcome, Edited, Lifetime, RoleTokens, TokenRefusal, Widening,
};
use gitquarry_core::auth::domain::user::{self, AdminTokensKept};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CreateIn, Level, Permissions, Subject};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::{Undeletable, refusing_deletes};
use gitquarry_test_support::{account, namespaces::owned_repo, set_admin, stored_by_names};
use s3db::{Collection, Entity};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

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
    let (changed, set) = role_tokens(ctx, username, on).await;
    (changed.revoked.into_iter().map(|token| token.uid).collect(), set)
}

async fn role_tokens(ctx: &AppContext, username: &str, on: bool) -> (RoleTokens, anyhow::Result<()>) {
    let mut changed = RoleTokens::default();
    let set = user::set_admin(ctx, username, on, &mut changed, Locale::En).await;
    (changed, set)
}

/// A `repo:admin` token of `owner`'s as releases up to 0.8.0 left everybody's.
async fn old_repo_admin(ctx: &AppContext, owner: &Uid, repo: &Uid) -> PersonalAccessToken {
    let token = made(ctx, owner, repo, older(&[ApiScope::RepoAdmin])).await;
    stored_by_names(ctx.backend().as_ref(), &ctx.cipher, &token.uid, &[ApiScope::RepoAdmin]).await;
    stored(ctx, &token).await.unwrap()
}

/// What `repo:admin` holds but the creation of repos.
fn without_creation() -> ApiGrant {
    let mut grant = older(&[ApiScope::RepoAdmin]).translated().into_owned();
    grant.create_in = None;
    grant.permissions.remove(&Subject::RepoCreate);
    grant
}

fn uids(edited: &[Edited]) -> Vec<&Uid> {
    edited.iter().map(|edited| &edited.after.uid).collect()
}

/// Another process on `ctx`'s bucket, which it sees as `wrapped` does.
fn behind(ctx: &AppContext, dir: &Path, wrapped: impl FnOnce(Arc<dyn Backend>) -> Arc<dyn Backend>) -> AppContext {
    AppContext {
        backend: wrapped(Arc::clone(&ctx.backend)),
        cipher: Arc::clone(&ctx.cipher),
        ..gitquarry_test_support::ctx(&dir.join("elsewhere"))
    }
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
/// anywhere, which would start to work the day its owner is made an admin.
#[tokio::test]
async fn becoming_an_admin_takes_only_the_creation_of_repos_off_older_repo_admin_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    let app = owned_repo(&ctx, "alice/app").await.uid;
    let by_names = old_repo_admin(&ctx, &alice, &app).await;
    // As the migration of the tokens stored by names leaves it.
    let mut by_permissions = old_repo_admin(&ctx, &alice, &app).await;
    let (_, etag) = PersonalAccessToken::get(ctx.backend().as_ref(), &ctx.cipher, by_permissions.uid.as_str())
        .await
        .unwrap();
    by_permissions.api = Some(older(&[ApiScope::RepoAdmin]).translated().into_owned());
    let put = by_permissions
        .put(ctx.backend().as_ref(), &ctx.cipher, etag.as_deref())
        .await;
    assert_eq!(put.unwrap(), Cas::Ok);
    let of_bob = old_repo_admin(&ctx, &bob, &app).await;
    let in_own = made(&ctx, &alice, &app, creates(CreateIn::Own)).await;

    let (changed, set) = role_tokens(&ctx, "alice", true).await;

    set.unwrap();
    assert!(is_admin(&ctx, "alice").await);
    assert!(changed.revoked.is_empty(), "{:?}", changed.revoked);
    let narrowed: BTreeSet<_> = uids(&changed.narrowed).into_iter().collect();
    assert_eq!(narrowed, BTreeSet::from([&by_names.uid, &by_permissions.uid]));
    for edited in &changed.narrowed {
        let told = edited.changes();
        assert!(told.contains(&"create_in: instance -> none".to_string()), "{told:?}");
        assert!(!edited.widens());
    }
    for before in [&by_names, &by_permissions] {
        let after = stored(&ctx, before).await.unwrap();
        assert_eq!(after.api, Some(without_creation()));
        assert_eq!(
            (after.token_hash, after.scopes, after.expires_at),
            (
                before.token_hash.clone(),
                before.scopes.clone(),
                before.expires_at.clone()
            )
        );
    }
    for untouched in [&of_bob, &in_own] {
        assert_eq!(stored(&ctx, untouched).await.unwrap().api, untouched.api);
    }

    // One made as an admin was asked for as such.
    let anywhere = made(&ctx, &alice, &app, older(&[ApiScope::RepoAdmin])).await;
    let (changed, set) = role_tokens(&ctx, "alice", true).await;
    set.unwrap();
    assert!(changed.is_empty(), "{changed:?}");
    assert_eq!(role(&ctx, "alice", false).await.0, BTreeSet::from([anywhere.uid]));
}

#[tokio::test]
async fn nobody_becomes_an_admin_while_an_older_token_would_create_repos_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let app = owned_repo(&ctx, "alice/app").await.uid;
    let token = old_repo_admin(&ctx, &alice, &app).await;

    let contested = behind(&ctx, dir.path(), |bucket| Undeletable::contested(bucket, ".conf/pat/"));
    let failing = behind(&ctx, dir.path(), |bucket| Undeletable::failing(bucket, ".conf/pat/"));
    for bucket in [&contested, &failing] {
        let (changed, set) = role_tokens(bucket, "alice", true).await;
        let error = set.unwrap_err();
        assert!(error.is::<AdminTokensKept>(), "{error:#}");
        assert!(changed.is_empty(), "{changed:?}");
        assert!(!is_admin(&ctx, "alice").await);
    }

    // Written, with the answer lost: it is told of all the same.
    let unanswered = behind(&ctx, dir.path(), |bucket| Undeletable::unanswered(bucket, ".conf/pat/"));
    let (changed, set) = role_tokens(&unanswered, "alice", true).await;
    set.unwrap();
    assert_eq!(uids(&changed.narrowed), [&token.uid]);
    assert!(is_admin(&ctx, "alice").await);
    assert_eq!(stored(&ctx, &token).await.unwrap().api, Some(without_creation()));
}

/// Every use of a token writes it.
#[tokio::test]
async fn a_token_written_while_its_owner_is_made_an_admin_loses_the_creation_all_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let app = owned_repo(&ctx, "alice/app").await.uid;
    let token = old_repo_admin(&ctx, &alice, &app).await;
    let key = PersonalAccessToken::COLLECTION.key(token.uid.as_str()).unwrap();
    let (elsewhere, uid) = (behind(&ctx, dir.path(), |bucket| bucket), token.uid.clone());
    let used = async move {
        let backend = elsewhere.backend();
        let read = PersonalAccessToken::get(backend.as_ref(), &elsewhere.cipher, uid.as_str()).await;
        let (used, etag) = read.unwrap();
        let mut used = used.unwrap();
        used.last_used_at = Some("just now".to_string());
        let put = used.put(backend.as_ref(), &elsewhere.cipher, etag.as_deref()).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    };
    let racing = behind(&ctx, dir.path(), |bucket| {
        Arc::new(Interrupted::new(bucket, Before::Put, key, used))
    });

    let (changed, set) = role_tokens(&racing, "alice", true).await;

    set.unwrap();
    assert_eq!(uids(&changed.narrowed), [&token.uid]);
    let after = stored(&ctx, &token).await.unwrap();
    assert_eq!(after.last_used_at.as_deref(), Some("just now"));
    assert_eq!(after.api, Some(without_creation()));
}

/// A request that began before knows its token as it was, and would give another one
/// what it has lost since.
#[tokio::test]
async fn a_token_read_before_its_owner_was_an_admin_gives_no_creation_of_repos_afterwards() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let app = owned_repo(&ctx, "alice/app").await.uid;
    let both = [ApiScope::RepoAdmin, ApiScope::AccountWrite];
    let caller = made(&ctx, &alice, &app, older(&both)).await;
    stored_by_names(ctx.backend().as_ref(), &ctx.cipher, &caller.uid, &both).await;
    let caller = stored(&ctx, &caller).await.unwrap();
    let other = made(&ctx, &alice, &app, older(&[ApiScope::RepoRead])).await;
    role(&ctx, "alice", true).await.1.unwrap();

    let widen = Edit {
        permissions: Some(BTreeSet::from([ApiScope::RepoAdmin]).into()),
        ..Edit::default()
    };
    let by = Widening::ByToken(&caller);
    let edited = pat::edit(&ctx, &alice, other.uid.as_str(), &widen, by).await.unwrap();

    assert!(matches!(edited, EditOutcome::Denied(TokenRefusal::Reach)), "{edited:?}");
    assert_eq!(stored(&ctx, &other).await.unwrap().api, other.api);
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
