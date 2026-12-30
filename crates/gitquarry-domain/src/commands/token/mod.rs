//! `gitquarry token`: what `/_account/pat` does for its own account, done by
//! the operator for any account, through the same
//! [`gitquarry_core::auth::domain::pat`].

mod flags;
mod grant;
mod show;
mod usage;

use super::operator;
use super::secret_output::{self, Destination};
use anyhow::{Context, Result, bail, ensure};
use flags::Args;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, EditedBy, Lifetime, Renewal, Selection, Widening};
use gitquarry_core::auth::entities::{ApiGrant, PersonalAccessToken, User};
use std::collections::BTreeSet;
use usage::USAGE;

const OLDER_NAMES: &str = "warning: the names of --scope are those of releases up to 0.8.0; they are read as \
                           permissions and go away in 0.10.0: use --permission";

pub async fn run(rest: &[String]) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        // stdout, not tracing, because --help output is the CLI's answer
        println!("{USAGE}\n\n{}", secret_output::USAGE);
        return Ok(());
    }
    let Some((command, rest)) = rest.split_first() else {
        bail!("missing subcommand\n\n{USAGE}");
    };
    if !matches!(command.as_str(), "create" | "edit" | "renew" | "list" | "revoke") {
        bail!("unknown subcommand: {command}\n\n{USAGE}");
    }
    let mut args = flags::parse(command, rest)?;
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
    if !args.scopes.is_empty() {
        eprintln!("{OLDER_NAMES}"); // stderr, not tracing: part of the CLI's answer
    }
    if let Some(destination) = destination {
        return create(&ctx, &user, args, destination).await;
    }
    if command == "list" {
        return show::list(&ctx, &user).await;
    }
    let uid = args
        .uid
        .take()
        .context("missing the token's uid ('gitquarry token list' shows it)")?;
    match command.as_str() {
        "edit" => edit(&ctx, &user, &uid, args).await,
        "renew" => renew(&ctx, &user, &uid, args.lifetime).await,
        _ => revoke(&ctx, &user, &uid).await,
    }
}

/// The token `uid` of `user`. An operator acting on a token must hear that it
/// isn't there.
async fn token_of(ctx: &AppContext, user: &User, uid: &str) -> Result<PersonalAccessToken> {
    access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &user.uid)
        .await?
        .into_iter()
        .find(|token| token.uid.as_str() == uid)
        .with_context(|| format!("'{}' has no token {uid}", user.username))
}

async fn create(ctx: &AppContext, user: &User, args: Args, destination: Destination) -> Result<()> {
    let permissions = grant::permissions(ctx, user, &args, None).await?;
    let selection = Selection {
        repos: grant::named_repos(ctx, user, &args.repos).await?,
        namespaces: grant::named_places(ctx, user, &args.groups).await?,
    };
    let paths = grant::named_paths(ctx, user, &args.paths).await?;
    let label = args.label.context("--label TEXT is required")?;
    let lifetime = args.lifetime.unwrap_or(Lifetime::Default);
    let api = match permissions {
        None => {
            ensure!(
                paths.is_empty(),
                "--path needs an API token: a git token can't be confined to part of a repo"
            );
            None
        }
        Some(permissions) => Some(ApiGrant {
            paths,
            ..ApiGrant::from(permissions)
        }),
    };
    let created = pat::create_over(ctx, &user.uid, &label, selection, api, lifetime).await?;
    let (token, secret) =
        created.context("other tokens were being made for this account at once; run the command again")?;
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

async fn revoke(ctx: &AppContext, user: &User, uid: &str) -> Result<()> {
    // `pat::revoke` passes over what it doesn't find.
    let token = token_of(ctx, user, uid).await?;
    let revoked = pat::revoke(ctx, &user.uid, uid, false).await;
    if revoked.as_ref().err().is_none_or(|e| e.is::<pat::ArchivedTokenKept>()) {
        pat::record_revoked(ctx, &operator::actor(), &token, EditedBy::Operator).await;
    }
    revoked?;
    println!("token {uid} revoked"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

/// What a renewal may do is the server's to say, the same as for the token's own
/// renewal: it never passes an earlier cut, nor gives a former admin's token more
/// time with what only an admin's has.
async fn renew(ctx: &AppContext, user: &User, uid: &str, lifetime: Option<Lifetime>) -> Result<()> {
    let token = token_of(ctx, user, uid).await?;
    let days = match lifetime {
        Some(Lifetime::Days(days)) => Some(days),
        _ => None,
    };
    let (expires_at, change) = match pat::renew(ctx, &token.uid, days).await? {
        Renewal::Renewed { expires_at, change } => (expires_at, change),
        Renewal::Refused(refused) => return Err(refused.into()),
        Renewal::Gone => bail!("'{}' has no token {uid}", user.username),
        Renewal::Conflict => bail!("the token kept changing meanwhile; run the command again"),
    };
    pat::record_renewed(ctx, &operator::actor(), &change, EditedBy::Operator).await;
    let previous = change.before.expires_at.as_deref().unwrap_or("never");
    // stdout, not tracing, because the outcome is the CLI's answer
    println!("token {uid} renewed: expires_at: {previous} -> {expires_at}");
    Ok(())
}

/// The passphrase of the bucket is what an operator proves who they are with,
/// so an edit that widens a token asks for `--yes`, not for a password.
async fn edit(ctx: &AppContext, user: &User, uid: &str, args: Args) -> Result<()> {
    let token = token_of(ctx, user, uid).await?;
    let mut paths = grant::named_paths(ctx, user, &args.paths).await?;
    for name in &args.whole_repos {
        let repo = grant::viewable_repo(ctx, user, name).await?;
        ensure!(
            paths.insert(repo, BTreeSet::new()).is_none(),
            "--path and --whole-repo: give one of them for '{name}'"
        );
    }
    let namespaces = grant::edited_places(ctx, user, &args, &token).await?;
    let permissions = grant::permissions(ctx, user, &args, Some(&token)).await?;
    let change = Edit {
        label: args.label,
        repos: match args.repos.as_slice() {
            [] => None,
            entries => Some(grant::named_repos(ctx, user, entries).await?),
        },
        namespaces,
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
