//! [`PersonalAccessToken`] create/edit/revoke — mirrors
//! `gitquarry-federation`'s `domain::token` module as closely as the two
//! entities' shapes allow. See [`crate::domain::repo`]'s doc comment for
//! the `domain`/`web` boundary this follows: transport-agnostic,
//! `anyhow::Result`, no CSRF/session concerns, and nothing audited by itself:
//! the caller does with [`record_created`], [`record_edited`],
//! [`record_renewed`] and [`record_revoked`], naming who confirmed it. Repo names are never
//! resolved here — the caller (a web handler) resolves them to uids first,
//! same convention federation's own `domain::token::create` follows.

mod archived;
mod edit;
mod expired;
mod owner;
mod places;
mod room;
mod trail;

pub use archived::{ArchivedTraces, CopiesPurged, RevokedToken, Skipped, TokenKind};
pub(crate) use edit::path_covers;
pub use edit::{
    Edit, EditError, EditOutcome, Edited, EditedBy, TokenRefusal, Widening, covers, covers_with_groups, edit,
    edit_confirmed, preview_edit,
};
use edit::{hold_to, lasts_longer};
pub use expired::{EXPIRED_KEPT_DAYS, run_periodic_sweep, sweep_expired};
pub use places::{MAX_PLACES_PER_TOKEN, Selection, candidate_repos, place_name, place_named};
pub use room::{MAX_TOKENS_PER_ACCOUNT, TooManyTokens};
pub use trail::{record_created, record_edited, record_renewed, record_revoked};

use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{ApiGrant, Permission, PersonalAccessToken, PersonalAccessTokenIndexes};
use crate::auth::revoked_tokens::{self, HashedToken};
use crate::auth::token_permissions::{CreateIn, Risk, Subject, Within, newly_unavailable};
use crate::storage::Cas;
use crate::storage::audit::format_unix_secs;
use crate::storage::token_audit;
use crate::storage::uid::Uid;
use crate::unwritten::Unwritten;
use crate::validate;
use anyhow::{Context, Result};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::{Backend, Cipher, Entity, txn};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Keeps one token record small; a monorepo agent needing more subtrees
/// than this on one repo is better served by the whole repo.
const MAX_PATHS_PER_REPO: usize = 64;

/// What [`Lifetime::Default`] gives a new or renewed token, unless the
/// operator maximum is lower.
pub use gitquarry_wire::token_limits::DEFAULT_LIFETIME_DAYS;

/// What [`Lifetime::Default`] gives a new or renewed token whose permissions
/// are above [`Risk::Normal`], unless the maximum of its risk is lower.
pub const RISK_DEFAULT_LIFETIME_DAYS: u32 = 30;

/// The maximum of a [`Risk::Sensitive`] token when `[api]
/// max_sensitive_token_lifetime_days` is absent, unless the operator maximum
/// is lower.
pub const DEFAULT_SENSITIVE_MAX_LIFETIME_DAYS: u32 = 90;

/// The maximum of a [`Risk::Administration`] token when `[api]
/// max_admin_token_lifetime_days` is absent, unless that of a sensitive one is
/// lower.
pub const DEFAULT_ADMIN_MAX_LIFETIME_DAYS: u32 = 30;

/// The operator maximum when `[api] max_token_lifetime_days` is absent; an
/// explicit `0` lifts it. A token can only be minted without an expiry by
/// an operator who opted out, so a leaked one isn't valid forever by
/// default (CWE-613).
pub const DEFAULT_MAX_LIFETIME_DAYS: u32 = 365;

/// The longest lifetime anyone may ask for, and so the highest value
/// `[api] max_token_lifetime_days` takes. It keeps `expires_at` a
/// four-digit year, which the lexicographic expiry check relies on.
pub const MAX_LIFETIME_DAYS: u32 = 3650;

/// How long a token asked for at creation lives, checked by
/// [`Lifetime::days_for`] against the maximum of what it can do
/// ([`max_days`]). The maximum applies when a token is created, renewed or
/// given an expiry, never when one authenticates: a token stored before it was
/// set keeps the expiry it has, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    /// [`DEFAULT_LIFETIME_DAYS`], or [`RISK_DEFAULT_LIFETIME_DAYS`] above
    /// [`Risk::Normal`]; the maximum when that is lower.
    Default,
    Days(u32),
    /// Only while the operator sets no maximum, and never above
    /// [`Risk::Normal`].
    NoExpiry,
}

/// Why [`create`] or [`create_api`] refuse what a token was asked to cover,
/// typed so a caller can word it for its user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantError {
    NoRepoScope,
    NoApiScope,
    NoRepoForScope,
    PathRepoNotNamed,
    PathCount {
        max: usize,
    },
    RootPath,
    /// A place that is no group its owner is in, nor their personal namespace.
    UnknownPlace,
    PlaceCount {
        max: usize,
    },
    /// A ceiling that lets the token read nothing in a place.
    PlaceCeiling,
    /// The same on a repo.
    RepoCeiling,
    /// A group with a lower ceiling than one it is inside.
    LowerInside,
    /// A path list for a repo in a place of the token's, which reads as if it
    /// reached all of it.
    PathRepoInPlace,
    /// Making repos, and nowhere to make them.
    NoPlaceToCreate,
    /// A permission on groups or packages, and none it is held over.
    NoPlaceHeld,
    /// A place to make repos in that is no group its owner owns, nor their
    /// personal namespace.
    UnknownPlaceToCreate,
    /// A permission over the instance, or making repos in any namespace, for the
    /// token of somebody who isn't an instance admin. It would do nothing now,
    /// and everything it says from the moment its owner was made one, who may no
    /// longer know that it is there.
    OwnerNotAdmin,
    /// A permission of this name that no token can be given
    /// ([`Entry::available`](crate::auth::token_permissions::Entry::available)).
    Unavailable(&'static str),
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GrantError::Unavailable(name) => {
                write!(f, "no token can be given `{name}` yet: no request uses it")
            }
            GrantError::NoRepoScope => write!(f, "a token needs at least one repo scope"),
            GrantError::UnknownPlace => write!(
                f,
                "a token only reaches groups its owner is a member of and their own personal namespace"
            ),
            GrantError::PlaceCount { max } => write!(f, "a token names at most {max} groups and namespaces"),
            GrantError::PlaceCeiling => write!(f, "the ceiling on a group or namespace is reporter at least"),
            GrantError::RepoCeiling => write!(f, "the ceiling on a repo is reporter at least"),
            GrantError::LowerInside => write!(
                f,
                "a group inside another one the token names can't have a lower ceiling than that one"
            ),
            GrantError::PathRepoInPlace => write!(
                f,
                "a path list can't be given for a repo in a group or namespace the token names"
            ),
            GrantError::NoPlaceToCreate => {
                write!(f, "a token that makes repos needs at least one place to make them in")
            }
            GrantError::NoPlaceHeld => write!(
                f,
                "a permission on groups or packages needs at least one place it is held over"
            ),
            GrantError::UnknownPlaceToCreate => write!(
                f,
                "a token only makes repos in groups its owner owns and in their own personal namespace"
            ),
            GrantError::OwnerNotAdmin => write!(
                f,
                "only the token of an instance admin may have permissions over the instance or create repos in any \
                 namespace"
            ),
            GrantError::NoApiScope => write!(f, "an API token needs at least one permission"),
            GrantError::NoRepoForScope => write!(
                f,
                "a token with permissions on repos needs at least one repo, group or personal namespace"
            ),
            GrantError::PathRepoNotNamed => write!(f, "a path list names a repo the token does not"),
            GrantError::PathCount { max } => write!(f, "a repo's path list needs 1 to {max} paths"),
            GrantError::RootPath => write!(
                f,
                "a path list can't hold the repo root; leave the repo out of it instead"
            ),
        }
    }
}

impl std::error::Error for GrantError {}

/// Why a [`Lifetime`] is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifetimeError {
    ZeroDays,
    /// More days than `max`: the operator maximum, else [`MAX_LIFETIME_DAYS`].
    AboveMax {
        requested: u32,
        max: u32,
    },
    /// No expiry, with an operator maximum of `max` days.
    ExpiryRequired {
        max: u32,
    },
    /// More days than `max`, or no expiry, for a token whose permissions are
    /// above [`Risk::Normal`].
    AboveRiskMax {
        max: u32,
    },
}

impl fmt::Display for LifetimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LifetimeError::ZeroDays => write!(f, "a token lives at least 1 day"),
            LifetimeError::AboveMax { requested, max } => {
                write!(f, "a token lives at most {max} days on this instance, not {requested}")
            }
            LifetimeError::ExpiryRequired { max } => {
                write!(f, "a token must expire on this instance, within {max} days")
            }
            LifetimeError::AboveRiskMax { max } => write!(
                f,
                "a token with permissions like these lives at most {max} days on this instance"
            ),
        }
    }
}

impl std::error::Error for LifetimeError {}

impl Lifetime {
    /// The days this lifetime gives a token of [`Risk::Normal`], or one of
    /// federation's, under the operator maximum `max` (`None`: no maximum);
    /// `Ok(None)` is no expiry.
    ///
    /// # Errors
    ///
    /// [`LifetimeError`] for zero days, more than the maximum, or no expiry
    /// under a maximum.
    pub fn days(self, max: Option<u32>) -> Result<Option<u32>, LifetimeError> {
        match self {
            Lifetime::Default => bounded_days(None, max).map(Some),
            Lifetime::Days(days) => bounded_days(Some(days), max).map(Some),
            Lifetime::NoExpiry if max.is_some() => Err(LifetimeError::ExpiryRequired { max: ceiling(max) }),
            Lifetime::NoExpiry => Ok(None),
        }
    }

    /// [`Lifetime::days`] for a token with `api` on `ctx`, by the maximum of
    /// its risk ([`max_days`]).
    ///
    /// # Errors
    ///
    /// Those of [`Lifetime::days`], and [`LifetimeError::AboveRiskMax`].
    pub fn days_for(self, ctx: &AppContext, api: Option<&ApiGrant>) -> Result<Option<u32>, LifetimeError> {
        match self {
            Lifetime::Default => days_within(ctx, api, None).map(Some),
            Lifetime::Days(days) => days_within(ctx, api, Some(days)).map(Some),
            Lifetime::NoExpiry => match risk_max_days(ctx, api) {
                Some(max) => Err(LifetimeError::AboveRiskMax { max }),
                None => self.days(ctx.api_limits.max_token_lifetime_days()),
            },
        }
    }

    /// The `expires_at` a token with `api` given this lifetime now gets on
    /// `ctx`.
    ///
    /// # Errors
    ///
    /// Those of [`Lifetime::days_for`].
    pub fn expires_at(self, ctx: &AppContext, api: Option<&ApiGrant>) -> Result<Option<String>, LifetimeError> {
        Ok(self.days_for(ctx, api)?.map(expiry_after))
    }
}

/// The most days a token with `api` (`None`: a git one) may be given on `ctx`,
/// and may renew itself for since it was created; `None` where nothing bounds
/// it, which is only at [`Risk::Normal`].
pub fn max_days(ctx: &AppContext, api: Option<&ApiGrant>) -> Option<u32> {
    let risk = api.map_or(Risk::Normal, ApiGrant::risk);
    ctx.api_limits.max_token_lifetime_days_for(risk)
}

/// [`max_days`] of a token whose permissions are above [`Risk::Normal`].
fn risk_max_days(ctx: &AppContext, api: Option<&ApiGrant>) -> Option<u32> {
    api.filter(|api| api.risk() > Risk::Normal)
        .and_then(|api| max_days(ctx, Some(api)))
}

/// `requested` days (`None`: the default) for a token with `api`, within its
/// maximum.
fn days_within(ctx: &AppContext, api: Option<&ApiGrant>, requested: Option<u32>) -> Result<u32, LifetimeError> {
    let Some(max) = risk_max_days(ctx, api) else {
        return bounded_days(requested, ctx.api_limits.max_token_lifetime_days());
    };
    match requested {
        None => Ok(RISK_DEFAULT_LIFETIME_DAYS.min(max)),
        Some(0) => Err(LifetimeError::ZeroDays),
        Some(days) if days > max => Err(LifetimeError::AboveRiskMax { max }),
        Some(days) => Ok(days),
    }
}

fn ceiling(max: Option<u32>) -> u32 {
    max.map_or(MAX_LIFETIME_DAYS, |max| max.min(MAX_LIFETIME_DAYS))
}

/// `requested` days (`None`: the default) under the operator maximum `max`.
fn bounded_days(requested: Option<u32>, max: Option<u32>) -> Result<u32, LifetimeError> {
    let ceiling = ceiling(max);
    match requested {
        None => Ok(DEFAULT_LIFETIME_DAYS.min(ceiling)),
        Some(0) => Err(LifetimeError::ZeroDays),
        Some(requested) if requested > ceiling => Err(LifetimeError::AboveMax {
            requested,
            max: ceiling,
        }),
        Some(days) => Ok(days),
    }
}

fn expiry_after(days: u32) -> String {
    format_unix_secs(unix_secs() + u64::from(days) * 86400)
}

/// Creates a git-smart-HTTP token owned by `owner_uid`, scoped to `scopes`
/// (repo uid → `Permission` ceiling, already resolved by the caller) that
/// lives `lifetime`. Returns the stored record and the one-time plaintext
/// secret — the only moment it's ever available; only
/// `PersonalAccessToken::token_hash` survives past this call. `Ok(None)`
/// when nothing was made and trying again may work: a fresh-uid collision
/// (`Cas::Conflict`, vanishingly rare with 160 bits of randomness), or other
/// instances that kept taking the last room the account had. The entity write,
/// its `token_hash` index claim and its entry in the owner's index
/// land in one create-only [`txn::run`] batch. The token is refused by
/// `/_api/v1`; see [`create_api`].
///
/// # Errors
///
/// A [`GrantError`] for no repo scope, an invalid label, a
/// [`LifetimeError`] or [`TooManyTokens`] (downcast to tell); storage failures.
pub async fn create(
    ctx: &AppContext,
    owner_uid: &Uid,
    label: &str,
    scopes: BTreeMap<Uid, Permission>,
    lifetime: Lifetime,
) -> Result<Option<(PersonalAccessToken, String)>> {
    let selection = Selection {
        repos: scopes,
        ..Selection::default()
    };
    create_over(ctx, owner_uid, label, selection, None, lifetime).await
}

/// What [`create`] (`api` is `None`) and [`create_api`] refuse about what a
/// token covers, for a caller that shows the token before making it: all but
/// what takes reading its places, which only making it tells. Whether the owner
/// reaches the repos is not checked, here or there.
///
/// # Errors
///
/// A [`GrantError`], or an invalid path.
pub fn check_grant(selection: &Selection, api: Option<&ApiGrant>) -> Result<()> {
    if let Some(name) = api.and_then(|grant| newly_unavailable(None, grant)) {
        return Err(GrantError::Unavailable(name).into());
    }
    check_shape(selection, api)
}

/// [`check_grant`] but for which permissions can be given, which for a stored
/// token depends on those it already has.
fn check_shape(selection: &Selection, api: Option<&ApiGrant>) -> Result<()> {
    let Selection {
        repos: scopes,
        namespaces,
    } = selection;
    let nowhere = scopes.is_empty() && namespaces.is_empty();
    let Some(grant) = api else {
        if nowhere {
            return Err(GrantError::NoRepoScope.into());
        }
        return Ok(());
    };
    if grant.translated().permissions.is_empty() {
        return Err(GrantError::NoApiScope.into());
    }
    let refused = refused_creation(&grant.translated()).or_else(|| refused_places(&grant.translated()));
    if let Some(refused) = refused {
        return Err(refused.into());
    }
    if nowhere && grant.is_repo_bound() && !names_what_it_makes(&grant.translated()) {
        return Err(GrantError::NoRepoForScope.into());
    }
    for (repo_uid, paths) in &grant.paths {
        if !scopes.contains_key(repo_uid) {
            return Err(GrantError::PathRepoNotNamed.into());
        }
        if paths.is_empty() || paths.len() > MAX_PATHS_PER_REPO {
            return Err(GrantError::PathCount {
                max: MAX_PATHS_PER_REPO,
            }
            .into());
        }
        for path in paths {
            if path.is_empty() {
                return Err(GrantError::RootPath.into());
            }
            validate::validate_tree_path(path).map_err(Unwritten::from_check)?;
        }
    }
    Ok(())
}

fn refused_creation(grant: &ApiGrant) -> Option<GrantError> {
    if !grant.permissions.contains_key(&Subject::RepoCreate) {
        return None;
    }
    match &grant.create_in {
        None => Some(GrantError::NoPlaceToCreate),
        Some(CreateIn::Listed(places)) if places.is_empty() => Some(GrantError::NoPlaceToCreate),
        Some(CreateIn::Listed(places)) if places.len() > MAX_PLACES_PER_TOKEN => Some(GrantError::PlaceCount {
            max: MAX_PLACES_PER_TOKEN,
        }),
        Some(CreateIn::Instance | CreateIn::Own | CreateIn::Listed(_)) => None,
    }
}

fn refused_places(grant: &ApiGrant) -> Option<GrantError> {
    let held = [
        (Subject::Groups, &grant.groups),
        (Subject::Packages, &grant.packages_in),
    ];
    let mut held = held
        .into_iter()
        .filter(|(subject, _)| grant.permissions.contains_key(subject));
    held.find_map(|(_, places)| match places {
        None => Some(GrantError::NoPlaceHeld),
        Some(Within::Listed(places)) if places.is_empty() => Some(GrantError::NoPlaceHeld),
        Some(Within::Listed(places)) if places.len() > MAX_PLACES_PER_TOKEN => Some(GrantError::PlaceCount {
            max: MAX_PLACES_PER_TOKEN,
        }),
        Some(Within::Own | Within::Listed(_)) => None,
    })
}

/// Whether a token that names no repo gets some by itself, so that what it may
/// do on repos means something from the start. Not so for `repo:admin` alone,
/// which makes them only for an instance admin.
fn names_what_it_makes(grant: &ApiGrant) -> bool {
    let creates = grant.permissions.contains_key(&Subject::RepoCreate);
    creates && grant.adds_created && matches!(grant.create_in, Some(CreateIn::Own | CreateIn::Listed(_)))
}

/// [`create`] for a `/_api/v1` and `/_packages/*` token, which git-smart-HTTP
/// refuses, stored by permissions whichever way `grant` says them. `grant`
/// needs at least one scope or permission, `scopes` at least one repo
/// unless no scope is repo-bound (`packages:*` caps a namespace,
/// `account:*` and `admin:*` an account, not a repo) or the token names those it
/// makes with `repo:create`, and each of its path lists has to name a repo in `scopes` and
/// hold only non-root paths `validate::validate_tree_path` accepts: a path is matched against request paths by whole segments, so
/// anything else would either never match or match more than it says.
///
/// For an owner who isn't an instance admin, `repo:admin` comes without the
/// creation of repos it says for anybody ([`CreateIn::Instance`]).
///
/// # Errors
///
/// An invalid label or path, a [`GrantError`], a [`LifetimeError`] or
/// [`TooManyTokens`]; storage failures.
pub async fn create_api(
    ctx: &AppContext,
    owner_uid: &Uid,
    label: &str,
    scopes: BTreeMap<Uid, Permission>,
    grant: ApiGrant,
    lifetime: Lifetime,
) -> Result<Option<(PersonalAccessToken, String)>> {
    let selection = Selection {
        repos: scopes,
        ..Selection::default()
    };
    create_over(ctx, owner_uid, label, selection, Some(grant), lifetime).await
}

/// [`create`] (`api` is `None`) or [`create_api`] over places as well as repos.
/// Each place is a group the owner is a member of, or their own personal
/// namespace, and what the token has there follows both what the place holds and
/// what its owner can do in it.
///
/// Every token there is is made here, which is what holds an account to
/// [`MAX_TOKENS_PER_ACCOUNT`].
///
/// # Errors
///
/// As those two.
pub async fn create_over(
    ctx: &AppContext,
    owner_uid: &Uid,
    label: &str,
    selection: Selection,
    api: Option<ApiGrant>,
    lifetime: Lifetime,
) -> Result<Option<(PersonalAccessToken, String)>> {
    check_grant(&selection, api.as_ref())?;
    access::validate_pat_label(label).map_err(Unwritten::from_check)?;
    let expires_at = lifetime.expires_at(ctx, api.as_ref())?;

    let now = unix_secs();
    let mut token = PersonalAccessToken {
        uid: Uid::new(),
        owner_uid: owner_uid.clone(),
        label: label.to_string(),
        token_hash: String::new(),
        scopes: selection.repos,
        created_at: format_unix_secs(now),
        updated_at: None,
        expires_at,
        renewable_until: None,
        last_used_at: None,
        api: api.map(|grant| grant.translated().into_owned()),
        namespaces: selection.namespaces,
    };
    // Or it would start to create anywhere, unseen, the day its owner was made an admin.
    if owner::creates_anywhere(&token) && !owner::is_admin(ctx, owner_uid).await? {
        owner::drop_inert_creation(&token.clone(), &mut token);
    }
    if let Some(refused) = places::refusal(ctx, None, &token).await? {
        return Err(refused.into());
    }
    room::store_within(ctx, token).await
}

/// Stores `token` under a new uid and secret, or `None` if they were taken.
async fn store_new(ctx: &AppContext, token: &mut PersonalAccessToken) -> Result<Option<String>> {
    let secret = access::generate_secret();
    token.uid = Uid::new();
    token.token_hash = access::hash_token(&secret);
    let ops = vec![
        token.create_op()?,
        token
            .token_hash_claim_op()?
            .context("a new token has a hash to be found by")?,
        access::owner_index_op(&token.owner_uid, &token.uid)?,
    ];
    let cas = txn::run(ctx.backend().as_ref(), &ctx.cipher, ops).await?;
    Ok((cas == Cas::Ok).then_some(secret))
}

/// Whether [`create`], [`create_api`] or [`create_over`], ended in `result`, is
/// certain to have made no token. A bucket that failed may have stored it and
/// lost the answer; every refusal of what was asked for comes before any write
/// of it.
pub fn created_nothing(result: &Result<Option<(PersonalAccessToken, String)>>) -> bool {
    match result {
        Ok(created) => created.is_none(),
        Err(e) => e.is::<Unwritten>() || e.is::<GrantError>() || e.is::<LifetimeError>() || e.is::<TooManyTokens>(),
    }
}

/// The most repos [`add_created_repos`] lets one token name. Tokens made in
/// the web UI aren't held to it; one already past it just can't add more.
pub use gitquarry_wire::token_limits::MAX_REPOS_PER_TOKEN;

/// How [`add_created_repos`] ended. Nothing is written unless it is
/// [`ScopeAddition::Added`].
#[derive(Debug)]
pub enum ScopeAddition {
    /// The token names every repo asked for; holds those this call added,
    /// leaving out any it already named.
    Added(BTreeSet<Uid>),
    /// The token did not create or fork this repo.
    NotCreated(Uid),
    /// Adding them would take the token past [`MAX_REPOS_PER_TOKEN`].
    Full,
    /// The token was revoked, or isn't an API token.
    Gone,
    /// Every attempt lost its race with another write to the token.
    Conflict,
}

/// The path list a repo inherits once added to `token_uid`'s scope (empty:
/// the whole repo), or `None` if that token did not create or fork it.
///
/// # Errors
///
/// Storage or decryption failures.
pub async fn created_paths(ctx: &AppContext, token_uid: &Uid, repo_uid: &Uid) -> Result<Option<BTreeSet<String>>> {
    let entry = access::created_repo(ctx.latest_backend().as_ref(), &ctx.cipher, token_uid, repo_uid).await?;
    Ok(entry.map(|e| e.paths))
}

/// Adds `ceilings` (repo uid -> per-repo ceiling) to the API token
/// `token_uid`'s own scope, refusing any repo that token did not create or
/// fork, so a token can never widen itself over a repo it was not given.
/// A repo the token already names keeps the ceiling and paths it has: this
/// never raises nor lowers one. A fork takes the path list its provenance
/// entry carries. The caller caps each ceiling at the owner's permission.
///
/// Read-modify-write under the token's etag, retried on a lost race (every
/// authenticated request refreshes `last_used_at` on the same record); the
/// repos still missing are recomputed on each attempt, so a repeat is a
/// no-op. What the token created is asked for after the token is read, since
/// [`edit`] takes a repo out of that before it takes it out of the token: an
/// edit in between then fails this write instead of being undone by it.
///
/// # Errors
///
/// Storage or decryption failures; the outcomes a caller answers
/// differently are [`ScopeAddition`] variants.
pub async fn add_created_repos(
    ctx: &AppContext,
    token_uid: &Uid,
    ceilings: &BTreeMap<Uid, Permission>,
) -> Result<ScopeAddition> {
    const MAX_ATTEMPTS: u32 = 5;
    let backend = ctx.backend();
    for attempt in 1..=MAX_ATTEMPTS {
        let (Some(mut token), etag) =
            PersonalAccessToken::get(backend.as_ref(), &ctx.cipher, token_uid.as_str()).await?
        else {
            return Ok(ScopeAddition::Gone);
        };
        let mut inherited = BTreeMap::new();
        for repo_uid in ceilings.keys() {
            let Some(paths) = created_paths(ctx, token_uid, repo_uid).await? else {
                return Ok(ScopeAddition::NotCreated(repo_uid.clone()));
            };
            inherited.insert(repo_uid, paths);
        }
        let missing: BTreeSet<Uid> = ceilings
            .keys()
            .filter(|uid| !token.scopes.contains_key(uid))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(ScopeAddition::Added(missing));
        }
        if token.scopes.len() + missing.len() > MAX_REPOS_PER_TOKEN {
            return Ok(ScopeAddition::Full);
        }
        let Some(grant) = token.api.as_mut() else {
            return Ok(ScopeAddition::Gone);
        };
        for uid in &missing {
            if let Some(paths) = inherited.get(uid).filter(|paths| !paths.is_empty()) {
                grant.paths.insert(uid.clone(), paths.clone());
            }
            if let Some(&ceiling) = ceilings.get(uid) {
                token.scopes.insert(uid.clone(), ceiling);
            }
        }
        token.updated_at = Some(format_unix_secs(unix_secs()));
        match token.put(backend.as_ref(), &ctx.cipher, etag.as_deref()).await? {
            Cas::Ok => return Ok(ScopeAddition::Added(missing)),
            Cas::Conflict => crate::storage::cas_retry_backoff(attempt).await,
        }
    }
    Ok(ScopeAddition::Conflict)
}

/// Why [`preview_renewal`] refuses a renewal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenewalError {
    Lifetime(LifetimeError),
    /// The renewal would take the token past `cap`: its creation plus its
    /// maximum ([`max_days`]), which no sum of renewals may pass.
    PastCap {
        cap: String,
        max: u32,
    },
    /// Under a maximum, a token with no readable `created_at`
    /// has no cap to measure from, so it is never renewed.
    NoCreationTime,
    /// The renewal would take the token past
    /// [`PersonalAccessToken::renewable_until`].
    PastCut {
        until: String,
    },
    /// The token would last past `until`, when the other one renewing it
    /// expires ([`renew_by_token`]).
    PastRenewer {
        until: String,
    },
    /// It no longer opens anything, and a renewal would bring it back.
    Expired,
    /// As [`GrantError::OwnerNotAdmin`], of a token that has it already.
    OwnerNotAdmin,
    /// It reaches something the other token renewing it doesn't, or is somebody
    /// else's.
    Uncovered,
}

impl fmt::Display for RenewalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenewalError::Lifetime(refused) => refused.fmt(f),
            RenewalError::PastCap { cap, max } => write!(
                f,
                "this token can't be renewed past {cap}, {max} days after it was created"
            ),
            RenewalError::PastCut { until } => write!(
                f,
                "an edit or renewal of this token left it until {until} at most, and no token renews it past that"
            ),
            RenewalError::PastRenewer { until } => {
                write!(f, "a token can't renew another past its own expiry, which is {until}")
            }
            RenewalError::NoCreationTime => write!(f, "this token has no creation time to renew it from"),
            RenewalError::Expired => write!(f, "this token has expired, and an expired token is never renewed"),
            RenewalError::OwnerNotAdmin => write!(
                f,
                "only the token of an instance admin, which this one's owner isn't, is renewed with permissions over \
                 the instance or creating repos in any namespace"
            ),
            RenewalError::Uncovered => write!(f, "this token can't renew a token that reaches more than it does"),
        }
    }
}

impl std::error::Error for RenewalError {}

/// The `expires_at` [`renew`] gives `token` now: `days` from now
/// (`None`: [`Lifetime::Default`]), within the maximum of what the token can do
/// ([`max_days`]). Under a maximum, never later than `token.created_at` plus that maximum, so a
/// leaked token can't keep itself alive by renewing: an explicit `days`
/// past that cap is refused, the default is cut to it, and once it is
/// reached nothing renews. Without a maximum, which only a token of
/// [`Risk::Normal`] can be, there is no such cap. A token's
/// [`PersonalAccessToken::renewable_until`] is a cap of the same kind, with or
/// without a maximum. An expired token is refused either way.
///
/// # Errors
///
/// [`RenewalError`] as above.
fn renewal_expires_at(
    ctx: &AppContext,
    token: &PersonalAccessToken,
    days: Option<u32>,
) -> Result<String, RenewalError> {
    if access::has_expired(token) {
        return Err(RenewalError::Expired);
    }
    let api = token.api.as_ref();
    let within = days_within(ctx, api, days).map_err(RenewalError::Lifetime)?;
    let wanted = since_creation(token, within, days.is_none(), max_days(ctx, api))?;
    match token.renewable_until.as_deref() {
        Some(until) if wanted.as_str() > until => {
            // A cut already behind leaves nothing to renew.
            if days.is_some() || until <= format_unix_secs(unix_secs()).as_str() {
                return Err(RenewalError::PastCut {
                    until: until.to_string(),
                });
            }
            Ok(until.to_string())
        }
        _ => Ok(wanted),
    }
}

/// The `expires_at` [`renew_by_token`] gives `token` now: that of
/// [`renewal_expires_at`], and if `caller` is another token, never later than
/// `caller` itself expires. An explicit `days` past that is refused and the
/// default is cut to it, unless `token` already lasts longer: a renewal that
/// names no days would otherwise shorten it.
///
/// # Errors
///
/// [`RenewalError`] as above.
fn renewal_by_token(
    ctx: &AppContext,
    caller: &PersonalAccessToken,
    token: &PersonalAccessToken,
    days: Option<u32>,
) -> Result<String, RenewalError> {
    let wanted = renewal_expires_at(ctx, token, days)?;
    match caller.expires_at.as_deref() {
        Some(until) if caller.uid != token.uid && wanted.as_str() > until => {
            if days.is_some() || lasts_longer(token.expires_at.as_deref(), Some(until)) {
                return Err(RenewalError::PastRenewer {
                    until: until.to_string(),
                });
            }
            Ok(until.to_string())
        }
        _ => Ok(wanted),
    }
}

/// `days` from now, never past the creation of `token` plus `max` days
/// (`None`: no such cap): later is cut to it if `cut`, and refused if not.
fn since_creation(token: &PersonalAccessToken, days: u32, cut: bool, max: Option<u32>) -> Result<String, RenewalError> {
    let now = unix_secs();
    let wanted = now + u64::from(days) * 86400;
    let Some(max) = max else {
        return Ok(format_unix_secs(wanted));
    };
    let cap = creation_cap(token, max)?;
    if cap <= now || (wanted > cap && !cut) {
        return Err(RenewalError::PastCap {
            cap: format_unix_secs(cap),
            max,
        });
    }
    Ok(format_unix_secs(wanted.min(cap)))
}

/// When `max` days since `token` was created end.
fn creation_cap(token: &PersonalAccessToken, max: u32) -> Result<u64, RenewalError> {
    gitquarry_forge_clients::stamp::to_unix(&token.created_at)
        .and_then(|secs| u64::try_from(secs).ok())
        .map(|created| created + u64::from(max) * 86400)
        .ok_or(RenewalError::NoCreationTime)
}

/// How [`renew`] ended. Nothing is written unless it is
/// [`Renewal::Renewed`].
#[derive(Debug)]
pub enum Renewal {
    /// To be audited ([`record_renewed`]). `expires_at` is that of
    /// `change.after`.
    Renewed {
        expires_at: String,
        change: Box<Edited>,
    },
    Refused(RenewalError),
    /// The token was revoked.
    Gone,
    /// Every attempt lost its race with another write to the token.
    Conflict,
}

/// What [`renew`], or [`renew_by_token`] with a `caller`, would make of `token`
/// now, writing nothing. `expires_at` is `days` from now (`None`:
/// [`Lifetime::Default`]), within the maximum of what the token can do
/// ([`max_days`]). Under a maximum, never later than `token.created_at` plus
/// that maximum, so a leaked token can't keep itself alive by renewing: an
/// explicit `days` past that cap is refused, the default is cut to it, and once
/// it is reached nothing renews. Without a maximum, which only a token of
/// [`Risk::Normal`] can be, there is no such cap. A token's
/// [`PersonalAccessToken::renewable_until`] is a cap of the same kind, with or
/// without a maximum, and so is the expiry of another token that renews it. An
/// expired token is refused either way.
///
/// The token of somebody who isn't an instance admin now is refused if it has
/// permissions over the instance, or was asked to create repos in any namespace.
/// One that has the latter from `repo:admin`, which says so for anybody, is
/// renewed without it and without `repo:create`.
///
/// Another token as `caller` renews only one of its own owner's that it covers
/// ([`covers_with_groups`]), or it would keep a wider one alive.
///
/// # Errors
///
/// Storage or decryption failures; a refused renewal is the inner `Err`.
pub async fn preview_renewal(
    ctx: &AppContext,
    caller: Option<&PersonalAccessToken>,
    token: PersonalAccessToken,
    days: Option<u32>,
) -> Result<std::result::Result<Edited, RenewalError>> {
    let other = caller.filter(|caller| caller.uid != token.uid);
    if let Some(other) = other
        && (other.owner_uid != token.owner_uid || !covers_with_groups(ctx, other, &token).await?)
    {
        return Ok(Err(RenewalError::Uncovered));
    }
    let planned = match other {
        Some(other) => renewal_by_token(ctx, other, &token, days),
        None => renewal_expires_at(ctx, &token, days),
    };
    let expires_at = match planned {
        Ok(expires_at) => expires_at,
        Err(refused) => return Ok(Err(refused)),
    };
    let mut after = token.clone();
    after.expires_at = Some(expires_at);
    if !owner::is_admin(ctx, &token.owner_uid).await? {
        owner::drop_inert_creation(&token, &mut after);
        if after.api.as_ref().is_some_and(ApiGrant::administers_instance) || owner::creates_anywhere(&after) {
            return Ok(Err(RenewalError::OwnerNotAdmin));
        }
    }
    if let Some(other) = other {
        hold_to(&mut after, other);
    }
    Ok(Ok(Edited { before: token, after }))
}

/// Writes what [`preview_renewal`] says of the token `token_uid`: its expiry,
/// which is shorter than what it has left if `days` asks for fewer, and nothing
/// else it may do, so a renewal can't raise its scopes, repos or paths.
/// Read-modify-write under the token's etag, retried on a lost race as
/// [`add_created_repos`] is: every refusal is decided on the very record the
/// write replaces.
///
/// # Errors
///
/// Storage or decryption failures; the outcomes a caller answers
/// differently are [`Renewal`] variants.
pub async fn renew(ctx: &AppContext, token_uid: &Uid, days: Option<u32>) -> Result<Renewal> {
    renew_as(ctx, None, token_uid, days).await
}

/// [`renew`] asked for by the token `caller`, never past its own expiry: an
/// explicit `days` past that is refused and the default is cut to it, unless the
/// renewed token already lasts longer, since a renewal that names no days would
/// otherwise shorten it. Another token than itself is left unable to renew past
/// `caller`'s expiry afterwards ([`PersonalAccessToken::renewable_until`]), or it
/// would go on by itself from where `caller` had to stop. One that `caller` doesn't
/// cover as it is stored now is refused ([`RenewalError::Uncovered`]). Whoever passes
/// `caller` has checked that it may renew tokens at all.
///
/// # Errors
///
/// As [`renew`].
pub async fn renew_by_token(
    ctx: &AppContext,
    caller: &PersonalAccessToken,
    token_uid: &Uid,
    days: Option<u32>,
) -> Result<Renewal> {
    renew_as(ctx, Some(caller), token_uid, days).await
}

async fn renew_as(
    ctx: &AppContext,
    caller: Option<&PersonalAccessToken>,
    token_uid: &Uid,
    days: Option<u32>,
) -> Result<Renewal> {
    const MAX_ATTEMPTS: u32 = 5;
    let backend = ctx.backend();
    for attempt in 1..=MAX_ATTEMPTS {
        let (Some(token), etag) = PersonalAccessToken::get(backend.as_ref(), &ctx.cipher, token_uid.as_str()).await?
        else {
            return Ok(Renewal::Gone);
        };
        let mut change = match preview_renewal(ctx, caller, token, days).await? {
            Ok(change) => Box::new(change),
            Err(refused) => return Ok(Renewal::Refused(refused)),
        };
        if change.after.renewable_until != change.before.renewable_until {
            access::admit_form(backend.as_ref(), &ctx.cipher, &change.after).await?;
        }
        change.after.updated_at = Some(format_unix_secs(unix_secs()));
        let expires_at = change.after.expires_at.clone().context("a renewal sets an expiry")?;
        match change.after.put(backend.as_ref(), &ctx.cipher, etag.as_deref()).await? {
            Cas::Ok => return Ok(Renewal::Renewed { expires_at, change }),
            Cas::Conflict => crate::storage::cas_retry_backoff(attempt).await,
        }
    }
    Ok(Renewal::Conflict)
}

/// In the chain of an error of [`revoke`] that did revoke the token, and
/// couldn't purge the copies s3db archived of revoked tokens, which hold their
/// hashes and stay for as long as the index entry of theirs does. Look for it with `anyhow::Error::is`: whoever asked has to audit the
/// revocation all the same.
#[derive(Debug)]
pub struct ArchivedTokenKept;

impl std::fmt::Display for ArchivedTokenKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "token revoked, but a sealed copy of its hash, or of another revoked token's, is still in the bucket",
        )
    }
}

/// Revokes `uid` — a no-op if it doesn't exist, isn't owned by `owner_uid`,
/// and the caller isn't an admin (`caller_is_admin`, same "admin can manage
/// anything" carve-out `access::can_manage_repo_settings` already applies
/// elsewhere — otherwise there'd be no way to clean up an orphaned token
/// after its owner account is deleted). Last, [`forget_revoked`]
/// purges this token and those any earlier revocation left behind.
///
/// # Errors
///
/// A failed delete, with the token still live. [`ArchivedTokenKept`], with
/// the token already revoked.
pub async fn revoke(ctx: &AppContext, owner_uid: &Uid, uid: &str, caller_is_admin: bool) -> Result<()> {
    let Some(token) = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, uid).await? else {
        return Ok(());
    };
    if &token.owner_uid != owner_uid && !caller_is_admin {
        return Ok(());
    }
    delete(ctx, &token).await?;
    forget_revoked(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .context(ArchivedTokenKept)
}

/// Revokes, whole, every token of `owner_uid` with a permission over the instance or
/// that creates repos in any namespace, for when they aren't an instance admin: it
/// would do all it says again the day they were made one. With `promoting`, for when
/// they are about to be, all but those that `repo:admin` lets create anywhere. Adds
/// each to `revoked` as it goes, also when it fails. Whoever asked has to audit them
/// ([`record_revoked`]).
///
/// The archived copies of revoked tokens open nothing, so not purging them now is
/// only logged: the next revocation retries it.
///
/// # Errors
///
/// One of them may still be stored. The rest are revoked all the same.
pub(in crate::auth) async fn revoke_administering(
    ctx: &AppContext,
    owner_uid: &Uid,
    promoting: bool,
    revoked: &mut Vec<PersonalAccessToken>,
) -> Result<()> {
    let tokens = access::read_every_token_of(ctx.latest_backend().as_ref(), &ctx.cipher, owner_uid).await?;
    let mut kept = None;
    let before = revoked.len();
    for token in tokens {
        if !owner::reaches_instance(&token, promoting) {
            continue;
        }
        match delete_confirmed(ctx, &token).await {
            Ok(()) => revoked.push(token),
            Err(e) => kept = Some(e.context(format!("token {}", token.uid))),
        }
    }
    if revoked.len() > before {
        try_forget_revoked(ctx).await;
    }
    kept.map_or(Ok(()), Err)
}

/// [`forget_revoked`] for whoever has nobody to tell that it failed: the copies
/// open nothing, and the next one retries.
async fn try_forget_revoked(ctx: &AppContext) {
    if let Err(e) = forget_revoked(ctx.backend().as_ref(), &ctx.cipher).await {
        tracing::warn!(target: "gitquarry_core::pat", error = %without_contents(&e), "archived copies of deleted tokens not purged");
    }
}

/// [`delete`], also telling a token that is gone from one that is still there when
/// the bucket deleted it and its answer was lost: no retry would find it to audit.
///
/// # Errors
///
/// It may still be stored.
async fn delete_confirmed(ctx: &AppContext, token: &PersonalAccessToken) -> Result<()> {
    let Err(e) = delete(ctx, token).await else {
        return Ok(());
    };
    let left = access::get_pat(ctx.latest_backend().as_ref(), &ctx.cipher, token.uid.as_str()).await;
    if !matches!(left, Ok(None)) {
        return Err(e);
    }
    forget_traces(ctx, token).await;
    Ok(())
}

/// Deletes `token`, which stops opening anything with that, and what is kept about
/// it but the copy s3db archives, which [`forget_revoked`] purges.
///
/// # Errors
///
/// It is still stored.
async fn delete(ctx: &AppContext, token: &PersonalAccessToken) -> Result<()> {
    PersonalAccessToken::COLLECTION
        .delete(ctx.backend().as_ref(), &ctx.cipher, token.uid.as_str())
        .await
        .context("couldn't delete the token, it is still active")?;
    forget_traces(ctx, token).await;
    Ok(())
}

/// Best-effort: what is left about a deleted `token` opens nothing.
async fn forget_traces(ctx: &AppContext, token: &PersonalAccessToken) {
    // Found again by the archived copy.
    let _ = token.release_token_hash(ctx.backend().as_ref(), &ctx.cipher).await;
    access::remove_owner_index(ctx.backend().as_ref(), &ctx.cipher, &token.owner_uid, &token.uid).await;
    access::clear_created_repos(ctx.backend().as_ref(), &ctx.cipher, &token.uid).await;
    token_audit::clear(ctx.backend().as_ref(), &ctx.cipher, &token.uid).await;
}

impl HashedToken for PersonalAccessToken {
    fn hash(&self) -> &str {
        &self.token_hash
    }

    async fn release_hash(&self, backend: &dyn Backend, cipher: &Cipher) -> Result<bool> {
        self.release_token_hash(backend, cipher).await
    }
}

/// Purges what is left of revoked tokens, whoever owned them: their archived
/// copies, each holding a token's hash, and the index entries that only those
/// copies still name.
///
/// # Errors
///
/// Some of them, copies or index entries, are still in the bucket.
pub async fn forget_revoked(backend: &dyn Backend, cipher: &Cipher) -> Result<()> {
    revoked_tokens::forget_revoked::<PersonalAccessToken>(backend, cipher).await
}
