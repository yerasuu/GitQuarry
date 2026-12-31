//! Changing a stored token without making a new secret.
//!
//! A secret may already be copied somewhere its owner doesn't know of, so an
//! edit that gives it more than it has is told apart from one that doesn't:
//! [`edit`] writes the first only for a caller that has confirmed who asks, or
//! for another token of the same owner that could do all of it itself. A token
//! takes from another, or renames it, only if it could do all the other can.

use super::owner;
use super::places;
use super::{
    GrantError, Lifetime, LifetimeError, RenewalError, Selection, ceiling, check_shape, creation_cap, expiry_after,
    max_days, risk_max_days, since_creation,
};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{ApiGrant, Permission, PersonalAccessToken};
use crate::auth::token_permissions::{
    CreateIn, Level, Permissions, Reach, Subject, Within, newly_unavailable, permission_name,
};
use crate::storage::Cas;
use crate::storage::audit::format_unix_secs;
use crate::storage::uid::Uid;
use anyhow::Result;
use gitquarry_wire::time::unix_secs;
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// What to change; what is left out stays as it is. The kind of a token is
/// not here: a git token never becomes an API one, nor the reverse.
#[derive(Debug, Default)]
pub struct Edit {
    pub label: Option<String>,
    /// Every repo the token is to name, instead of those it names now.
    pub repos: Option<BTreeMap<Uid, Permission>>,
    /// Every group and personal namespace it is to name, instead of those it
    /// names now ([`PersonalAccessToken::namespaces`]).
    pub namespaces: Option<BTreeMap<Uid, Permission>>,
    /// Every permission it is to have, and where.
    pub permissions: Option<Permissions>,
    /// The path lists of the repos named here, an empty one opening the whole
    /// repo. A repo that isn't here keeps its own.
    pub paths: BTreeMap<Uid, BTreeSet<String>>,
    /// Counted from now, as for a new token.
    pub lifetime: Option<Lifetime>,
}

/// Why [`preview_edit`] refuses an [`Edit`] for what it says by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// An expired token is never brought back, whatever the edit asks.
    Expired,
    /// Permissions or paths for a git token, which has neither.
    GitToken,
    /// Holds why `access::validate_pat_label` refused it.
    Label(String),
    /// Holds why `validate::validate_tree_path` refused it.
    Path(String),
    Grant(GrantError),
    Expiry(RenewalError),
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::Expired => write!(f, "this token has expired, and an expired token can't be edited"),
            EditError::GitToken => write!(f, "a git token has no permissions or paths"),
            EditError::Label(why) | EditError::Path(why) => f.write_str(why),
            EditError::Grant(refused) => refused.fmt(f),
            EditError::Expiry(refused) => refused.fmt(f),
        }
    }
}

impl std::error::Error for EditError {}

impl From<LifetimeError> for EditError {
    fn from(refused: LifetimeError) -> Self {
        EditError::Expiry(RenewalError::Lifetime(refused))
    }
}

/// Who a token is made, edited or renewed by, for the audit trail: what whoever
/// asked proved who they are with, or the token that asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditedBy<'a> {
    /// A signed-in session and nothing else, which gives a token no more.
    Session,
    Password,
    SecondFactor,
    Passkey,
    Oidc,
    /// Whoever has the bucket's passphrase.
    Operator,
    Token(&'a Uid),
}

impl fmt::Display for EditedBy<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditedBy::Session => f.write_str("session"),
            EditedBy::Password => f.write_str("password"),
            EditedBy::SecondFactor => f.write_str("2fa"),
            EditedBy::Passkey => f.write_str("passkey"),
            EditedBy::Oidc => f.write_str("oidc"),
            EditedBy::Operator => f.write_str("operator"),
            EditedBy::Token(uid) => write!(f, "token:{uid}"),
        }
    }
}

/// A token before and after an [`Edit`], written or not, or a renewal.
#[derive(Debug)]
pub struct Edited {
    pub before: PersonalAccessToken,
    pub after: PersonalAccessToken,
}

impl Edited {
    pub fn is_change(&self) -> bool {
        let (before, after) = (&self.before, &self.after);
        before.label != after.label || self.changes_reach() || before.expires_at != after.expires_at
    }

    fn changes_reach(&self) -> bool {
        let (before, after) = (&self.before, &self.after);
        let grant = |token: &PersonalAccessToken| token.api.as_ref().map(|grant| grant.translated().into_owned());
        before.scopes != after.scopes || before.namespaces != after.namespaces || grant(before) != grant(after)
    }

    /// Whether whoever holds the secret gets anything they didn't have: a
    /// scope, a repo, a namespace, a higher ceiling, a path, or more time. So may
    /// a repo taken off with its path list, in a token with a namespace. Going
    /// from a group to one inside it counts too, which takes reading them to tell.
    pub fn widens(&self) -> bool {
        self.widens_reach() || lasts_longer(self.after.expires_at.as_deref(), self.before.expires_at.as_deref())
    }

    fn widens_reach(&self) -> bool {
        !covers(&self.before, &self.after)
    }

    /// Each thing that changes, as `what: before -> after`, for the audit
    /// trail and an operator's terminal. Repos and namespaces go by uid, which no
    /// rename changes.
    pub fn changes(&self) -> Vec<String> {
        let (before, after) = (&self.before, &self.after);
        let mut changes = Vec::new();
        if before.label != after.label {
            changes.push(format!("label: {:?} -> {:?}", before.label, after.label));
        }
        let held = |token: &PersonalAccessToken| {
            let grant = token.api.as_ref().map(ApiGrant::translated).unwrap_or_default();
            grant_fields(&grant, Uid::to_string)
        };
        for ((field, had), (_, has)) in held(before).into_iter().zip(held(after)) {
            if had != has {
                changes.push(format!("{field}: {had} -> {has}"));
            }
        }
        let repos: BTreeSet<_> = before.scopes.keys().chain(after.scopes.keys()).collect();
        for repo in repos {
            let (had, has) = (repo_access(before, repo), repo_access(after, repo));
            if had != has {
                changes.push(format!("repo {repo}: {had} -> {has}"));
            }
        }
        let places: BTreeSet<_> = before.namespaces.keys().chain(after.namespaces.keys()).collect();
        for place in places {
            let ceiling = |token: &PersonalAccessToken| {
                let ceiling = token.namespaces.get(place);
                ceiling.map_or_else(|| "none".to_string(), |ceiling| format!("{ceiling:?}").to_lowercase())
            };
            let (had, has) = (ceiling(before), ceiling(after));
            if had != has {
                changes.push(format!("namespace {place}: {had} -> {has}"));
            }
        }
        if before.expires_at != after.expires_at {
            let stamp = |token: &PersonalAccessToken| token.expires_at.clone().unwrap_or_else(|| "never".to_string());
            changes.push(format!("expires_at: {} -> {}", stamp(before), stamp(after)));
        }
        if before.renewable_until != after.renewable_until {
            let cut = |token: &PersonalAccessToken| token.renewable_until.clone().unwrap_or_else(|| "any".to_string());
            changes.push(format!("renewable_until: {} -> {}", cut(before), cut(after)));
        }
        changes
    }
}

/// All of `grant` but its paths, which go with their repo, by the names of
/// [`CATALOGUE`](crate::auth::token_permissions::CATALOGUE) whichever way it is
/// stored. `name` says how a group or a personal namespace is told.
pub(super) fn grant_fields(grant: &ApiGrant, name: impl Fn(&Uid) -> String) -> [(&'static str, String); 5] {
    let grant = grant.translated();
    // Exhaustive on purpose: a new field has to be judged here for whether it is told.
    let ApiGrant {
        // Empty once translated.
        scopes: _,
        permissions,
        paths: _,
        create_in,
        packages_in,
        groups,
        adds_created,
    } = grant.as_ref();
    let permissions: Vec<_> = permissions
        .iter()
        .map(|(&subject, &level)| permission_name(subject, level))
        .collect();
    let listed = |uids: &BTreeSet<Uid>| format!("[{}]", uids.iter().map(&name).collect::<Vec<_>>().join(", "));
    let within = |within: &Option<Within>| match within {
        None => "none".to_string(),
        Some(Within::Own) => "own".to_string(),
        Some(Within::Listed(uids)) => listed(uids),
    };
    let create_in = match create_in {
        None => "none".to_string(),
        Some(CreateIn::Instance) => "instance".to_string(),
        Some(CreateIn::Own) => "own".to_string(),
        Some(CreateIn::Listed(uids)) => listed(uids),
    };
    [
        ("permissions", permissions.join(",")),
        ("create_in", create_in),
        ("adds_created", adds_created.to_string()),
        ("packages_in", within(packages_in)),
        ("groups_in", within(groups)),
    ]
}

/// `None` when the whole repo is open to the token.
pub(super) fn paths<'a>(token: &'a PersonalAccessToken, repo: &Uid) -> Option<&'a BTreeSet<String>> {
    token.api.as_ref().and_then(|grant| grant.paths.get(repo))
}

/// The ceiling `token` has on `repo`, and the paths it is confined to there.
pub(super) fn repo_access(token: &PersonalAccessToken, repo: &Uid) -> String {
    let Some(ceiling) = token.scopes.get(repo) else {
        return "none".to_string();
    };
    let ceiling = format!("{ceiling:?}").to_lowercase();
    match paths(token, repo) {
        Some(paths) => format!("{ceiling} in {paths:?}"),
        None => ceiling,
    }
}

/// `None` is a token that never expires.
pub(super) fn lasts_longer(expiry: Option<&str>, than: Option<&str>) -> bool {
    match (expiry, than) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(expiry), Some(than)) => expiry > than,
    }
}

/// Brings [`PersonalAccessToken::renewable_until`] of `token` forward to when
/// `giver` expires, never back. Whether it changed.
pub(super) fn hold_to(token: &mut PersonalAccessToken, giver: &PersonalAccessToken) -> bool {
    let held = lasts_longer(token.renewable_until.as_deref(), giver.expires_at.as_deref());
    if held {
        token.renewable_until.clone_from(&giver.expires_at);
    }
    held
}

/// Whether `path` is `prefix` or under it, by whole segments: `src/api`
/// covers `src/api/v1.rs`, never `src/apis`.
pub(crate) fn path_covers(prefix: &str, path: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether `inner` reaches nothing `outer` doesn't: both are of the same kind,
/// every permission of `inner` is one of `outer`, in every place, and every repo
/// and namespace it names is one `outer` names, at no lower a ceiling and with
/// no path left out. Expiry is not looked at.
///
/// Like is only compared with like: a group never covers a repo named by itself,
/// even one that is in it now, since `inner` would keep the repo once it left the
/// group and `outer` wouldn't. Nor does it cover a group inside it here, which
/// takes reading the groups: [`covers_with_groups`] does.
///
/// A repo `outer` is confined to paths of has to be named by an `inner` with any
/// namespace: one that holds the repo, now or once it is moved, opens all of it to
/// a token that doesn't.
pub fn covers(outer: &PersonalAccessToken, inner: &PersonalAccessToken) -> bool {
    let within = |(namespace, ceiling)| outer.namespaces.get(namespace) >= Some(ceiling);
    let permitted = match (&outer.api, &inner.api) {
        (Some(outer), Some(inner)) => outer.permits_all_of(inner),
        _ => true,
    };
    permitted && covers_but_groups(outer, inner) && inner.namespaces.iter().all(within)
}

/// [`covers`], with a group covering those inside it, at whatever depth: for one
/// token to renew another or give it more. The ceiling that counts over a group is
/// that of the closest one `outer` names. The places a permission on groups, on
/// packages or on making repos is held over go by the same rule.
///
/// # Errors
///
/// Storage or decryption failures.
pub async fn covers_with_groups(
    ctx: &AppContext,
    outer: &PersonalAccessToken,
    inner: &PersonalAccessToken,
) -> Result<bool> {
    Ok(covers_but_groups(outer, inner)
        && covers_within(ctx, outer, inner, |grant| grant.groups.clone()).await?
        && covers_within(ctx, outer, inner, |grant| grant.packages_in.clone()).await?
        && covers_creation(ctx, outer, inner).await?
        && places::covered(ctx, outer, inner).await?)
}

/// Whether each of the places `held` gives of `inner` is one of those it gives of
/// `outer`, or is inside one.
async fn covers_within(
    ctx: &AppContext,
    outer: &PersonalAccessToken,
    inner: &PersonalAccessToken,
    held: impl Fn(&ApiGrant) -> Option<Within>,
) -> Result<bool> {
    let places = |token: &PersonalAccessToken| token.api.as_ref().and_then(|grant| held(&grant.translated()));
    let (outer, inner) = match (places(outer), places(inner)) {
        (_, None) | (Some(Within::Own), Some(_)) => return Ok(true),
        (None, Some(_)) | (Some(Within::Listed(_)), Some(Within::Own)) => return Ok(false),
        (Some(Within::Listed(outer)), Some(Within::Listed(inner))) => (outer, inner),
    };
    covers_listed(ctx, &outer, &inner).await
}

/// Whether `outer` makes repos everywhere `inner` does, a group standing for
/// those inside it too.
async fn covers_creation(ctx: &AppContext, outer: &PersonalAccessToken, inner: &PersonalAccessToken) -> Result<bool> {
    let place = |token: &PersonalAccessToken| {
        token
            .api
            .as_ref()
            .and_then(|grant| grant.translated().create_in.clone())
    };
    match (place(outer), place(inner)) {
        (_, None)
        | (Some(CreateIn::Instance), Some(CreateIn::Instance))
        | (Some(CreateIn::Own), Some(CreateIn::Own | CreateIn::Listed(_))) => Ok(true),
        (Some(CreateIn::Listed(outer)), Some(CreateIn::Listed(inner))) => covers_listed(ctx, &outer, &inner).await,
        (None | Some(CreateIn::Instance | CreateIn::Own | CreateIn::Listed(_)), Some(_)) => Ok(false),
    }
}

async fn covers_listed(ctx: &AppContext, outer: &BTreeSet<Uid>, inner: &BTreeSet<Uid>) -> Result<bool> {
    for uid in inner.difference(outer) {
        if !places::is_within(ctx, uid, outer).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// [`covers`] in all but the namespaces and groups named, for their repos or for a
/// permission, which can be inside one another.
fn covers_but_groups(outer: &PersonalAccessToken, inner: &PersonalAccessToken) -> bool {
    let permitted = match (&outer.api, &inner.api) {
        (None, None) => true,
        (Some(outer), Some(inner)) => outer.permits_somewhere(inner),
        (Some(_), None) | (None, Some(_)) => false,
    };
    permitted && covers_repos(outer, inner)
}

fn covers_repos(outer: &PersonalAccessToken, inner: &PersonalAccessToken) -> bool {
    let mut confined = outer.api.iter().flat_map(|grant| grant.paths.keys());
    let keeps_confined = inner.namespaces.is_empty() || confined.all(|repo| inner.scopes.contains_key(repo));
    if !keeps_confined {
        return false;
    }
    inner.scopes.iter().all(|(repo, ceiling)| {
        let within = outer.scopes.get(repo).is_some_and(|most| most >= ceiling);
        within
            && paths(outer, repo).is_none_or(|allowed| {
                paths(inner, repo).is_some_and(|paths| {
                    paths
                        .iter()
                        .all(|path| allowed.iter().any(|prefix| path_covers(prefix, path)))
                })
            })
    })
}

/// What `change` makes of `token`, before anything of who asks, or of the places
/// it names, is looked at.
///
/// What a new token couldn't be given, an edited one can't either, so whatever
/// lifetime is asked for has to be within the maximum of what the token can do
/// after the edit ([`max_days`]), from now. More time also stops at the
/// token's creation plus the operator maximum, as a renewal does; less
/// becomes the most the token can be renewed
/// for ([`PersonalAccessToken::renewable_until`]), or it would undo the cut by
/// itself. More than that lifts it. A token that gets more reach
/// can't outlive a new one: without an expiry, or with one past the operator
/// maximum, it needs a new expiry in the same edit. One whose permissions are
/// above [`Risk::Normal`](crate::auth::token_permissions::Risk::Normal) has its
/// expiry brought forward to its maximum by any edit that gives it more and
/// asks for none. An edit that only takes
/// from it and asks for none leaves its expiry alone, even one past the maximum.
///
/// # Errors
///
/// [`EditError`] as above.
fn plan_edit(
    ctx: &AppContext,
    token: PersonalAccessToken,
    change: &Edit,
    owner_is_admin: bool,
) -> Result<Edited, EditError> {
    if access::has_expired(&token) {
        return Err(EditError::Expired);
    }
    let mut after = token.clone();
    if let Some(label) = &change.label {
        access::validate_pat_label(label).map_err(|e| EditError::Label(e.to_string()))?;
        after.label.clone_from(label);
    }
    if let Some(repos) = &change.repos {
        after.scopes.clone_from(repos);
    }
    if let Some(namespaces) = &change.namespaces {
        after.namespaces.clone_from(namespaces);
    }
    match after.api.as_mut() {
        Some(grant) => change_grant(grant, &after.scopes, change)?,
        None if change.permissions.is_some() || !change.paths.is_empty() => return Err(EditError::GitToken),
        None => {}
    }
    let mut edited = Edited { before: token, after };
    let given = edited.after.api.as_ref();
    if let Some(name) = given.and_then(|grant| newly_unavailable(edited.before.api.as_ref(), grant)) {
        return Err(EditError::Grant(GrantError::Unavailable(name)));
    }
    // A token stored under older rules can still be renamed.
    if edited.changes_reach() {
        let Edited { after, .. } = &edited;
        let selection = Selection {
            repos: after.scopes.clone(),
            namespaces: after.namespaces.clone(),
        };
        check_shape(&selection, after.api.as_ref()).map_err(|e| {
            e.downcast::<GrantError>()
                .map_or_else(|e| EditError::Path(e.to_string()), EditError::Grant)
        })?;
    }
    // Before the expiry: what is taken here is nothing the token gets.
    if !owner_is_admin {
        owner::drop_inert_creation(&edited.before, &mut edited.after);
    }
    edited.after.expires_at = new_expiry(ctx, &edited, change.lifetime)?;
    edited.after.renewable_until = new_cut(&edited, change.lifetime);
    if edited.is_change() {
        edited.after.updated_at = Some(format_unix_secs(unix_secs()));
    }
    Ok(edited)
}

fn change_grant(grant: &mut ApiGrant, repos: &BTreeMap<Uid, Permission>, change: &Edit) -> Result<(), EditError> {
    *grant = match change.permissions.clone() {
        Some(permissions) => ApiGrant {
            paths: std::mem::take(&mut grant.paths),
            ..ApiGrant::from(permissions)
        },
        None => grant.translated().into_owned(),
    };
    grant.paths.retain(|repo, _| repos.contains_key(repo));
    for (repo, paths) in &change.paths {
        if !repos.contains_key(repo) {
            return Err(EditError::Grant(GrantError::PathRepoNotNamed));
        }
        if paths.is_empty() {
            grant.paths.remove(repo);
        } else {
            grant.paths.insert(repo.clone(), paths.clone());
        }
    }
    Ok(())
}

/// [`PersonalAccessToken::renewable_until`] with the expiry the token has after
/// the edit. One cut short only because of what the token is now given isn't
/// a cut anybody asked for.
fn new_cut(edited: &Edited, asked: Option<Lifetime>) -> Option<String> {
    let Edited { before, after } = edited;
    let expiry = after.expires_at.as_deref();
    if asked.is_some() && lasts_longer(before.expires_at.as_deref(), expiry) {
        return after.expires_at.clone();
    }
    let cut = before.renewable_until.as_deref();
    cut.filter(|cut| !lasts_longer(expiry, Some(cut))).map(str::to_string)
}

fn new_expiry(ctx: &AppContext, edited: &Edited, asked: Option<Lifetime>) -> Result<Option<String>, EditError> {
    let Edited { before, after } = edited;
    let max = ctx.api_limits.max_token_lifetime_days();
    let current = before.expires_at.as_deref();
    let widens_reach = edited.widens_reach();
    let expiry = match asked {
        Some(asked) => {
            let days = asked.days_for(ctx, after.api.as_ref())?;
            let wanted = days.map(expiry_after);
            match days {
                Some(days) if lasts_longer(wanted.as_deref(), current) => {
                    Some(since_creation(before, days, false, max).map_err(EditError::Expiry)?)
                }
                _ => wanted,
            }
        }
        None => risk_max_days(ctx, after.api.as_ref())
            .filter(|_| widens_reach)
            .map(expiry_after)
            .filter(|longest| lasts_longer(current, Some(longest)))
            .or_else(|| before.expires_at.clone()),
    };
    let longest = expiry_after(ceiling(max));
    if max.is_some() && widens_reach && lasts_longer(expiry.as_deref(), Some(&longest)) {
        return Err(LifetimeError::ExpiryRequired { max: ceiling(max) }.into());
    }
    Ok(expiry)
}

/// Who [`edit`] is for, and so whether it may give the token more than it has.
#[derive(Debug, Clone, Copy)]
pub enum Widening<'a> {
    Refused,
    /// The caller has confirmed that whoever asks is the token's owner, or
    /// the operator.
    Confirmed,
    /// This token asks, which says nothing of who sends it: it changes only
    /// itself and what it could do all of itself, and gives no more than that,
    /// nor for longer ([`TokenRefusal`]). As it is stored now, not as some
    /// earlier request read it. Whoever passes it has checked that its owner is
    /// still an instance admin if the edited token is somebody else's.
    ByToken(&'a PersonalAccessToken),
}

/// Why a token may not make an [`Edit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenRefusal {
    /// It is the very token that asks.
    Itself,
    /// It would give more to somebody else's token.
    OtherOwner,
    /// The one that asks holds neither `tokens:write` nor, to take from
    /// anyone's, `admin_tokens:write`.
    NoPermission,
    /// The edited token is a git one, which an API token never covers.
    GitToken,
    /// The edited token already reaches something the one that asks doesn't,
    /// whatever the edit does to it.
    Uncovered,
    /// The edited token would reach something the one that asks doesn't,
    /// whether or not it already did.
    Reach,
    /// It would last past `until`, when the one that asks expires.
    Outlives { until: String },
    /// It would last past its own [`PersonalAccessToken::renewable_until`].
    PastCut { until: String },
}

impl fmt::Display for TokenRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenRefusal::Itself => write!(f, "a token can't give itself more than it has"),
            TokenRefusal::OtherOwner => write!(f, "a token can't give more to another user's"),
            TokenRefusal::NoPermission => write!(f, "this token may not edit the owner's tokens"),
            TokenRefusal::GitToken => write!(f, "an API token can't edit a git token"),
            TokenRefusal::Uncovered => write!(
                f,
                "a token can't edit another that reaches anything it doesn't reach itself, not even to take from it"
            ),
            TokenRefusal::Reach => write!(
                f,
                "a token can't leave another reaching anything it doesn't reach itself"
            ),
            TokenRefusal::Outlives { until } => write!(
                f,
                "a token can't leave another lasting longer than itself, which is until {until}"
            ),
            TokenRefusal::PastCut { until } => write!(
                f,
                "an earlier edit or renewal left this token until {until} at most, and no token takes it past that"
            ),
        }
    }
}

impl std::error::Error for TokenRefusal {}

/// Why `caller` may not do to the token what `edited` does, if it may not.
async fn token_refusal(
    ctx: &AppContext,
    caller: &PersonalAccessToken,
    edited: &Edited,
) -> Result<Option<TokenRefusal>> {
    let Edited { before, after } = edited;
    let widens = edited.widens();
    // Not left to `covers`: `caller` was read before the token was, which may
    // have been narrowed in between.
    if caller.uid == after.uid {
        return Ok(widens.then_some(TokenRefusal::Itself));
    }
    let own = caller.owner_uid == after.owner_uid;
    if widens && !own {
        return Ok(Some(TokenRefusal::OtherOwner));
    }
    let edits_tokens = |grant: &ApiGrant| {
        let reach = Reach::from(grant);
        (own && reach.holds(Subject::Tokens, Level::Write))
            || (!widens && reach.holds(Subject::AdminTokens, Level::Write))
    };
    if !caller.api.as_ref().is_some_and(edits_tokens) {
        return Ok(Some(TokenRefusal::NoPermission));
    }
    if after.api.is_none() {
        return Ok(Some(TokenRefusal::GitToken));
    }
    if widens && !covers_with_groups(ctx, caller, after).await? {
        return Ok(Some(TokenRefusal::Reach));
    }
    // `caller` may have been read before its owner was made an instance admin, which
    // took this off it, and `after` planned since.
    if owner::creates_anywhere(after) && !owner::creates_anywhere(before) {
        let stored = access::get_pat(ctx.latest_backend().as_ref(), &ctx.cipher, caller.uid.as_str()).await?;
        if !stored.as_ref().is_some_and(owner::creates_anywhere) {
            return Ok(Some(TokenRefusal::Reach));
        }
    }
    // One edit may take one thing and give another, so covering what is left
    // says nothing of what was there.
    if !covers_with_groups(ctx, caller, before).await? {
        return Ok(Some(TokenRefusal::Uncovered));
    }
    if !widens {
        return Ok(None);
    }
    let past = |limit: &Option<String>| {
        let past = lasts_longer(after.expires_at.as_deref(), limit.as_deref());
        limit.clone().filter(|_| past)
    };
    let outlives = past(&caller.expires_at).map(|until| TokenRefusal::Outlives { until });
    Ok(outlives.or_else(|| past(&before.renewable_until).map(|until| TokenRefusal::PastCut { until })))
}

/// Why no token may give the edited one the time `edited` does: a renewal would
/// be refused it, and an edit is no way around that for who confirms nothing.
fn past_own_maximum(ctx: &AppContext, edited: &Edited) -> Option<RenewalError> {
    let Edited { before, after } = edited;
    let expiry = after.expires_at.as_deref();
    if !lasts_longer(expiry, before.expires_at.as_deref()) {
        return None;
    }
    let max = max_days(ctx, after.api.as_ref())?;
    match creation_cap(after, max).map(format_unix_secs) {
        Ok(cap) => lasts_longer(expiry, Some(&cap)).then_some(RenewalError::PastCap { cap, max }),
        Err(unknown) => Some(unknown),
    }
}

/// How [`edit`] ended. Nothing is written unless it is
/// [`EditOutcome::Edited`], and not even then if nothing changes.
#[derive(Debug)]
pub enum EditOutcome {
    /// To be audited ([`super::record_edited`]), if [`Edited::is_change`].
    Edited(Box<Edited>),
    /// It would give the token more, with [`Widening::Refused`].
    Widens(Box<Edited>),
    /// The token asking may not make this edit.
    Denied(TokenRefusal),
    Refused(EditError),
    /// `owner_uid` has no such token.
    Gone,
    /// Every attempt lost its race with another write to the token.
    Conflict,
}

/// How [`edit`] would end if it wrote `token` now, writing nothing.
///
/// What a new token couldn't be given, an edited one can't either, so whatever
/// lifetime is asked for has to be within the maximum of what the token can do
/// after the edit ([`max_days`]), from now. More time also stops at the token's
/// creation plus the operator maximum, as a renewal does.
///
/// For an owner who isn't an instance admin now, a token with permissions over the
/// instance gets no more time, and one asked to create repos in any namespace is
/// refused whatever the edit unless it takes that off; one that has it from
/// `repo:admin` loses it, and `repo:create`, as in [`super::preview_renewal`].
///
/// A token given more reach or time by another can't be renewed past the expiry
/// of that other either ([`PersonalAccessToken::renewable_until`]): what a token
/// was given to do for some days, or had cut to them, would otherwise go on in
/// one it had passed it all to.
///
/// # Errors
///
/// Storage or decryption failures.
pub async fn preview_edit(
    ctx: &AppContext,
    token: PersonalAccessToken,
    change: &Edit,
    widening: Widening<'_>,
) -> Result<EditOutcome> {
    let owner_is_admin = owner::is_admin(ctx, &token.owner_uid).await?;
    let mut edited = match plan_edit(ctx, token, change, owner_is_admin) {
        Ok(edited) => Box::new(edited),
        Err(refused) => return Ok(EditOutcome::Refused(refused)),
    };
    match widening {
        Widening::Refused if edited.widens() => {
            return Ok(EditOutcome::Widens(edited));
        }
        Widening::Refused | Widening::Confirmed => {}
        Widening::ByToken(caller) => {
            if let Some(refused) = token_refusal(ctx, caller, &edited).await? {
                return Ok(EditOutcome::Denied(refused));
            }
            if let Some(past) = past_own_maximum(ctx, &edited) {
                return Ok(EditOutcome::Refused(EditError::Expiry(past)));
            }
            if edited.widens() {
                hold_to(&mut edited.after, caller);
            }
        }
    }
    // Last, so that a token is told nothing of a group it doesn't reach.
    if let Some(refused) = places::refusal(ctx, Some(&edited.before), &edited.after).await? {
        return Ok(EditOutcome::Refused(EditError::Grant(refused)));
    }
    Ok(EditOutcome::Edited(edited))
}

/// Applies `change` to the token `token_uid` of `owner_uid`, which is stored by
/// permissions from then on if it is an API one. The secret stays the same, and
/// every request made with it is judged by the new terms as soon as it would
/// have been refused by a revocation.
///
/// Read-modify-write under the token's etag, retried on a lost race: whether
/// it widens, and whether it has expired, is decided on the very record the
/// write replaces, and a token revoked meanwhile is never written back.
///
/// # Errors
///
/// Storage or decryption failures; the outcomes a caller answers differently
/// are [`EditOutcome`] variants.
pub async fn edit(
    ctx: &AppContext,
    owner_uid: &Uid,
    token_uid: &str,
    change: &Edit,
    widening: Widening<'_>,
) -> Result<EditOutcome> {
    attempt_edit(ctx, owner_uid, token_uid, change, widening, &mut false).await
}

/// [`edit`] with [`Widening::Confirmed`], and whether it is certain to have
/// written nothing: for a caller whose user confirmed it with something that
/// counts once, to give it back. An edit that takes a repo off the token never
/// is, even one that lost its race: the token can't add that repo again.
///
/// # Errors
///
/// As [`edit`]; it may have written.
pub async fn edit_confirmed(
    ctx: &AppContext,
    owner_uid: &Uid,
    token_uid: &str,
    change: &Edit,
) -> Result<(EditOutcome, bool)> {
    let mut forgot = false;
    let outcome = attempt_edit(ctx, owner_uid, token_uid, change, Widening::Confirmed, &mut forgot).await?;
    let unwritten = !forgot && !matches!(outcome, EditOutcome::Edited(_));
    Ok((outcome, unwritten))
}

/// Sets `forgot` once it takes a repo out of those the token may add to itself,
/// which is written before the token is.
async fn attempt_edit(
    ctx: &AppContext,
    owner_uid: &Uid,
    token_uid: &str,
    change: &Edit,
    widening: Widening<'_>,
    forgot: &mut bool,
) -> Result<EditOutcome> {
    const MAX_ATTEMPTS: u32 = 5;
    let backend = ctx.backend();
    for attempt in 1..=MAX_ATTEMPTS {
        let (Some(token), etag) = PersonalAccessToken::get(backend.as_ref(), &ctx.cipher, token_uid).await? else {
            return Ok(EditOutcome::Gone);
        };
        if &token.owner_uid != owner_uid {
            return Ok(EditOutcome::Gone);
        }
        let edited = match preview_edit(ctx, token, change, widening).await? {
            EditOutcome::Edited(edited) => edited,
            other => return Ok(other),
        };
        if !edited.is_change() {
            return Ok(EditOutcome::Edited(edited));
        }
        access::admit_form(backend.as_ref(), &ctx.cipher, &edited.after).await?;
        // Before the write, as `add_created_repos` counts on: the token could
        // otherwise name a repo it made again, right after losing it.
        for repo in edited.before.scopes.keys() {
            if !edited.after.scopes.contains_key(repo) {
                *forgot = true;
                access::forget_created_repo(backend.as_ref(), &ctx.cipher, &edited.before.uid, repo).await?;
            }
        }
        match edited.after.put(backend.as_ref(), &ctx.cipher, etag.as_deref()).await? {
            Cas::Ok => return Ok(EditOutcome::Edited(edited)),
            Cas::Conflict => crate::storage::cas_retry_backoff(attempt).await,
        }
    }
    Ok(EditOutcome::Conflict)
}
