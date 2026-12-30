//! How long a personal access token lives: the default a new one gets, the
//! operator maximum (`[api] max_token_lifetime_days`) on creation, and
//! tokens stored before either keeping what they have.

use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::{
    DEFAULT_LIFETIME_DAYS, DEFAULT_MAX_LIFETIME_DAYS, Lifetime, LifetimeError, MAX_LIFETIME_DAYS,
};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::audit::format_unix_secs;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::account;
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// `[api] max_token_lifetime_days` as `max`; `None` is the key left out.
fn with_max(root: &Path, max_token_lifetime_days: Option<u32>) -> AppContext {
    AppContext {
        api_limits: ApiLimits::new(&ApiSection {
            max_token_lifetime_days,
            ..ApiSection::default()
        }),
        ..gitquarry_test_support::ctx(root)
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// alice's uid and her `alice/proj` as a git token's scope.
async fn alice(ctx: &AppContext) -> (Uid, BTreeMap<Uid, Permission>) {
    let owner = account(ctx, "alice", None).await.uid;
    let proj = gitquarry_core::domain::repo::create(ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    (owner, BTreeMap::from([(proj, Permission::Developer)]))
}

async fn create(
    ctx: &AppContext,
    owner: &Uid,
    scopes: &BTreeMap<Uid, Permission>,
    lifetime: Lifetime,
) -> anyhow::Result<(PersonalAccessToken, String)> {
    let grant = ApiGrant {
        scopes: [ApiScope::RepoRead].into_iter().collect(),
        ..ApiGrant::default()
    };
    Ok(
        gitquarry_test_support::token_made_as_admin(ctx, owner, "agent", scopes.clone(), grant, lifetime)
            .await?
            .unwrap(),
    )
}

/// `expires_at` lies `days` from a moment between `before` and now.
#[track_caller]
fn expires_in(token: &PersonalAccessToken, before: u64, days: u64) {
    let expires_at = token.expires_at.as_deref().expect("the token expires");
    let earliest = format_unix_secs(before + days * 86400);
    let latest = format_unix_secs(now() + days * 86400);
    assert!(
        earliest.as_str() <= expires_at && expires_at <= latest.as_str(),
        "{expires_at} not {days} days out"
    );
}

#[tokio::test]
async fn a_new_token_expires_after_the_default_lifetime() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (owner, scopes) = alice(&ctx).await;
    let before = now();

    let (api, _) = create(&ctx, &owner, &scopes, Lifetime::Default).await.unwrap();
    let (git, _) = domain::pat::create(&ctx, &owner, "laptop", scopes, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();

    for token in [&api, &git] {
        expires_in(token, before, u64::from(DEFAULT_LIFETIME_DAYS));
        let stored = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.expires_at, token.expires_at);
    }
}

async fn create_with(
    ctx: &AppContext,
    owner: &Uid,
    scopes: &BTreeMap<Uid, Permission>,
    scope: ApiScope,
    lifetime: Lifetime,
) -> anyhow::Result<PersonalAccessToken> {
    let grant = ApiGrant {
        scopes: BTreeSet::from([scope]),
        ..ApiGrant::default()
    };
    let made = gitquarry_test_support::token_made_as_admin(ctx, owner, "ops", scopes.clone(), grant, lifetime).await?;
    Ok(made.unwrap().0)
}

/// Whatever the operator maximum, lifted too, a token that administers the
/// instance or a repo gets no more than the maximum of its kind.
#[tokio::test]
async fn a_token_that_administers_something_is_held_to_a_shorter_maximum() {
    for (max, admin, sensitive) in [(None, 30, 90), (Some(0), 30, 90), (Some(60), 30, 60), (Some(7), 7, 7)] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = with_max(dir.path(), max);
        let (owner, repos) = alice(&ctx).await;
        for (scope, longest) in [
            (ApiScope::AdminRead, admin),
            (ApiScope::AdminWrite, admin),
            (ApiScope::RepoAdmin, sensitive),
        ] {
            for (lifetime, days) in [(Lifetime::Default, longest.min(30)), (Lifetime::Days(longest), longest)] {
                let before = now();
                let token = create_with(&ctx, &owner, &repos, scope, lifetime).await.unwrap();
                expires_in(&token, before, u64::from(days));
            }
            for lifetime in [Lifetime::Days(longest + 1), Lifetime::NoExpiry] {
                let refused = create_with(&ctx, &owner, &repos, scope, lifetime).await.unwrap_err();
                assert!(
                    refused.to_string().contains(&format!("at most {longest} days")),
                    "{max:?} {scope:?} {lifetime:?}: {refused}"
                );
            }
        }
        let listed = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &owner)
            .await
            .unwrap();
        assert_eq!(listed.len(), 6, "a refused token is never stored");
    }
}

#[tokio::test]
async fn without_an_operator_maximum_any_lifetime_up_to_the_ceiling_or_none_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = with_max(dir.path(), Some(0));
    let (owner, scopes) = alice(&ctx).await;
    let before = now();

    let (long, _) = create(&ctx, &owner, &scopes, Lifetime::Days(MAX_LIFETIME_DAYS))
        .await
        .unwrap();
    expires_in(&long, before, u64::from(MAX_LIFETIME_DAYS));
    let (forever, _) = create(&ctx, &owner, &scopes, Lifetime::NoExpiry).await.unwrap();
    assert_eq!(forever.expires_at, None);

    let past = create(&ctx, &owner, &scopes, Lifetime::Days(MAX_LIFETIME_DAYS + 1))
        .await
        .unwrap_err();
    assert_eq!(
        past.downcast_ref::<LifetimeError>(),
        Some(&LifetimeError::AboveMax {
            requested: MAX_LIFETIME_DAYS + 1,
            max: MAX_LIFETIME_DAYS
        })
    );
    let zero = create(&ctx, &owner, &scopes, Lifetime::Days(0)).await.unwrap_err();
    assert_eq!(zero.downcast_ref::<LifetimeError>(), Some(&LifetimeError::ZeroDays));
}

#[tokio::test]
async fn the_operator_maximum_bounds_creation_and_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = with_max(dir.path(), Some(30));
    let (owner, scopes) = alice(&ctx).await;
    let before = now();

    let (default, _) = create(&ctx, &owner, &scopes, Lifetime::Default).await.unwrap();
    expires_in(&default, before, 30);
    let (max, _) = create(&ctx, &owner, &scopes, Lifetime::Days(30)).await.unwrap();
    expires_in(&max, before, 30);

    let above = create(&ctx, &owner, &scopes, Lifetime::Days(31)).await.unwrap_err();
    assert_eq!(
        above.downcast_ref::<LifetimeError>(),
        Some(&LifetimeError::AboveMax { requested: 31, max: 30 })
    );
    assert!(above.to_string().contains("at most 30 days"), "{above}");
    let forever = domain::pat::create(&ctx, &owner, "laptop", scopes.clone(), Lifetime::NoExpiry)
        .await
        .unwrap_err();
    assert_eq!(
        forever.downcast_ref::<LifetimeError>(),
        Some(&LifetimeError::ExpiryRequired { max: 30 })
    );

    let listed = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &owner)
        .await
        .unwrap();
    assert_eq!(listed.len(), 2, "a refused token is never stored");
}

/// With `[api] max_token_lifetime_days` left out, a year bounds creation:
/// the default stays 90 days, and no token is made without an expiry.
#[tokio::test]
async fn an_absent_maximum_bounds_creation_by_a_year() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = with_max(dir.path(), None);
    let (owner, scopes) = alice(&ctx).await;
    let before = now();

    let (default, _) = create(&ctx, &owner, &scopes, Lifetime::Default).await.unwrap();
    expires_in(&default, before, u64::from(DEFAULT_LIFETIME_DAYS));
    let (year, _) = create(&ctx, &owner, &scopes, Lifetime::Days(DEFAULT_MAX_LIFETIME_DAYS))
        .await
        .unwrap();
    expires_in(&year, before, u64::from(DEFAULT_MAX_LIFETIME_DAYS));

    let above = create(&ctx, &owner, &scopes, Lifetime::Days(DEFAULT_MAX_LIFETIME_DAYS + 1))
        .await
        .unwrap_err();
    assert_eq!(
        above.downcast_ref::<LifetimeError>(),
        Some(&LifetimeError::AboveMax {
            requested: DEFAULT_MAX_LIFETIME_DAYS + 1,
            max: DEFAULT_MAX_LIFETIME_DAYS
        })
    );
    let forever = create(&ctx, &owner, &scopes, Lifetime::NoExpiry).await.unwrap_err();
    assert_eq!(
        forever.downcast_ref::<LifetimeError>(),
        Some(&LifetimeError::ExpiryRequired {
            max: DEFAULT_MAX_LIFETIME_DAYS
        })
    );
}

/// A maximum set after a token was stored applies to the next creation or
/// renewal, never to authentication: an old token without an expiry keeps
/// working, under an explicit maximum or the one an absent key gives.
#[tokio::test]
async fn a_token_without_an_expiry_still_authenticates_under_a_later_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let secret = {
        let ctx = with_max(dir.path(), Some(0));
        let (owner, scopes) = alice(&ctx).await;
        let (token, secret) = domain::pat::create(&ctx, &owner, "old", scopes, Lifetime::NoExpiry)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token.expires_at, None);
        secret
    };

    for max in [Some(30), None] {
        let ctx = with_max(dir.path(), max);
        let token = access::resolve_by_secret(ctx.backend().as_ref(), &ctx.cipher, &secret)
            .await
            .unwrap()
            .expect("the old token still resolves");
        assert_eq!(token.expires_at, None, "{max:?}");
    }
}

#[tokio::test]
async fn an_expired_token_no_longer_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (owner, scopes) = alice(&ctx).await;
    let (token, secret) = create(&ctx, &owner, &scopes, Lifetime::Days(1)).await.unwrap();
    let (stored, etag) = PersonalAccessToken::get(ctx.backend().as_ref(), &ctx.cipher, token.uid.as_str())
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.expires_at = Some(format_unix_secs(now() - 1));
    let _ = stored
        .put(ctx.backend().as_ref(), &ctx.cipher, etag.as_deref())
        .await
        .unwrap();

    let resolved = access::resolve_by_secret(ctx.backend().as_ref(), &ctx.cipher, &secret)
        .await
        .unwrap();
    assert!(resolved.is_none());
}
