//! The groups and the personal namespace a token names
//! ([`PersonalAccessToken::namespaces`]): which it may be given, which it covers
//! of another's, and which repos they hold; and the other refusals of a token
//! that depend on what it had before or on what its owner is now.

use super::edit::lasts_longer;
use super::{GrantError, owner};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::group;
use crate::auth::entities::{ApiGrant, Group, Permission, PersonalAccessToken, User};
use crate::auth::token_permissions::{CreateIn, Place, Within};
use crate::storage::entities::OwnerRef;
use crate::storage::settings;
use crate::storage::uid::Uid;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

/// Bounds the groups read to list what a token reaches.
pub const MAX_PLACES_PER_TOKEN: usize = 32;

/// Where a new token is to reach: repo uids and place uids, each with the
/// ceiling it gets there.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    pub repos: BTreeMap<Uid, Permission>,
    /// As [`PersonalAccessToken::namespaces`].
    pub namespaces: BTreeMap<Uid, Permission>,
}

/// The group `uid` and those it is inside, innermost first; empty if there is
/// no such group.
async fn enclosing(ctx: &AppContext, uid: &Uid) -> Result<Vec<Group>> {
    let backend = ctx.backend();
    match access::resolve_group_uid(backend.as_ref(), &ctx.cipher, uid).await? {
        Some(group) => access::enclosing_groups(backend.as_ref(), &ctx.cipher, &group.name, uid).await,
        None => Ok(Vec::new()),
    }
}

/// [`enclosing`] for a uid sent by a token of `owner`, empty also for a group that
/// is in none of `places`. Of one of those the bucket is asked for as many objects
/// that are there, and as many that aren't, as for a uid of no group, so that how
/// long the refusal takes doesn't tell the token that the group exists.
async fn enclosing_inside(
    ctx: &AppContext,
    owner: &Uid,
    uid: &Uid,
    places: impl IntoIterator<Item = &Uid>,
) -> Result<Vec<Group>> {
    let backend = ctx.backend();
    let mut names = Vec::new();
    // Before the group, and so the same reads for any uid.
    for place in places {
        let group = access::resolve_group_uid(backend.as_ref(), &ctx.cipher, place).await?;
        names.extend(group.map(|group| group.name));
    }
    // The caches only ever have a group that exists.
    let latest = ctx.latest_backend();
    let found = access::resolve_group_uid(latest.as_ref(), &ctx.cipher, uid).await?;
    match found {
        Some(group) if names.iter().any(|place| access::is_name_within(place, &group.name)) => {
            access::enclosing_groups(backend.as_ref(), &ctx.cipher, &group.name, uid).await
        }
        Some(_) => {
            access::resolve_group_uid(latest.as_ref(), &ctx.cipher, &Uid::new()).await?;
            Ok(Vec::new())
        }
        None => {
            // An index entry and a record, as of a group.
            access::resolve_user_uid(latest.as_ref(), &ctx.cipher, owner).await?;
            Ok(Vec::new())
        }
    }
}

/// The group `place` if the owner of `token` is a member of it, which is when it
/// gives the token anything.
async fn group_in_reach(ctx: &AppContext, token: &PersonalAccessToken, place: &Uid) -> Result<Option<Group>> {
    let enclosing = enclosing(ctx, place).await?;
    Ok(access::is_group_member(&token.owner_uid, &enclosing)
        .then(|| enclosing.into_iter().next())
        .flatten())
}

/// What `after` adds, of places, ceilings and permissions over the instance, to
/// what `before` had (`None`: a new token) and it can't be given. What it already
/// had is left alone, or a token whose owner left one group could no longer be
/// narrowed.
///
/// # Errors
///
/// Storage or decryption failures.
pub(super) async fn refusal(
    ctx: &AppContext,
    before: Option<&PersonalAccessToken>,
    after: &PersonalAccessToken,
) -> Result<Option<GrantError>> {
    if outranks_owner(ctx, before, after).await? {
        return Ok(Some(GrantError::OwnerNotAdmin));
    }
    if gives_nothing(before, after) {
        return Ok(Some(GrantError::RepoCeiling));
    }
    let had = |place: &Uid| before.and_then(|before| before.namespaces.get(place)).copied();
    let count = after.namespaces.len();
    if count > MAX_PLACES_PER_TOKEN && before.is_none_or(|before| before.namespaces.len() < count) {
        return Ok(Some(GrantError::PlaceCount {
            max: MAX_PLACES_PER_TOKEN,
        }));
    }
    for (place, &ceiling) in &after.namespaces {
        if had(place) != Some(ceiling) && ceiling < Permission::Reporter {
            return Ok(Some(GrantError::PlaceCeiling));
        }
        let gains = had(place) < Some(ceiling);
        if gains && *place != after.owner_uid && group_in_reach(ctx, after, place).await?.is_none() {
            return Ok(Some(GrantError::UnknownPlace));
        }
    }
    if creates_elsewhere(ctx, before, after).await? {
        return Ok(Some(GrantError::UnknownPlaceToCreate));
    }
    let groups = |grant: &ApiGrant| grant.groups.clone();
    let packages_in = |grant: &ApiGrant| grant.packages_in.clone();
    if held_elsewhere(ctx, before, after, groups, false).await?
        || held_elsewhere(ctx, before, after, packages_in, true).await?
    {
        return Ok(Some(GrantError::UnknownPlace));
    }
    if before.is_none_or(|before| before.namespaces != after.namespaces) && lowers_inside(ctx, after).await? {
        return Ok(Some(GrantError::LowerInside));
    }
    Ok(confined_in_place(ctx, before, after)
        .await?
        .then_some(GrantError::PathRepoInPlace))
}

/// Whether `after` names a repo with a ceiling that lets it read nothing there,
/// where `before` didn't already: older tokens may, and can still be edited.
fn gives_nothing(before: Option<&PersonalAccessToken>, after: &PersonalAccessToken) -> bool {
    let had = |repo: &Uid| before.and_then(|before| before.scopes.get(repo));
    let mut repos = after.scopes.iter();
    repos.any(|(repo, ceiling)| *ceiling < Permission::Reporter && had(repo) != Some(ceiling))
}

/// Whether an owner who isn't an instance admin now gets, or keeps where it isn't
/// theirs to keep, what only an admin's token has: a permission over the instance
/// that `before` didn't, or at a higher level; more time for those it had, which is
/// a renewal by another name; or, in an edit, making repos in any namespace. A new
/// token may say the last, as `repo:admin` does for anybody.
async fn outranks_owner(
    ctx: &AppContext,
    before: Option<&PersonalAccessToken>,
    after: &PersonalAccessToken,
) -> Result<bool> {
    let held = |token: &PersonalAccessToken| {
        let grant = token.api.as_ref().map(|grant| grant.translated().into_owned());
        grant.unwrap_or_default().permissions
    };
    let had = before.map(held).unwrap_or_default();
    let gains = held(after)
        .iter()
        .any(|(subject, level)| subject.place() == Place::Instance && had.get(subject) < Some(level));
    let keeps = before.is_some_and(|before| {
        let administers = after.api.as_ref().is_some_and(ApiGrant::administers_instance);
        owner::creates_anywhere(after)
            || administers && lasts_longer(after.expires_at.as_deref(), before.expires_at.as_deref())
    });
    Ok((gains || keeps) && !owner::is_admin(ctx, &after.owner_uid).await?)
}

/// Whether `after` names a place to make repos in, which `before` didn't, where
/// its owner couldn't make one now without being an instance admin.
async fn creates_elsewhere(
    ctx: &AppContext,
    before: Option<&PersonalAccessToken>,
    after: &PersonalAccessToken,
) -> Result<bool> {
    let listed =
        |token: &PersonalAccessToken| match token.api.as_ref().map(|grant| grant.translated().create_in.clone()) {
            Some(Some(CreateIn::Listed(places))) => places,
            Some(None | Some(CreateIn::Instance | CreateIn::Own)) | None => BTreeSet::new(),
        };
    let had = before.map(listed).unwrap_or_default();
    for place in listed(after).difference(&had) {
        if *place != after.owner_uid && !access::owns_group(&after.owner_uid, &enclosing(ctx, place).await?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the places `held` gives of `after` have one, which those of `before`
/// didn't, that its owner reaches nothing in: not a group they are in, nor, where
/// personal namespaces count (`personal`), their own.
async fn held_elsewhere(
    ctx: &AppContext,
    before: Option<&PersonalAccessToken>,
    after: &PersonalAccessToken,
    held: impl Fn(&ApiGrant) -> Option<Within>,
    personal: bool,
) -> Result<bool> {
    let listed = |token: &PersonalAccessToken| match token.api.as_ref().map(|grant| held(&grant.translated())) {
        Some(Some(Within::Listed(places))) => places,
        Some(None | Some(Within::Own)) | None => BTreeSet::new(),
    };
    let had = before.map(listed).unwrap_or_default();
    for place in listed(after).difference(&had) {
        let own = personal && *place == after.owner_uid;
        if !own && group_in_reach(ctx, after, place).await?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `token` names a group with a lower ceiling than one it is inside.
/// That reads as if it held the token back there, and wouldn't for a group made
/// again under the same name.
async fn lowers_inside(ctx: &AppContext, token: &PersonalAccessToken) -> Result<bool> {
    if token.namespaces.len() < 2 {
        return Ok(false);
    }
    for (place, ceiling) in &token.namespaces {
        let enclosing = enclosing(ctx, place).await?;
        let outside = enclosing
            .iter()
            .skip(1)
            .filter_map(|group| token.namespaces.get(&group.uid));
        if outside.max() > Some(ceiling) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `after` confines itself to paths of a repo in a place of its, which
/// reads as if it reached all of it, where `before` wasn't already: a repo can be
/// moved into a place later, and its paths can still be changed then.
async fn confined_in_place(
    ctx: &AppContext,
    before: Option<&PersonalAccessToken>,
    after: &PersonalAccessToken,
) -> Result<bool> {
    let Some(grant) = after.api.as_ref().filter(|_| !after.namespaces.is_empty()) else {
        return Ok(false);
    };
    let backend = ctx.backend();
    for repo in grant.paths.keys() {
        let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), repo.as_str(), &ctx.cipher).await?
        else {
            continue;
        };
        let held = async |token: &PersonalAccessToken| -> Result<bool> {
            let place = access::place_holding(backend.as_ref(), &ctx.cipher, token, &config).await?;
            Ok(place.is_some())
        };
        if !held(after).await? {
            continue;
        }
        let already = match before {
            Some(before) => super::edit::paths(before, repo).is_some() && held(before).await?,
            None => false,
        };
        if !already {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the places of `outer` hold every place of `inner`, at no lower a
/// ceiling: the same one, or a group it is inside.
pub(super) async fn covered(
    ctx: &AppContext,
    outer: &PersonalAccessToken,
    inner: &PersonalAccessToken,
) -> Result<bool> {
    for (namespace, ceiling) in &inner.namespaces {
        if ceiling_over(ctx, outer, namespace).await? < Some(*ceiling) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The ceiling `token` has over all of the place `namespace`, by the closest one
/// it names.
async fn ceiling_over(ctx: &AppContext, token: &PersonalAccessToken, namespace: &Uid) -> Result<Option<Permission>> {
    if let Some(&ceiling) = token.namespaces.get(namespace) {
        return Ok(Some(ceiling));
    }
    if token.namespaces.is_empty() {
        return Ok(None);
    }
    let enclosing = enclosing_inside(ctx, &token.owner_uid, namespace, token.namespaces.keys()).await?;
    Ok(enclosing
        .iter()
        .find_map(|group| token.namespaces.get(&group.uid))
        .copied())
}

/// Whether the group `uid` is one of `groups`, or inside one, for a token of
/// `owner` that asks: see [`enclosing_inside`].
pub(super) async fn is_within(ctx: &AppContext, owner: &Uid, uid: &Uid, groups: &BTreeSet<Uid>) -> Result<bool> {
    Ok(enclosing_inside(ctx, owner, uid, groups)
        .await?
        .iter()
        .any(|group| groups.contains(&group.uid)))
}

/// What the place `namespace` of `token` is called now; `None` when it gives the
/// token nothing: a group that is gone, or that its owner is no longer in.
///
/// # Errors
///
/// Storage or decryption failures.
pub async fn place_name(ctx: &AppContext, token: &PersonalAccessToken, namespace: &Uid) -> Result<Option<String>> {
    if *namespace == token.owner_uid {
        let owner = access::resolve_user_uid(ctx.backend().as_ref(), &ctx.cipher, namespace).await?;
        return Ok(owner.map(|owner| owner.username));
    }
    Ok(group_in_reach(ctx, token, namespace).await?.map(|group| group.name))
}

/// The place called `name` that a token of `owner` may be given: their personal
/// namespace or a group they are a member of. `None` alike for any other and for
/// one that doesn't exist.
///
/// # Errors
///
/// Storage or decryption failures.
pub async fn place_named(ctx: &AppContext, owner: &User, name: &str) -> Result<Option<Uid>> {
    if name == owner.username {
        return Ok(Some(owner.uid.clone()));
    }
    let backend = ctx.backend();
    let Some(group) = access::get_group(backend.as_ref(), &ctx.cipher, name).await?.0 else {
        return Ok(None);
    };
    let enclosing = access::enclosing_groups(backend.as_ref(), &ctx.cipher, &group.name, &group.uid).await?;
    Ok(access::is_group_member(&owner.uid, &enclosing).then_some(group.uid))
}

/// Every repo `token` names and every one its places may hold, for a listing to
/// check one by one: by an index that can be behind, so one can be missing, or
/// have left or been deleted.
///
/// # Errors
///
/// Storage or decryption failures.
pub async fn candidate_repos(ctx: &AppContext, token: &PersonalAccessToken) -> Result<BTreeSet<Uid>> {
    let mut repos: BTreeSet<Uid> = token.scopes.keys().cloned().collect();
    if token.namespaces.is_empty() {
        return Ok(repos);
    }
    let backend = ctx.backend();
    let mut groups = Vec::with_capacity(token.namespaces.len());
    for place in token.namespaces.keys() {
        if *place == token.owner_uid {
            let owner = OwnerRef::User(place.clone());
            repos.extend(settings::list_owned_repo_uids(backend.as_ref(), &owner).await?);
        } else {
            groups.extend(group_in_reach(ctx, token, place).await?);
        }
    }
    for group in group::with_subgroups(ctx, groups).await? {
        let owner = OwnerRef::Group(group.uid);
        repos.extend(settings::list_owned_repo_uids(backend.as_ref(), &owner).await?);
    }
    Ok(repos)
}
