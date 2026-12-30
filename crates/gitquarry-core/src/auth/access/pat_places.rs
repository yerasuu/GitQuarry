//! What the selection of a [`PersonalAccessToken`] gives on a repo: the repos
//! it names, and those in the groups and the personal namespace it names
//! ([`PersonalAccessToken::namespaces`]); and whose packages it reaches.
//!
//! Which place a repo or a namespace is in is read from the bucket each time and told by uid
//! all the way up. A name says nothing: another group or account can have taken
//! it, and with it the repos somebody left there.

use super::groups::{enclosing_groups, resolve_group_uid};
use super::pat::get_pat;
use super::permissions::is_group_member;
use super::users::{get_user, resolve_user_uid};
use crate::app::AppContext;
use crate::auth::entities::{Permission, PersonalAccessToken};
use crate::auth::token_permissions::Within;
use crate::crypto::Cipher;
use crate::storage::Backend;
use crate::storage::entities::{OwnerRef, RepoConfig};
use crate::storage::settings::find_repo_config;
use crate::storage::uid::Uid;
use anyhow::Result;

/// The most the selection of `token` gives on the repo `repo_uid`, for git and
/// API tokens alike; `None` for a repo it doesn't reach. An API token's
/// permissions and the owner's own access cap it further.
///
/// A repo the token names and that is also in a place of its has the higher of
/// the two ceilings, unless the token is confined to paths there: then it is as
/// if no place held the repo, or moving it into one would open all of it.
///
/// # Errors
///
/// The repo, or a group it is in, can't be read.
pub async fn token_ceiling(
    backend: &dyn Backend,
    cipher: &Cipher,
    token: &PersonalAccessToken,
    repo_uid: &Uid,
) -> Result<Option<Permission>> {
    let named = token.scopes.get(repo_uid).copied();
    let confined = token
        .api
        .as_ref()
        .is_some_and(|grant| grant.paths.contains_key(repo_uid));
    if confined {
        return Ok(named);
    }
    Ok(named.max(token_place_ceiling(backend, cipher, token, repo_uid).await?))
}

/// [`token_ceiling`] on a uid that a client sent. For one the token doesn't name
/// and that isn't in a place of its, the bucket is asked for as many objects that
/// are there, and as many that aren't, whether or not there is such a repo: how
/// long a refusal takes would otherwise tell a token kept to some namespaces which
/// repos exist outside them. `None` also for a soft-deleted repo of a place.
///
/// The repo's config is read past the caches, which only ever have one that exists.
///
/// # Errors
///
/// As [`token_ceiling`].
pub(crate) async fn token_ceiling_on_sent(
    ctx: &AppContext,
    token: &PersonalAccessToken,
    repo_uid: &Uid,
) -> Result<Option<Permission>> {
    let backend = ctx.backend();
    if !token.namespaces.is_empty() && !token.scopes.contains_key(repo_uid) {
        // Before the repo, and so the same reads for any uid.
        let places = places_in_reach(backend.as_ref(), &ctx.cipher, token).await?;
        let latest = ctx.latest_backend();
        let found = find_repo_config(latest.as_ref(), repo_uid.as_str(), &ctx.cipher).await?;
        let exists = found.is_some();
        if !found.is_some_and(|(config, _etag)| may_be_in(&places, &config)) {
            if exists {
                find_repo_config(latest.as_ref(), Uid::new().as_str(), &ctx.cipher).await?;
            } else {
                get_pat(latest.as_ref(), &ctx.cipher, token.uid.as_str()).await?;
            }
            return Ok(None);
        }
    }
    token_ceiling(backend.as_ref(), &ctx.cipher, token, repo_uid).await
}

/// A place of a token by its uid and the name it has now.
struct PlaceName {
    uid: Uid,
    name: String,
}

/// The places of `token` that give it anything: those there still are, and of the
/// groups, those its owner is a member of.
async fn places_in_reach(
    backend: &dyn Backend,
    cipher: &Cipher,
    token: &PersonalAccessToken,
) -> Result<Vec<PlaceName>> {
    let named = token.namespaces.keys().map(async |uid| -> Result<Option<PlaceName>> {
        let name = if *uid == token.owner_uid {
            resolve_user_uid(backend, cipher, uid).await?.map(|user| user.username)
        } else {
            match resolve_group_uid(backend, cipher, uid).await? {
                Some(group) => {
                    let enclosing = enclosing_groups(backend, cipher, &group.name, uid).await?;
                    is_group_member(&token.owner_uid, &enclosing).then_some(group.name)
                }
                None => None,
            }
        };
        Ok(name.map(|name| PlaceName { uid: uid.clone(), name }))
    });
    let places = futures::future::try_join_all(named).await?;
    Ok(places.into_iter().flatten().collect())
}

/// Whether the repo of `config` could be in one of `places`, by what its config
/// says alone. Never `false` for one that [`place_holding`] finds in one.
fn may_be_in(places: &[PlaceName], config: &RepoConfig) -> bool {
    let Some((namespace, _slug)) = config.full_name.rsplit_once('/') else {
        return false;
    };
    config.deleted_at.is_none()
        && places.iter().any(|place| match &config.owner {
            Some(OwnerRef::Group(owner)) if place.name == namespace => place.uid == *owner,
            Some(OwnerRef::Group(_)) => is_name_within(&place.name, namespace),
            Some(OwnerRef::User(owner)) => place.uid == *owner && place.name == namespace,
            None => false,
        })
}

/// Whether the group called `name` is the one called `place` or inside it, going
/// by the names alone.
pub(crate) fn is_name_within(place: &str, name: &str) -> bool {
    name.strip_prefix(place)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The ceiling the places of `token` have over the repo `repo_uid`. Being of all
/// of it, it doesn't count where the token is confined to paths, which
/// [`token_ceiling`] sees to.
///
/// # Errors
///
/// As [`token_ceiling`].
pub(crate) async fn token_place_ceiling(
    backend: &dyn Backend,
    cipher: &Cipher,
    token: &PersonalAccessToken,
    repo_uid: &Uid,
) -> Result<Option<Permission>> {
    if token.namespaces.is_empty() {
        return Ok(None);
    }
    let Some((config, _etag)) = find_repo_config(backend, repo_uid.as_str(), cipher).await? else {
        return Ok(None);
    };
    let place = place_holding(backend, cipher, token, &config).await?;
    Ok(place.map(|(_, ceiling)| ceiling))
}

/// The place of `token` that the repo of `config` is in, with its ceiling: the
/// closest one, if several contain it.
///
/// The repo has to be where its name says and belong to whoever has that name
/// now, and a group counts only while the token's owner is a member of it, there
/// or in one it is inside. What they reach in it some other way, such as a grant
/// on one repo or the tier they have everywhere, is not enough: whoever is taken
/// out of a group leaves no token behind in it.
///
/// # Errors
///
/// The account or a group can't be read.
pub(crate) async fn place_holding(
    backend: &dyn Backend,
    cipher: &Cipher,
    token: &PersonalAccessToken,
    config: &RepoConfig,
) -> Result<Option<(Uid, Permission)>> {
    let Some((namespace, _slug)) = config.full_name.rsplit_once('/') else {
        return Ok(None);
    };
    match &config.owner {
        Some(OwnerRef::User(uid)) if *uid == token.owner_uid => {
            let Some(&ceiling) = token.namespaces.get(uid) else {
                return Ok(None);
            };
            let (account, _etag) = get_user(backend, cipher, namespace).await?;
            Ok(account
                .filter(|account| account.uid == *uid)
                .map(|account| (account.uid, ceiling)))
        }
        Some(OwnerRef::Group(uid)) => {
            let enclosing = enclosing_groups(backend, cipher, namespace, uid).await?;
            let closest = enclosing
                .iter()
                .enumerate()
                .find_map(|(at, group)| Some((at, group, *token.namespaces.get(&group.uid)?)));
            Ok(closest
                .filter(|(at, ..)| is_group_member(&token.owner_uid, &enclosing[*at..]))
                .map(|(_, group, ceiling)| (group.uid.clone(), ceiling)))
        }
        // Nobody else's personal namespace is ever a place, and a repo with no
        // owner on record can't be told by uid from one somebody left there.
        Some(OwnerRef::User(_)) | None => Ok(None),
    }
}

/// Whether `owner`, whose namespace a package belongs to, is one of `places` or a
/// group inside one. Anybody is [`Within::Own`]: how far the token's own owner
/// reaches is for the caller to ask.
///
/// # Errors
///
/// The group or one it is inside can't be read.
pub(crate) async fn is_place_within(
    backend: &dyn Backend,
    cipher: &Cipher,
    places: &Within,
    owner: &OwnerRef,
) -> Result<bool> {
    let places = match places {
        Within::Own => return Ok(true),
        Within::Listed(places) => places,
    };
    let group = match owner {
        OwnerRef::User(uid) => return Ok(places.contains(uid)),
        OwnerRef::Group(uid) => resolve_group_uid(backend, cipher, uid).await?,
    };
    let Some(group) = group else {
        return Ok(false);
    };
    let enclosing = enclosing_groups(backend, cipher, &group.name, &group.uid).await?;
    Ok(enclosing.iter().any(|group| places.contains(&group.uid)))
}
