//! What a token may do, as `whoami` and `/tokens` answer it and as a `PATCH`
//! takes it: `permissions`, from a resource to a level, which joined by a `:` are
//! the names of [`CATALOGUE`], and where each one that isn't about repos is held.

use super::error::{ApiError, ErrorCode};
use crate::auth::domain::pat::MAX_PLACES_PER_TOKEN;
use crate::auth::entities::{ApiGrant, ApiScope, PersonalAccessToken};
use crate::auth::token_permissions::{CATALOGUE, CreateIn, Level, Permissions, Risk, Subject, Within, permission_name};
use crate::storage::uid::Uid;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// `permissions` is `null` for a git token, which has none of the rest either.
#[derive(Serialize)]
pub(super) struct GrantBody {
    permissions: Option<BTreeMap<String, String>>,
    class: Risk,
    create_in: Option<CreateIn>,
    packages_in: Option<Within>,
    groups: Option<Within>,
    adds_created: bool,
}

impl From<&PersonalAccessToken> for GrantBody {
    fn from(token: &PersonalAccessToken) -> Self {
        let Some(grant) = &token.api else {
            return GrantBody {
                permissions: None,
                class: Risk::Normal,
                create_in: None,
                packages_in: None,
                groups: None,
                adds_created: false,
            };
        };
        let class = grant.risk();
        // Exhaustive on purpose: a new field has to be judged here for whether an answer tells it.
        let ApiGrant {
            scopes: _,
            permissions,
            paths: _,
            create_in,
            packages_in,
            groups,
            adds_created,
        } = grant.translated().into_owned();
        let named = permissions.into_iter().filter_map(|(subject, level)| {
            let name = permission_name(subject, level);
            name.split_once(':')
                .map(|(resource, level)| (resource.to_string(), level.to_string()))
        });
        GrantBody {
            permissions: Some(named.collect()),
            class,
            create_in,
            packages_in,
            groups,
            adds_created,
        }
    }
}

/// A place of a [`GrantChange`], its uids as sent.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Places {
    Instance,
    Own,
    Listed(Vec<String>),
}

/// What a request changes of [`GrantBody`]; what is `None` was left out.
pub(super) struct GrantChange {
    /// The names of releases up to 0.8.0, which say all of the rest at once.
    pub(super) scopes: Option<BTreeSet<ApiScope>>,
    pub(super) permissions: Option<BTreeMap<String, String>>,
    pub(super) create_in: Option<Places>,
    pub(super) packages_in: Option<Places>,
    pub(super) groups: Option<Places>,
    pub(super) adds_created: Option<bool>,
}

fn invalid(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
}

/// The uids of `raw`; `unknown` for one that isn't a uid, since it goes on to
/// name an object. Capped before anything is read for each.
pub(super) fn place_uids<'a>(
    raw: impl ExactSizeIterator<Item = &'a str>,
    unknown: impl Fn() -> ApiError,
) -> Result<Vec<Uid>, ApiError> {
    if raw.len() > MAX_PLACES_PER_TOKEN {
        return Err(invalid(format!(
            "a token names at most {MAX_PLACES_PER_TOKEN} groups and namespaces"
        )));
    }
    raw.map(|uid| super::repos::parse_uid(uid).ok_or_else(&unknown))
        .collect()
}

/// How much an answer repeats of a name there isn't, which can be as long as the
/// request; every one there is fits.
const SHOWN_NAME: usize = 64;

fn levels(named: &BTreeMap<String, String>) -> Result<BTreeMap<Subject, Level>, ApiError> {
    let mut levels = BTreeMap::new();
    for (resource, level) in named {
        let name = format!("{resource}:{level}");
        let entry = CATALOGUE.iter().find(|entry| entry.name == name).ok_or_else(|| {
            let shown: String = name.chars().take(SHOWN_NAME).collect();
            invalid(format!("there is no permission `{shown}`"))
                .with_hint("`TokenPermissions` in `GET /_api/v1/openapi.json` lists them")
        })?;
        levels.insert(entry.subject, entry.level);
    }
    Ok(levels)
}

fn listed(uids: Vec<String>, unknown: impl Fn() -> ApiError) -> Result<BTreeSet<Uid>, ApiError> {
    let uids = place_uids(uids.iter().map(String::as_str), unknown)?;
    Ok(uids.into_iter().collect())
}

/// `places` of `field`, which is never `instance`.
fn within(places: Option<Places>, field: &str, unknown: impl Fn() -> ApiError) -> Result<Option<Within>, ApiError> {
    places
        .map(|places| match places {
            Places::Own => Ok(Within::Own),
            Places::Listed(uids) => listed(uids, unknown).map(Within::Listed),
            Places::Instance => Err(invalid(format!("`{field}` is `own` or `listed`"))),
        })
        .transpose()
}

/// Where a permission is held after a change: where it says, or where it was.
/// Saying where one the token won't have is held is refused, not ignored.
fn held_in<T>(given: Option<T>, before: Option<T>, held: bool, field: &str, name: &str) -> Result<Option<T>, ApiError> {
    if given.is_some() && !held {
        return Err(invalid(format!(
            "`{field}` says where `{name}` is held, and the token would not have it"
        )));
    }
    Ok(given.or(before).filter(|_| held))
}

impl GrantChange {
    /// What it makes of a token with `held`, `None` if it changes none of it. A
    /// permission left out of a new set takes with it where it was held; one that
    /// is new to the token and held somewhere needs to be told where.
    ///
    /// `owner_is_admin` is whether the token's owner is an instance admin, and
    /// `unknown` the answer to a uid that isn't one.
    ///
    /// # Errors
    ///
    /// `invalid_parameter` for a set that contradicts itself or names a permission
    /// there isn't, and whatever `unknown` gives.
    pub(super) fn permissions(
        self,
        held: &ApiGrant,
        owner_is_admin: bool,
        unknown: impl Fn() -> ApiError,
    ) -> Result<Option<Permissions>, ApiError> {
        let GrantChange {
            scopes,
            permissions,
            create_in,
            packages_in,
            groups,
            adds_created,
        } = self;
        let given = permissions.is_some()
            || create_in.is_some()
            || packages_in.is_some()
            || groups.is_some()
            || adds_created.is_some();
        // `packages_in` goes with `scopes` as well, whose names don't say whose.
        let beyond_names = permissions.is_some() || create_in.is_some() || groups.is_some() || adds_created.is_some();
        if scopes.is_some() && beyond_names {
            return Err(invalid(
                "`scopes` is the older way to say what a token may do, and says all of it but `packages_in`: leave \
                 the rest out",
            )
            .with_hint("send `permissions`, with `create_in`, `packages_in`, `groups` and `adds_created` as needed"));
        }
        if scopes.is_none() && !given {
            return Ok(None);
        }
        let before = held.translated().into_owned();
        if let Some(scopes) = scopes {
            let mut named = Permissions::from(scopes).keeping_creation(held).keeping_lists(held);
            let asks = named.levels.contains_key(&Subject::Packages);
            let packages_in = within(packages_in, "packages_in", &unknown)?;
            // The translation says every namespace, which only a token that has
            // packages already may be taken to mean.
            let has = before.permissions.contains_key(&Subject::Packages) && before.packages_in.is_some();
            if asks && packages_in.is_none() && !has {
                return Err(invalid(
                    "`scopes` with packages gives the token packages it doesn't have: say whose in `packages_in`",
                )
                .with_hint("`\"packages_in\": {\"listed\": [uid, ...]}`, or `\"own\"` for all the owner reaches"));
            }
            let kept = named.packages_in.take();
            named.packages_in = held_in(packages_in, kept, asks, "packages_in", "packages")?;
            return Ok(Some(named));
        }
        let levels = match permissions {
            Some(named) => levels(&named)?,
            None => before.permissions,
        };
        let has = |subject| levels.contains_key(&subject);
        let packages_in = within(packages_in, "packages_in", &unknown)?;
        let groups = within(groups, "groups", &unknown)?;
        let create_in = create_in
            .map(|places| match places {
                Places::Own => Ok(CreateIn::Own),
                Places::Listed(uids) => listed(uids, &unknown).map(CreateIn::Listed),
                // As a permission over the instance: it would start to work, unseen,
                // the day its owner was made an admin.
                Places::Instance if !owner_is_admin && before.create_in != Some(CreateIn::Instance) => Err(invalid(
                    "only the token of an instance admin may create repos in any namespace",
                )),
                Places::Instance => Ok(CreateIn::Instance),
            })
            .transpose()?;
        let makes_repos = has(Subject::RepoCreate) || has(Subject::Fork);
        if adds_created == Some(true) && !makes_repos {
            return Err(invalid(
                "`adds_created` is about the repos the token makes, which takes `repo:create` or `fork:write`",
            ));
        }
        Ok(Some(Permissions {
            create_in: held_in(
                create_in,
                before.create_in,
                has(Subject::RepoCreate),
                "create_in",
                "repo:create",
            )?,
            packages_in: held_in(
                packages_in,
                before.packages_in,
                has(Subject::Packages),
                "packages_in",
                "packages",
            )?,
            groups: held_in(groups, before.groups, has(Subject::Groups), "groups", "groups")?,
            adds_created: adds_created.unwrap_or(before.adds_created && makes_repos),
            levels,
        }))
    }
}
