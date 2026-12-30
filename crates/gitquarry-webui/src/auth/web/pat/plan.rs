//! What the create and edit forms ask for, resolved and checked but not
//! written: what both saving a token and showing it beforehand start from.

use super::failed;
use super::form::{AUTO, FILE, PACKAGES_AT, PLACE_ACCESS, PatForm, REPO_ACCESS, TIERS, Where};
use super::form::{CREATE_AT, GROUPS_AT};
use crate::webui::repo::can_view_repo;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, GrantError, Lifetime, LifetimeError, Selection};
use gitquarry_core::auth::entities::{ApiGrant, Permission, User};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Level, Permissions, Subject, Within};
use gitquarry_core::domain;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::validate::validate_tree_path;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Plan {
    pub(super) grant: Grant,
    pub(super) lifetime: Lifetime,
}

/// What a form gives access to.
pub(super) struct Grant {
    pub(super) repos: BTreeMap<Uid, Permission>,
    /// The name of every repo in `repos`.
    pub(super) names: BTreeMap<Uid, String>,
    pub(super) namespaces: BTreeMap<Uid, Permission>,
    /// The name of every place in `namespaces`.
    pub(super) places: BTreeMap<Uid, String>,
    /// `None` for a git token.
    pub(super) api: Option<ApiGrant>,
}

/// The token `form` asks for, its label aside.
///
/// # Errors
///
/// The message to show, naming the field at fault.
pub(super) async fn plan(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    form: &PatForm,
    locale: Locale,
) -> Result<Plan, String> {
    let grant = grant(ctx, headers, me, form, form.is_api(), me.is_admin, locale).await?;
    let lifetime = requested_lifetime(form, ctx.api_limits.max_token_lifetime_days(), locale)?;
    let selection = Selection {
        repos: grant.repos.clone(),
        namespaces: grant.namespaces.clone(),
    };
    pat::check_grant(&selection, grant.api.as_ref()).map_err(|e| refusal(&e, locale))?;
    lifetime
        .days_for(ctx, grant.api.as_ref())
        .map_err(|e| refusal(&e.into(), locale))?;
    Ok(Plan { grant, lifetime })
}

/// What `form` gives an API token, or a git one without `api`, resolved but
/// not checked by [`pat::check_grant`]. `anywhere` is whether it may say that
/// repos are created in any namespace.
///
/// # Errors
///
/// The message to show, naming the field at fault.
pub(super) async fn grant(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    form: &PatForm,
    api: bool,
    anywhere: bool,
    locale: Locale,
) -> Result<Grant, String> {
    let levels = if api {
        Some(
            form.levels()
                .map_err(|value| t::invalid_api_permission(locale, &value))?,
        )
    } else {
        None
    };
    let needed = levels.as_ref().map(needed_tier);
    let mut repos = BTreeMap::new();
    let mut names = BTreeMap::new();
    let picked = form
        .picked(REPO_ACCESS)
        .map(|(repo, access)| Ok((repo.to_string(), Ceiling::parse(access, needed, locale)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let by_hand = parse_scopes_field(&form.scopes, locale)?
        .into_iter()
        .map(|(repo, tier)| (repo, Ceiling::Tier(tier)));
    // What was written by hand goes last, to win over the list.
    for (repo, ceiling) in picked.into_iter().chain(by_hand) {
        let (uid, name) = resolve_repo(ctx, headers, &repo, t::repo_not_found, locale).await?;
        let ceiling = match ceiling {
            Ceiling::Tier(tier) => tier,
            Ceiling::Needed(needed) => {
                let held = access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, me, &name)
                    .await
                    .map_err(|e| failed(&e, locale))?;
                within(needed, held)
            }
        };
        repos.insert(uid.clone(), ceiling);
        names.insert(uid, name);
    }
    let mut namespaces = BTreeMap::new();
    let mut places = BTreeMap::new();
    for (name, access) in form.picked(PLACE_ACCESS) {
        let ceiling = Ceiling::parse(access, needed, locale)?;
        let uid = place(ctx, me, name, t::place_not_found, locale).await?;
        let ceiling = match ceiling {
            Ceiling::Tier(tier) => tier,
            Ceiling::Needed(needed) => {
                let owner = if uid == me.uid {
                    OwnerRef::User(uid.clone())
                } else {
                    OwnerRef::Group(uid.clone())
                };
                let held =
                    access::effective_namespace_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, me, &owner)
                        .await
                        .map_err(|e| failed(&e, locale))?;
                within(needed, held)
            }
        };
        namespaces.insert(uid.clone(), ceiling);
        places.insert(uid, name.to_string());
    }
    let api = match levels {
        Some(levels) => {
            let permissions = permissions(ctx, me, form, levels, anywhere, locale).await?;
            Some(ApiGrant {
                paths: resolve_paths(ctx, headers, form, locale).await?,
                ..ApiGrant::from(permissions)
            })
        }
        None if form.names_paths() => return Err(t::paths_on_git_token(locale)),
        None => None,
    };
    Ok(Grant {
        repos,
        names,
        namespaces,
        places,
        api,
    })
}

/// The ceiling one access control asks for.
#[derive(Clone, Copy)]
enum Ceiling {
    Tier(Permission),
    /// What the permissions over repos need.
    Needed(Permission),
}

impl Ceiling {
    fn parse(value: &str, needed: Option<Permission>, locale: Locale) -> Result<Self, String> {
        if value == AUTO {
            return needed.map(Ceiling::Needed).ok_or_else(|| t::auto_on_git_token(locale));
        }
        TIERS
            .iter()
            .find(|(known, _)| *known == value)
            .map(|(_, tier)| Ceiling::Tier(*tier))
            .ok_or_else(|| t::invalid_permission(locale, value))
    }
}

/// The most any permission over repos in `levels` asks of its owner there.
fn needed_tier(levels: &BTreeMap<Subject, Level>) -> Permission {
    CATALOGUE
        .iter()
        .filter(|entry| entry.subject.place() == gitquarry_core::auth::token_permissions::Place::Repos)
        .filter(|entry| levels.get(&entry.subject) == Some(&entry.level))
        .filter_map(|entry| entry.role)
        .max()
        .unwrap_or(Permission::Reporter)
}

/// `needed`, no higher than what the owner `held`, and never below the lowest
/// ceiling that opens anything.
fn within(needed: Permission, held: Option<Permission>) -> Permission {
    held.map_or(needed, |held| needed.min(held)).max(Permission::Reporter)
}

/// The permissions `levels` asks for and where `form` holds them.
async fn permissions(
    ctx: &AppContext,
    me: &User,
    form: &PatForm,
    levels: BTreeMap<Subject, Level>,
    anywhere: bool,
    locale: Locale,
) -> Result<Permissions, String> {
    let create_in = if levels.contains_key(&Subject::RepoCreate) {
        Some(creation_places(ctx, me, form, anywhere, locale).await?)
    } else {
        None
    };
    let packages_in = if levels.contains_key(&Subject::Packages) {
        let held = form.held_at(&form.packages_in, PACKAGES_AT);
        let missing = t::no_place_for_packages(locale);
        Some(held_within(ctx, me, held, missing, true, t::package_namespace_not_found, locale).await?)
    } else {
        None
    };
    let groups = if levels.contains_key(&Subject::Groups) {
        let held = form.held_at(&form.groups_in, GROUPS_AT);
        let missing = t::no_place_for_groups(locale);
        Some(held_within(ctx, me, held, missing, false, t::group_not_found, locale).await?)
    } else {
        None
    };
    let makes_repos = levels.contains_key(&Subject::RepoCreate) || levels.contains_key(&Subject::Fork);
    Ok(Permissions {
        adds_created: makes_repos && form.adds_created(),
        levels,
        create_in,
        packages_in,
        groups,
    })
}

async fn held_within(
    ctx: &AppContext,
    me: &User,
    held: Where<'_>,
    missing: String,
    personal: bool,
    not_found: fn(Locale, &str) -> String,
    locale: Locale,
) -> Result<Within, String> {
    let names = match held {
        Where::Own => return Ok(Within::Own),
        Where::Listed(names) if !names.is_empty() => names,
        Where::Listed(_) | Where::Unsaid | Where::Instance => return Err(missing),
    };
    let mut places = BTreeSet::new();
    for name in names {
        let uid = place(ctx, me, name, not_found, locale).await?;
        if !personal && uid == me.uid {
            return Err(not_found(locale, name));
        }
        places.insert(uid);
    }
    Ok(Within::Listed(places))
}

/// The uid of the place `name` of `me`'s. One `me` is not in gets the answer of
/// one that doesn't exist.
async fn place(
    ctx: &AppContext,
    me: &User,
    name: &str,
    not_found: fn(Locale, &str) -> String,
    locale: Locale,
) -> Result<Uid, String> {
    pat::place_named(ctx, me, name)
        .await
        .map_err(|e| failed(&e, locale))?
        .ok_or_else(|| not_found(locale, name))
}

/// Where `form` lets a token of `me` create repos. A namespace `me` doesn't own
/// gets the answer of one that doesn't exist.
async fn creation_places(
    ctx: &AppContext,
    me: &User,
    form: &PatForm,
    anywhere: bool,
    locale: Locale,
) -> Result<CreateIn, String> {
    let names = match form.held_at(&form.create_in, CREATE_AT) {
        Where::Own => return Ok(CreateIn::Own),
        Where::Instance if anywhere => return Ok(CreateIn::Instance),
        Where::Instance => return Err(t::owner_not_admin(locale)),
        Where::Listed(names) if !names.is_empty() => names,
        Where::Listed(_) | Where::Unsaid => return Err(t::no_place_to_create(locale)),
    };
    let mut places = BTreeSet::new();
    for name in names {
        let owner = domain::repo::token_repo_owner(ctx, me, &CreateIn::Own, name)
            .await
            .map_err(|e| failed(&e, locale))?
            .ok_or_else(|| t::create_namespace_not_owned(locale, name))?;
        let (OwnerRef::User(uid) | OwnerRef::Group(uid)) = owner;
        places.insert(uid);
    }
    Ok(CreateIn::Listed(places))
}
/// Parses the create form's `repo:permission, repo2:permission2` text —
/// same syntax `/_users`' bulk per-repo grants already use
/// (`auth::domain::user::parse_repos_field`) — into a scope map. `"*"` is
/// rejected explicitly rather than failing as a repo that doesn't exist: a PAT
/// can never scope to "every repo", same rule federation's own fine-grained
/// tokens follow.
fn parse_scopes_field(entry_list: &str, locale: Locale) -> Result<Vec<(String, Permission)>, String> {
    let mut entries = Vec::new();
    for entry in entry_list.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (repo, perm) = entry.split_once(':').ok_or_else(|| t::invalid_entry(locale, entry))?;
        let repo = repo.trim();
        if repo == "*" {
            return Err(t::no_wildcard(locale));
        }
        let perm = match perm.trim() {
            "guest" => Permission::Guest,
            "reporter" => Permission::Reporter,
            "developer" => Permission::Developer,
            "maintainer" => Permission::Maintainer,
            "owner" => Permission::Owner,
            other => return Err(t::invalid_permission(locale, other)),
        };
        entries.push((repo.to_string(), perm));
    }
    Ok(entries)
}

/// The uid and present name of the repo the form calls `name`. One this session can't open
/// gets the very answer of one that doesn't exist: the form would otherwise
/// tell any account which private repos there are. `not_found` words that
/// answer, so that it names the field `name` was typed in.
///
/// # Errors
///
/// The message to show, for a repo that isn't there or can't be opened, and
/// for a storage failure.
async fn resolve_repo(
    ctx: &AppContext,
    headers: &HeaderMap,
    name: &str,
    not_found: fn(Locale, &str) -> String,
    locale: Locale,
) -> Result<(Uid, String), String> {
    let backend = ctx.backend();
    if let Some(uid) = settings::resolve_repo_name(backend.as_ref(), &ctx.cipher, name)
        .await
        .map_err(|e| failed(&e, locale))?
        && let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher)
            .await
            .map_err(|e| failed(&e, locale))?
    {
        let viewable = can_view_repo(ctx, headers, name, &config)
            .await
            .map_err(|error| failed(error.cause(), locale))?;
        if viewable {
            return Ok((uid, config.full_name));
        }
    }
    Err(not_found(locale, name))
}

/// The path rows and then the by-hand list, one `repo:path` per line, into
/// each named repo's uid and its paths. A line is split at the first `:`,
/// which a repo name never holds and a path may. `domain::pat` refuses a repo
/// the token doesn't name.
async fn resolve_paths(
    ctx: &AppContext,
    headers: &HeaderMap,
    form: &PatForm,
    locale: Locale,
) -> Result<BTreeMap<Uid, BTreeSet<String>>, String> {
    let mut entries = Vec::new();
    for row in form.path_rows() {
        let path = if row.kind == FILE {
            if row.path.ends_with('/') {
                return Err(t::path_is_directory(locale, row.path));
            }
            row.path
        } else {
            // How a directory is usually written; the stored form has none.
            row.path.strip_suffix('/').unwrap_or(row.path)
        };
        if row.repo.is_empty() || path.is_empty() {
            return Err(t::path_row_incomplete(locale));
        }
        entries.push((row.repo, path));
    }
    for line in form.paths.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (repo, path) = line
            .split_once(':')
            .ok_or_else(|| t::invalid_path_entry(locale, line))?;
        entries.push((repo.trim(), path.trim()));
    }
    let mut paths = BTreeMap::<Uid, BTreeSet<String>>::new();
    for (repo, path) in entries {
        validate_tree_path(path).map_err(|_| t::invalid_path(locale, path))?;
        let (uid, _) = resolve_repo(ctx, headers, repo, t::path_repo_not_found, locale).await?;
        paths.entry(uid).or_default().insert(path.to_string());
    }
    Ok(paths)
}

pub(super) fn refusal(error: &anyhow::Error, locale: Locale) -> String {
    if let Some(&refused) = error.downcast_ref::<LifetimeError>() {
        return match refused {
            LifetimeError::ZeroDays => t::zero_days(locale),
            LifetimeError::AboveMax { requested, max } => t::above_max(locale, max, requested),
            LifetimeError::ExpiryRequired { max } => t::expiry_required(locale, max),
            LifetimeError::AboveRiskMax { max } => t::above_risk_max(locale, max),
        };
    }
    match error.downcast_ref::<GrantError>() {
        Some(GrantError::NoRepoScope) => t::no_repo_scope(locale),
        Some(GrantError::NoApiScope) => t::no_api_scope(locale),
        Some(GrantError::NoRepoForScope) => t::no_repo_for_scope(locale),
        Some(GrantError::PathRepoNotNamed) => t::path_repo_not_named(locale),
        Some(&GrantError::PathCount { max }) => t::path_count(locale, max),
        Some(GrantError::RootPath) => t::root_path(locale),
        Some(GrantError::UnknownPlace) => t::unknown_place(locale),
        Some(&GrantError::PlaceCount { max }) => t::place_count(locale, max),
        Some(GrantError::PlaceCeiling) => t::place_ceiling(locale),
        Some(GrantError::RepoCeiling) => t::repo_ceiling(locale),
        Some(GrantError::LowerInside) => t::lower_inside(locale),
        Some(GrantError::PathRepoInPlace) => t::path_repo_in_place(locale),
        Some(GrantError::NoPlaceToCreate) => t::no_place_to_create(locale),
        Some(GrantError::NoPlaceHeld) => t::no_place_held(locale),
        Some(GrantError::UnknownPlaceToCreate) => t::unknown_place_to_create(locale),
        Some(GrantError::OwnerNotAdmin) => t::owner_not_admin(locale),
        Some(GrantError::Unavailable(name)) => t::unavailable_permission(locale, name),
        None => failed(error, locale),
    }
}

/// The lifetime the form asks for. A number in `expires_days` wins
/// over the `lifetime` choice, since a browser keeps the preselected choice
/// when only the number was filled in; with neither, the default applies.
/// The maximum of what the token can do is enforced by `domain::pat`, not here.
pub(super) fn requested_lifetime(form: &PatForm, max: Option<u32>, locale: Locale) -> Result<Lifetime, String> {
    let days = |raw: &str| {
        raw.parse()
            .map(Lifetime::Days)
            .map_err(|_| t::invalid_days(locale, raw))
    };
    match (form.lifetime.as_str(), form.expires_days.trim()) {
        (_, typed) if !typed.is_empty() => days(typed),
        ("", _) => Ok(Lifetime::Default),
        ("custom", _) => Err(t::enter_days(locale)),
        ("never", _) => Ok(Lifetime::NoExpiry),
        ("max", _) => max.map(Lifetime::Days).ok_or_else(|| t::no_maximum(locale)),
        (preset, _) => days(preset),
    }
}
