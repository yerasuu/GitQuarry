//! `gitquarry token`: what `/_account/pat` does for its own account, done by
//! the operator for any account, through the same
//! [`gitquarry_core::auth::domain::pat`].

use super::secret_output::{self, Choice, Destination};
use super::{args, operator};
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, EditedBy, Lifetime, Widening};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken, User};
use gitquarry_core::auth::token_permissions::{CreateIn, Permissions, Reach, Within};
use gitquarry_core::domain;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::validate::validate_tree_path;
use std::collections::{BTreeMap, BTreeSet};

const USAGE: &str = "\
usage:
  gitquarry token create --user NAME --label TEXT [--repo OWNER/NAME:PERMISSION]...
                         [--scope SCOPE]... [--path OWNER/NAME:PATH]...
                         [--create-in NAMESPACE]... [--add-created]
                         [--packages-in NAMESPACE]... [--packages-anywhere]
                         [--expires-days N | --no-expiry] [--bucket NAME]
                         (--out FILE | --copy | --show)
  gitquarry token edit UID --user NAME [--label TEXT] [--repo OWNER/NAME:PERMISSION]...
                       [--scope SCOPE]... [--path OWNER/NAME:PATH]...
                       [--create-in NAMESPACE]... [--add-created]
                       [--packages-in NAMESPACE]... [--packages-anywhere]
                       [--whole-repo OWNER/NAME]... [--expires-days N | --no-expiry]
                       [--yes] [--bucket NAME]
  gitquarry token list --user NAME [--bucket NAME]
  gitquarry token revoke UID --user NAME [--bucket NAME]
Each of them also takes [--config PATH].

Manages an account's personal access tokens, as its own /_account/pat page
does. `create` gives the token out only this once, to where --out, --copy or
--show says, and creates nothing without one of them. `edit`
keeps the token itself, so what uses it goes on working.

Without --scope it is a git token, for clone and push over HTTP; with one or
more, an API token, for gq, /_api/v1 and /_packages:
  repo:read       read code, history, merge requests and releases
  repo:write      that, and commit, open and review merge requests, fork and
                  publish releases; it does not merge
  repo:merge      read the repo and merge merge requests, nothing else
  repo:admin      everything in the repo and its settings; while an instance
                  admin, creating repos anywhere too
  repo:create     create empty repos in the account's namespace and the groups
                  it owns, and nothing else: not even read the ones it creates
  tracker:read    read issues, the board and milestones
  tracker:write   that, and create, edit, comment on and move issues
  packages:read   download packages, in the namespaces told below
  packages:write  that, and publish and delete them
  account:read    read the account's profile, tokens (no secret) and groups
  account:write   that, and change the profile and tokens, not the groups
  admin:read      read every user, group and token, while an instance admin
  admin:write     that, and change them

--repo names a repo the account can open and the most the token may do in
it: reporter to read, developer to read and write, maintainer or owner for
its settings too. A git token needs at least one,
and so do the repo and tracker scopes; the others need none. No scope or
permission gives more than the account itself has.

--path confines an API token to part of a repo also named with --repo: a
directory and all it holds, or one file, from the repo's root and with no
leading /. Without it the token reaches the whole repo.

--create-in keeps repo:create to one of those namespaces, by name: the
account's own, or a group with those inside it. Repeat it for more; without it
all of them count, those to come included. --add-created lets the token add the
repos it creates to itself ('gq token add-repo'), to use its other scopes on
them; with both, those scopes need no --repo.

--packages-in keeps the packages scopes to one of those namespaces, by name:
the account's own, or a group it is a member of with those inside it. Repeat it
for more. --packages-anywhere holds them over all of them instead, those to come
included. A packages scope needs one or the other.

A token lives 90 days unless told otherwise, or 30 with repo:admin,
repo:create, admin:read or admin:write, and never longer than `[api]` allows:
max_token_lifetime_days (365), max_sensitive_token_lifetime_days (90) with
repo:admin or repo:create, and max_admin_token_lifetime_days (30) with admin:read or
admin:write. --no-expiry needs the first set to 0, and none of those scopes.

`edit` changes what is given and leaves the rest. Any --repo, or any --scope,
takes the place of all the token has, so --create-in and --add-created are
given again with --scope repo:create, and --packages-in or --packages-anywhere
with a packages scope. --path takes the place of a repo's own
paths, and --whole-repo lifts them. --expires-days counts from now, up to the
same maxima, and never goes past max_token_lifetime_days after the token was
created. A token that already lasts longer than its maximum keeps its expiry
until an edit gives it more, which brings the expiry forward. A git token
stays one, and an expired token can't be edited. An edit that gives the token
more than it has, or more time, needs --yes: whoever may have copied it gets
that too.

Examples (each `create` also takes --out FILE, --copy or --show):
  clone and push
    gitquarry token create --user alice --label laptop --repo alice/proj:developer
  read-only CI
    gitquarry token create --user alice --label ci --repo alice/proj:reporter
  gq, or an agent
    gitquarry token create --user alice --label gq --repo alice/proj:developer \\
      --scope repo:write --scope tracker:write
  gq, reading one directory only
    gitquarry token create --user alice --label docs --repo alice/proj:reporter \\
      --scope repo:read --path alice/proj:docs
  create repos in one group, and nothing else
    gitquarry token create --user alice --label new --scope repo:create \\
      --create-in team
  an agent that creates its own repos and works on them
    gitquarry token create --user alice --label agent --scope repo:create \\
      --scope repo:write --add-created
  publish one group's packages
    gitquarry token create --user alice --label npm --scope packages:write \\
      --packages-in team
  leave a token reading only one repo, for a week
    gitquarry token edit UID --user alice --repo alice/proj:reporter \\
      --expires-days 7";

#[derive(Default)]
struct Args {
    user: Option<String>,
    label: Option<String>,
    repos: Vec<String>,
    scopes: BTreeSet<ApiScope>,
    paths: Vec<String>,
    create_in: Vec<String>,
    add_created: bool,
    packages_in: Vec<String>,
    packages_anywhere: bool,
    whole_repos: Vec<String>,
    lifetime: Option<Lifetime>,
    uid: Option<String>,
    confirmed: bool,
    bucket: Option<String>,
    destination: Choice,
}

fn parse_scope(value: &str) -> Result<ApiScope> {
    ApiScope::ALL
        .into_iter()
        .find(|scope| scope.as_str() == value)
        .with_context(|| format!("unknown scope '{value}'\n\n{USAGE}"))
}

/// The flags of `command`; one that means nothing to it is refused rather than
/// ignored, so a `revoke --repo` never looks like it narrowed anything.
fn parse(command: &str, rest: &[String]) -> Result<Args> {
    let mut args = Args::default();
    let edit = command == "edit";
    let sets = edit || command == "create";
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--user" => args.user = Some(value()?),
            "--bucket" => args.bucket = Some(value()?),
            "--label" if sets => args.label = Some(value()?.trim().to_string()),
            "--repo" if sets => args.repos.push(value()?),
            "--path" if sets => args.paths.push(value()?),
            "--create-in" if sets => args.create_in.push(value()?),
            "--add-created" if sets => args.add_created = true,
            "--packages-in" if sets => args.packages_in.push(value()?),
            "--packages-anywhere" if sets => args.packages_anywhere = true,
            "--scope" if sets => {
                args.scopes.insert(parse_scope(&value()?)?);
            }
            "--expires-days" | "--no-expiry" if args.lifetime.is_some() => {
                bail!("--expires-days and --no-expiry: give one, once")
            }
            "--expires-days" if sets => {
                let days = value()?;
                let days = days
                    .parse()
                    .with_context(|| format!("--expires-days: '{days}' is not a number of days"))?;
                args.lifetime = Some(Lifetime::Days(days));
            }
            "--no-expiry" if sets => args.lifetime = Some(Lifetime::NoExpiry),
            "--whole-repo" if edit => args.whole_repos.push(value()?),
            "--yes" if edit => args.confirmed = true,
            "--out" if command == "create" => args.destination.out = Some(value()?.into()),
            "--copy" if command == "create" => args.destination.copy = true,
            "--show" if command == "create" => args.destination.show = true,
            uid if matches!(command, "edit" | "revoke") && !uid.starts_with('-') && args.uid.is_none() => {
                args.uid = Some(uid.to_string())
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    Ok(args)
}

pub async fn run(rest: &[String]) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        // stdout, not tracing, because --help output is the CLI's answer
        println!("{USAGE}\n\n{}", secret_output::USAGE);
        return Ok(());
    }
    let Some((command, rest)) = rest.split_first() else {
        bail!("missing subcommand\n\n{USAGE}");
    };
    if !matches!(command.as_str(), "create" | "edit" | "list" | "revoke") {
        bail!("unknown subcommand: {command}\n\n{USAGE}");
    }
    let mut args = parse(command, rest)?;
    let username = args.user.take().context("--user NAME is required")?;
    access::validate_username(&username)?;
    // Before the bucket is opened, so that nothing is made with nowhere to go.
    let destination = if command == "create" {
        Some(std::mem::take(&mut args.destination).prepare().await?)
    } else {
        None
    };
    let ctx = operator::instance(args.bucket.take()).await?;
    let user = access::get_user(ctx.backend().as_ref(), &ctx.cipher, &username)
        .await?
        .0
        .with_context(|| format!("no account is called '{username}'"))?;
    if let Some(destination) = destination {
        return create(&ctx, &user, args, destination).await;
    }
    match command.as_str() {
        "list" => list(&ctx, &user).await,
        _ => {
            let uid = args
                .uid
                .take()
                .context("missing the token's uid ('gitquarry token list' shows it)")?;
            if command == "edit" {
                edit(&ctx, &user, &uid, args).await
            } else {
                revoke(&ctx, &user, &uid).await
            }
        }
    }
}

/// The uid of the repo called `name`. One `user` can't open is as missing as
/// one that doesn't exist, as on `/_account/pat`: the token would be of no use
/// there.
async fn viewable_repo(ctx: &AppContext, user: &User, name: &str) -> Result<Uid> {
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
async fn named_repos(ctx: &AppContext, user: &User, entries: &[String]) -> Result<BTreeMap<Uid, Permission>> {
    let mut repos = BTreeMap::new();
    for entry in entries {
        let (name, permission) = entry
            .split_once(':')
            .with_context(|| format!("--repo '{entry}' is not OWNER/NAME:PERMISSION"))?;
        let permission = args::permission(permission)?;
        repos.insert(viewable_repo(ctx, user, name).await?, permission);
    }
    Ok(repos)
}

/// What `--path` was given, by the uid of its repo.
async fn named_paths(ctx: &AppContext, user: &User, entries: &[String]) -> Result<BTreeMap<Uid, BTreeSet<String>>> {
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

/// Where `--packages-in` and `--packages-anywhere` hold a packages scope; `None`
/// without one.
async fn packages_in(ctx: &AppContext, user: &User, args: &Args) -> Result<Option<Within>> {
    let scoped = [ApiScope::PackagesRead, ApiScope::PackagesWrite]
        .iter()
        .any(|scope| args.scopes.contains(scope));
    let named = !args.packages_in.is_empty();
    ensure!(
        scoped || !(named || args.packages_anywhere),
        "--packages-in and --packages-anywhere need --scope packages:read or packages:write"
    );
    if !scoped {
        return Ok(None);
    }
    ensure!(
        named != args.packages_anywhere,
        "a packages scope needs --packages-in NAMESPACE, or --packages-anywhere for every namespace of the account, \
         one and not the other"
    );
    if args.packages_anywhere {
        return Ok(Some(Within::Own));
    }
    let mut places = BTreeSet::new();
    for namespace in &args.packages_in {
        let uid = pat::place_named(ctx, user, namespace)
            .await?
            .with_context(|| format!("'{}' is in no namespace called '{namespace}'", user.username))?;
        places.insert(uid);
    }
    Ok(Some(Within::Listed(places)))
}

/// What `--scope` and the flags that say where one is held ask for; `None`
/// without any scope.
async fn permissions(ctx: &AppContext, user: &User, args: &Args) -> Result<Option<Permissions>> {
    let creates = args.scopes.contains(&ApiScope::RepoCreate);
    ensure!(
        creates || (args.create_in.is_empty() && !args.add_created),
        "--create-in and --add-created need --scope repo:create"
    );
    let packages_in = packages_in(ctx, user, args).await?;
    if args.scopes.is_empty() {
        return Ok(None);
    }
    let mut permissions = Permissions::from(args.scopes.clone());
    permissions.adds_created |= args.add_created;
    permissions.packages_in = packages_in;
    if !args.create_in.is_empty() {
        let mut places = BTreeSet::new();
        for namespace in &args.create_in {
            let owner = domain::repo::token_repo_owner(ctx, user, &CreateIn::Own, namespace)
                .await?
                .with_context(|| format!("'{}' owns no namespace called '{namespace}'", user.username))?;
            let (OwnerRef::User(uid) | OwnerRef::Group(uid)) = owner;
            places.insert(uid);
        }
        permissions.create_in = Some(CreateIn::Listed(places));
    }
    Ok(Some(permissions))
}

async fn create(ctx: &AppContext, user: &User, args: Args, destination: Destination) -> Result<()> {
    let permissions = permissions(ctx, user, &args).await?;
    let label = args.label.context("--label TEXT is required")?;
    let repos = named_repos(ctx, user, &args.repos).await?;
    let paths = named_paths(ctx, user, &args.paths).await?;
    let lifetime = args.lifetime.unwrap_or(Lifetime::Default);
    let created = match permissions {
        None => {
            ensure!(
                paths.is_empty(),
                "--path needs an API token: a git token can't be confined to part of a repo"
            );
            pat::create(ctx, &user.uid, &label, repos, lifetime).await?
        }
        Some(permissions) => {
            let grant = ApiGrant {
                paths,
                ..ApiGrant::from(permissions)
            };
            pat::create_api(ctx, &user.uid, &label, repos, grant, lifetime).await?
        }
    };
    let (token, secret) = created.context("the new token's id was already in use; run the command again")?;
    pat::record_created(ctx, &operator::actor(), &token, EditedBy::Operator).await;
    let expires = token.expires_at.as_deref().unwrap_or("never");
    // stderr, not tracing: part of the CLI's answer, kept apart from the secret.
    eprintln!(
        "token {} for '{}' (expires: {expires}); it is not shown again",
        token.uid, user.username
    );
    match destination.write(&[&secret]).await {
        Ok(written) => written.commit(),
        Err(error) => return Err(withdraw(ctx, user, &token, error).await),
    }
    Ok(())
}

/// Revokes a token whose secret reached nobody, and says so.
async fn withdraw(ctx: &AppContext, user: &User, token: &PersonalAccessToken, cause: anyhow::Error) -> anyhow::Error {
    let uid = token.uid.as_str();
    match pat::revoke(ctx, &user.uid, uid, false).await {
        Err(error) if !error.is::<pat::ArchivedTokenKept>() => cause.context(format!(
            "token {uid} was created and could not be revoked ({error:#}): revoke it with 'gitquarry token revoke'"
        )),
        _ => {
            pat::record_revoked(ctx, &operator::actor(), token, EditedBy::Operator).await;
            cause.context(format!("token {uid} was revoked, as nobody got it"))
        }
    }
}

/// Where `token` creates repos, for the table: `any`, `own` or the namespaces it
/// is kept to.
async fn creates_in(ctx: &AppContext, token: &PersonalAccessToken) -> Result<String> {
    let reach = token.api.as_ref().map(Reach::from).unwrap_or_default();
    match reach.create_in() {
        None => Ok("-".to_string()),
        Some(CreateIn::Instance) => Ok("any".to_string()),
        Some(CreateIn::Own) => Ok("own".to_string()),
        Some(CreateIn::Listed(places)) => names_of(ctx, token, places).await,
    }
}

/// Whose packages `token` reaches, for the table: `own` or the namespaces it is
/// kept to.
async fn packages_of(ctx: &AppContext, token: &PersonalAccessToken) -> Result<String> {
    let reach = token.api.as_ref().map(Reach::from).unwrap_or_default();
    match reach.packages_in() {
        None => Ok("-".to_string()),
        Some(Within::Own) => Ok("own".to_string()),
        Some(Within::Listed(places)) => names_of(ctx, token, places).await,
    }
}

/// The names of `places`, one that is gone by its uid.
async fn names_of(ctx: &AppContext, token: &PersonalAccessToken, places: &BTreeSet<Uid>) -> Result<String> {
    let backend = ctx.backend();
    let mut names = Vec::with_capacity(places.len());
    for uid in places {
        let name = if *uid == token.owner_uid {
            let owner = access::resolve_user_uid(backend.as_ref(), &ctx.cipher, uid).await?;
            owner.map(|owner| owner.username)
        } else {
            let group = access::resolve_group_uid(backend.as_ref(), &ctx.cipher, uid).await?;
            group.map(|group| group.name)
        };
        names.push(name.unwrap_or_else(|| uid.to_string()));
    }
    Ok(names.join(","))
}

async fn list(ctx: &AppContext, user: &User) -> Result<()> {
    let backend = ctx.backend();
    let tokens = access::list_tokens_for_owner(backend.as_ref(), &ctx.cipher, &user.uid).await?;
    println!("uid\tkind\tlabel\tscopes\trepos\tcreated\texpires\tlast_used\tcreates_in\tpackages_in"); // stdout: the table is the CLI's answer
    for token in tokens {
        let mut repos = Vec::with_capacity(token.scopes.len());
        for (uid, permission) in &token.scopes {
            let name = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher)
                .await?
                .map_or_else(|| uid.to_string(), |(config, _etag)| config.full_name);
            repos.push(format!("{name}:{}", format!("{permission:?}").to_lowercase()));
        }
        let scopes = token.api.as_ref().map(|grant| {
            let names = grant.labels();
            names.join(",")
        });
        let stamp = |at: &Option<String>| at.clone().unwrap_or_else(|| "never".to_string());
        // stdout, not tracing, because the table is the CLI's answer
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            token.uid,
            if scopes.is_some() { "api" } else { "git" },
            token.label,
            scopes.as_deref().unwrap_or("-"),
            if repos.is_empty() {
                "-".to_string()
            } else {
                repos.join(",")
            },
            token.created_at,
            stamp(&token.expires_at),
            stamp(&token.last_used_at),
            creates_in(ctx, &token).await?,
            packages_of(ctx, &token).await?,
        );
    }
    Ok(())
}

async fn revoke(ctx: &AppContext, user: &User, uid: &str) -> Result<()> {
    // `pat::revoke` passes over what it doesn't find; an operator revoking a
    // leaked token must hear that nothing was.
    let token = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &user.uid)
        .await?
        .into_iter()
        .find(|token| token.uid.as_str() == uid)
        .with_context(|| format!("'{}' has no token {uid}", user.username))?;
    let revoked = pat::revoke(ctx, &user.uid, uid, false).await;
    if revoked.as_ref().err().is_none_or(|e| e.is::<pat::ArchivedTokenKept>()) {
        pat::record_revoked(ctx, &operator::actor(), &token, EditedBy::Operator).await;
    }
    revoked?;
    println!("token {uid} revoked"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

/// The passphrase of the bucket is what an operator proves who they are with,
/// so an edit that widens a token asks for `--yes`, not for a password.
async fn edit(ctx: &AppContext, user: &User, uid: &str, args: Args) -> Result<()> {
    let mut paths = named_paths(ctx, user, &args.paths).await?;
    for name in &args.whole_repos {
        let repo = viewable_repo(ctx, user, name).await?;
        ensure!(
            paths.insert(repo, BTreeSet::new()).is_none(),
            "--path and --whole-repo: give one of them for '{name}'"
        );
    }
    let permissions = permissions(ctx, user, &args).await?;
    let change = Edit {
        label: args.label,
        repos: match args.repos.as_slice() {
            [] => None,
            entries => Some(named_repos(ctx, user, entries).await?),
        },
        namespaces: None,
        permissions,
        paths,
        lifetime: args.lifetime,
    };
    let widening = if args.confirmed {
        Widening::Confirmed
    } else {
        Widening::Refused
    };
    let edited = match pat::edit(ctx, &user.uid, uid, &change, widening).await? {
        EditOutcome::Edited(edited) => edited,
        EditOutcome::Widens(edited) => bail!(
            "this gives the token more than it has, and whoever may have copied it too; nothing was changed. \
             Add --yes to go on:\n  {}",
            edited.changes().join("\n  ")
        ),
        EditOutcome::Denied(refused) => return Err(refused.into()),
        EditOutcome::Refused(refused) => return Err(refused.into()),
        EditOutcome::Gone => bail!("'{}' has no token {uid}", user.username),
        EditOutcome::Conflict => bail!("the token kept changing meanwhile; run the command again"),
    };
    if !edited.is_change() {
        println!("token {uid} was already so"); // stdout, not tracing, because the outcome is the CLI's answer
        return Ok(());
    }
    pat::record_edited(ctx, &operator::actor(), &edited, EditedBy::Operator).await;
    // stdout, not tracing, because the outcome is the CLI's answer
    println!("token {uid} edited:\n  {}", edited.changes().join("\n  "));
    Ok(())
}
