//! What the flags of `create` and `edit` ask a token to reach.

use super::super::args;
use super::flags::Args;
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat;
use gitquarry_core::auth::entities::{ApiGrant, Permission, PersonalAccessToken, User};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Entry, Level, Permissions, Subject, Within};
use gitquarry_core::domain;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::validate::validate_tree_path;
use std::collections::{BTreeMap, BTreeSet};

/// The uid of the repo called `name`. One `user` can't open is as missing as
/// one that doesn't exist, as on `/_account/pat`: the token would be of no use
/// there.
pub(super) async fn viewable_repo(ctx: &AppContext, user: &User, name: &str) -> Result<Uid> {
    let backend = ctx.backend();
    if let Some(uid) = settings::resolve_repo_name(backend.as_ref(), &ctx.cipher, name).await?
        && let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await?
    {
        let viewable = if config.deleted_at.is_some() {
            user.is_admin
        } else {
            config.visibility != Visibility::Private
                || user.is_admin
                || access::effective_permission_for_user(backend.as_ref(), &ctx.cipher, user, name).await?
                    >= Some(Permission::Reporter)
        };
        if viewable {
            return Ok(uid);
        }
    }
    bail!("there is no repo '{name}' that '{}' can open", user.username)
}

/// What `--repo` was given, by uid.
pub(super) async fn named_repos(
    ctx: &AppContext,
    user: &User,
    entries: &[String],
) -> Result<BTreeMap<Uid, Permission>> {
    let mut repos = BTreeMap::new();
    for entry in entries {
        let (name, permission) = entry
            .split_once(':')
            .with_context(|| format!("--repo '{entry}' is not OWNER/NAME:PERMISSION"))?;
        let permission = args::permission(permission)?;
        let uid = viewable_repo(ctx, user, name).await?;
        ensure!(repos.insert(uid, permission).is_none(), "--repo names '{name}' twice");
    }
    Ok(repos)
}

/// The uid of the namespace `name`: `user`'s own, or a group they are in.
async fn namespace(ctx: &AppContext, user: &User, name: &str) -> Result<Uid> {
    pat::place_named(ctx, user, name)
        .await?
        .with_context(|| format!("'{}' is in no namespace called '{name}'", user.username))
}

/// What `--group` or `--add-group` was given, by uid.
pub(super) async fn named_places(
    ctx: &AppContext,
    user: &User,
    entries: &[String],
) -> Result<BTreeMap<Uid, Permission>> {
    let mut places = BTreeMap::new();
    for entry in entries {
        let (name, permission) = entry
            .split_once(':')
            .with_context(|| format!("--group '{entry}' is not NAMESPACE:PERMISSION"))?;
        let permission = args::permission(permission)?;
        let uid = namespace(ctx, user, name).await?;
        ensure!(places.insert(uid, permission).is_none(), "--group names '{name}' twice");
    }
    Ok(places)
}

/// The namespaces an edit leaves `token` with; `None` to leave them alone.
pub(super) async fn edited_places(
    ctx: &AppContext,
    user: &User,
    args: &Args,
    token: &PersonalAccessToken,
) -> Result<Option<BTreeMap<Uid, Permission>>> {
    if !args.added_groups.is_empty() {
        let mut places = token.namespaces.clone();
        places.extend(named_places(ctx, user, &args.added_groups).await?);
        return Ok(Some(places));
    }
    if args.groups.is_empty() {
        return Ok(None);
    }
    named_places(ctx, user, &args.groups).await.map(Some)
}

/// What `--path` was given, by the uid of its repo.
pub(super) async fn named_paths(
    ctx: &AppContext,
    user: &User,
    entries: &[String],
) -> Result<BTreeMap<Uid, BTreeSet<String>>> {
    let mut paths = BTreeMap::<Uid, BTreeSet<String>>::new();
    for entry in entries {
        // The first `:`, which a repo's name never holds and a path may.
        let (name, path) = entry
            .split_once(':')
            .with_context(|| format!("--path '{entry}' is not OWNER/NAME:PATH"))?;
        validate_tree_path(path)?;
        let uid = viewable_repo(ctx, user, name).await?;
        paths.entry(uid).or_default().insert(path.to_string());
    }
    Ok(paths)
}

/// A level for each resource of `entries`.
fn levels_of(entries: impl IntoIterator<Item = &'static Entry>) -> Result<BTreeMap<Subject, Level>> {
    let mut levels = BTreeMap::new();
    for entry in entries {
        let other = levels.insert(entry.subject, entry.level);
        ensure!(
            other.is_none_or(|level| level == entry.level),
            "--permission names a resource twice: give it one level, and `write` includes `read`"
        );
    }
    Ok(levels)
}

/// What the flags say the token is to have before anything of where. `before` is
/// what an edited token has.
fn asked(args: &Args, before: Option<&ApiGrant>) -> Result<Permissions> {
    if !args.scopes.is_empty() {
        return Ok(Permissions::from(args.scopes.clone()));
    }
    let mut permissions = Permissions::default();
    if let Some(used) = args.used {
        permissions.levels = levels_of(CATALOGUE.iter().filter(|e| used.permissions.contains(&e.name)))?;
        permissions.adds_created = used.adds_created;
    } else if !args.permissions.is_empty() {
        permissions.levels = levels_of(args.permissions.iter().copied())?;
    } else if let Some(before) = before {
        permissions.levels.clone_from(&before.permissions);
        for entry in &args.removed {
            ensure!(
                before.permissions.get(&entry.subject) >= Some(&entry.level),
                "the token doesn't have {}",
                entry.name
            );
            // The whole resource: taking `write` never leaves a `read` nobody asked to keep.
            permissions.levels.remove(&entry.subject);
        }
    }
    Ok(permissions)
}

/// Where the flags hold a permission over groups or namespaces, `None` if they
/// don't say.
struct Held<'a> {
    names: &'a [String],
    anywhere: bool,
    flags: &'static str,
    /// What to say of them in a token without the permission.
    unused: &'static str,
}

impl Held<'_> {
    fn is_said(&self) -> bool {
        self.anywhere || !self.names.is_empty()
    }

    /// Where `subject` is held in a token with `levels`: where the flags say, or
    /// `kept`; an error if neither does.
    async fn within(
        &self,
        ctx: &AppContext,
        user: &User,
        levels: &BTreeMap<Subject, Level>,
        subject: Subject,
        kept: Option<Within>,
    ) -> Result<Option<Within>> {
        let Held {
            names,
            anywhere,
            flags,
            unused,
        } = *self;
        if !levels.contains_key(&subject) {
            ensure!(!self.is_said(), "{unused}");
            return Ok(None);
        }
        ensure!(names.is_empty() || !anywhere, "{flags}: give one and not the other");
        if anywhere {
            return Ok(Some(Within::Own));
        }
        if names.is_empty() {
            return kept.map(Some).with_context(|| {
                format!("that permission needs {flags}: a namespace, or all of the account's, one and not the other")
            });
        }
        let mut places = BTreeSet::new();
        for name in names {
            places.insert(namespace(ctx, user, name).await?);
        }
        Ok(Some(Within::Listed(places)))
    }
}

/// The permissions the flags leave the token with and where, `None` if they say
/// nothing of them. `token` is the one edited. With `--permission`, where one the
/// token had already is held stays; one it gets has to be told. `--scope` says
/// all of it anew, as it always did.
pub(super) async fn permissions(
    ctx: &AppContext,
    user: &User,
    args: &Args,
    token: Option<&PersonalAccessToken>,
) -> Result<Option<Permissions>> {
    let packages = Held {
        names: &args.packages_in,
        anywhere: args.packages_anywhere,
        flags: "--packages-in NAMESPACE, or --packages-anywhere",
        unused: "--packages-in and --packages-anywhere need packages:read or packages:write",
    };
    let groups = Held {
        names: &args.groups_in,
        anywhere: args.groups_anywhere,
        flags: "--groups-in GROUP, or --groups-anywhere",
        unused: "--groups-in and --groups-anywhere need groups:read or groups:write",
    };
    let replaces = !args.permissions.is_empty() || !args.scopes.is_empty() || args.used.is_some();
    let says = replaces
        || !args.removed.is_empty()
        || !args.create_in.is_empty()
        || args.add_created
        || packages.is_said()
        || groups.is_said();
    // A git use has none, and neither do the flags of a git token.
    if !says || args.used.is_some_and(|used| used.permissions.is_empty()) && !says_where(args) {
        return Ok(None);
    }
    let before = token
        .and_then(|token| token.api.as_ref())
        .map(|grant| grant.translated().into_owned());
    ensure!(
        args.removed.is_empty() || before.is_some(),
        "a git token has no permissions"
    );
    let mut asked = asked(args, before.as_ref())?;
    let older = !args.scopes.is_empty();
    let kept = before.as_ref().filter(|_| !older);
    let has = |subject| kept.filter(|before| before.permissions.contains_key(&subject));

    let creates = asked.levels.contains_key(&Subject::RepoCreate);
    if args.create_in.is_empty() {
        if !older {
            let held = has(Subject::RepoCreate).and_then(|before| before.create_in.clone());
            asked.create_in = creates.then(|| held.unwrap_or(CreateIn::Own));
        }
    } else {
        ensure!(creates, "--create-in needs the permission repo:create");
        let mut places = BTreeSet::new();
        for namespace in &args.create_in {
            let owner = domain::repo::token_repo_owner(ctx, user, &CreateIn::Own, namespace)
                .await?
                .with_context(|| format!("'{}' owns no namespace called '{namespace}'", user.username))?;
            let (OwnerRef::User(uid) | OwnerRef::Group(uid)) = owner;
            places.insert(uid);
        }
        asked.create_in = Some(CreateIn::Listed(places));
    }
    // Never what the older names say of packages, which is every namespace.
    let kept_packages = has(Subject::Packages).and_then(|before| before.packages_in.clone());
    asked.packages_in = packages
        .within(ctx, user, &asked.levels, Subject::Packages, kept_packages)
        .await?;
    let kept_groups = if older {
        asked.groups.take()
    } else {
        has(Subject::Groups).and_then(|before| before.groups.clone())
    };
    asked.groups = groups
        .within(ctx, user, &asked.levels, Subject::Groups, kept_groups)
        .await?;
    let makes_repos = creates || asked.levels.contains_key(&Subject::Fork);
    ensure!(
        makes_repos || !args.add_created,
        "--add-created needs the permission repo:create or fork:write"
    );
    let added = args.add_created || asked.adds_created || kept.is_some_and(|before| before.adds_created);
    asked.adds_created = added && makes_repos;
    Ok(Some(asked))
}

/// Whether any flag says where a permission is held.
fn says_where(args: &Args) -> bool {
    !args.create_in.is_empty()
        || args.add_created
        || !args.packages_in.is_empty()
        || args.packages_anywhere
        || !args.groups_in.is_empty()
        || args.groups_anywhere
}
