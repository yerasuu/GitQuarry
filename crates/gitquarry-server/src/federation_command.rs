//! `gitquarry federation`: what `/_peers` and the token half of
//! `/_account/tokens` do, for an instance whose web UI is off. Same functions
//! of `gitquarry-federation` underneath, run in this process against the
//! bucket both binaries share; the only process it calls is a peer.
//!
//! A running `gitquarry-federation` reads a peer's record each time it decides
//! what that peer may do, so a change made here counts at once. Its lists and
//! rate limits are held in memory for up to a minute.

use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access as core_access;
use gitquarry_core::auth::domain::pat::{Lifetime, MAX_REPOS_PER_TOKEN};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::{audit, settings};
use gitquarry_domain::commands::operator;
use gitquarry_domain::commands::secret_output::{self, Choice, Destination};
use gitquarry_federation::config::Config;
use gitquarry_federation::domain::peer::{PartlyUnbanned, PartlyUnlinked};
use gitquarry_federation::entities::{Peer, PeerAccessLevel, TokenOwner};
use gitquarry_federation::sister::{EndNotice, PartlyEnded};
use gitquarry_federation::{access, domain, instance_client, sister};
use gitquarry_wire::address::shown_url;
use std::collections::BTreeSet;

const USAGE: &str = "\
usage:
  gitquarry federation peer list
  gitquarry federation peer add NAME --web-url URL --git-url URL
  gitquarry federation peer remove NAME
  gitquarry federation peer access NAME browse_only|browse_and_fork|full
  gitquarry federation peer rate-limit NAME MAX|default
  gitquarry federation peer ban NAME --reason TEXT
  gitquarry federation peer unban NAME
  gitquarry federation sister request|end NAME
  gitquarry federation token create --user NAME --label TEXT --repo OWNER/NAME...
                                    [--write] [--merge] [--expires-days N]
                                    (--out FILE | --copy | --show)
  gitquarry federation token list --user NAME
  gitquarry federation token revoke UID --user NAME
Every one of them takes [--bucket NAME].

Links other instances and manages them, as the /_peers page does, and the
tokens an account hands out for use from other instances, as its own
/_account/tokens page does. Reads gitquarry-federation.toml too, for this
instance's name and allow_insecure_peers.

`peer add` checks that a gitquarry answers at both URLs. A ban's reason is
public. After a ban is lifted the peer is back to browse_only.

`sister request` offers the other instance to share ban lists; once each side
has asked the other, they do. `sister end` and `peer remove` end that on both
sides; one that couldn't be told is logged, and has to end it itself.

`token create` gives the token out, only this once, to where --out, --copy or
--show says, and creates nothing without one of them. The token reads
the repos named, which the account must have been granted; --write also lets
it open merge requests, comment and push, --merge lets it merge. It lives 90
days unless told otherwise, and never longer than
`[api] max_token_lifetime_days`.";

#[derive(Default)]
struct Args {
    /// What isn't a flag, in order.
    values: Vec<String>,
    web_url: Option<String>,
    git_url: Option<String>,
    reason: Option<String>,
    user: Option<String>,
    label: Option<String>,
    repos: BTreeSet<String>,
    write: bool,
    merge: bool,
    expires_days: Option<u32>,
    bucket: Option<String>,
    destination: Choice,
}

/// The flags of `command` (`peer add`, `token create`, ...); one that means
/// nothing to it is refused rather than ignored.
fn parse(command: &str, rest: &[String]) -> Result<Args> {
    let mut args = Args::default();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match (command, arg.as_str()) {
            (_, "--bucket") => args.bucket = Some(value()?),
            ("peer add", "--web-url") => args.web_url = Some(value()?),
            ("peer add", "--git-url") => args.git_url = Some(value()?),
            ("peer ban", "--reason") => args.reason = Some(value()?),
            ("token create" | "token list" | "token revoke", "--user") => args.user = Some(value()?),
            ("token create", "--label") => args.label = Some(value()?.trim().to_string()),
            ("token create", "--repo") => {
                args.repos.insert(value()?);
            }
            ("token create", "--write") => args.write = true,
            ("token create", "--merge") => args.merge = true,
            ("token create", "--out") => args.destination.out = Some(value()?.into()),
            ("token create", "--copy") => args.destination.copy = true,
            ("token create", "--show") => args.destination.show = true,
            ("token create", "--expires-days") => {
                let days = value()?;
                let days = days
                    .parse()
                    .with_context(|| format!("--expires-days: '{days}' is not a number of days"))?;
                args.expires_days = Some(days);
            }
            (_, other) if other.starts_with('-') => bail!("unexpected argument: {other}\n\n{USAGE}"),
            (_, other) => args.values.push(other.to_string()),
        }
    }
    let wanted = match command {
        "peer list" | "token create" | "token list" => 0,
        "peer access" | "peer rate-limit" => 2,
        "peer add" | "peer remove" | "peer ban" | "peer unban" | "sister request" | "sister end" | "token revoke" => 1,
        _ => bail!("unknown subcommand: {command}\n\n{USAGE}"),
    };
    ensure!(
        args.values.len() == wanted,
        "'{command}' takes {wanted} value(s), not {}\n\n{USAGE}",
        args.values.len()
    );
    Ok(args)
}

/// Runs the command; `rest` is everything after `federation`.
///
/// # Errors
///
/// Bad arguments, a config or bucket that can't be opened, and whatever the
/// action itself is refused for.
pub async fn run(rest: &[String]) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        // stdout, not tracing, because --help output is the CLI's answer
        println!("{USAGE}\n\n{}", secret_output::USAGE);
        return Ok(());
    }
    let [group, action, rest @ ..] = rest else {
        bail!("missing subcommand\n\n{USAGE}");
    };
    let command = format!("{group} {action}");
    let mut args = parse(&command, rest)?;
    // Before anything is opened, so that nothing is made with nowhere to go.
    let destination = if command == "token create" {
        Some(std::mem::take(&mut args.destination).prepare().await?)
    } else {
        None
    };
    let config_path = Config::resolve_path()?;
    let config = Config::load_from(&config_path).with_context(|| format!("loading {}", config_path.display()))?;
    let ctx = operator::instance(args.bucket.take()).await?;
    match group.as_str() {
        "peer" => peer(&ctx, &config, action, &args).await,
        "sister" => sister_action(&ctx, &config, action, &args.values[0]).await,
        _ => token(&ctx, action, &args, destination).await,
    }
}

async fn record(ctx: &AppContext, action: &str, target: &str, detail: Option<String>) {
    audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &operator::actor(),
        action,
        target,
        detail,
    )
    .await;
}

/// The peer called `name`: what the functions below it are a silent no-op
/// without, which would tell an operator that a typo worked.
async fn known_peer(ctx: &AppContext, name: &str) -> Result<Peer> {
    access::validate_peer_name(name)?;
    access::get_peer(ctx.backend().as_ref(), &ctx.cipher, name)
        .await?
        .with_context(|| format!("no peer is called '{name}'"))
}

fn access_level_name(level: PeerAccessLevel) -> &'static str {
    match level {
        PeerAccessLevel::BrowseOnly => "browse_only",
        PeerAccessLevel::BrowseAndFork => "browse_and_fork",
        PeerAccessLevel::Full => "full",
    }
}

async fn peer(ctx: &AppContext, config: &Config, action: &str, args: &Args) -> Result<()> {
    if action == "list" {
        return list_peers(ctx).await;
    }
    let backend = ctx.backend();
    let (backend, cipher) = (backend.as_ref(), ctx.cipher.as_ref());
    let transport = config.peer_transport();
    let name = args.values[0].as_str();
    if action != "add" {
        known_peer(ctx, name).await?;
    }
    let done = match action {
        "add" => {
            let web = args.web_url.as_deref().context("--web-url URL is required")?;
            let git = args.git_url.as_deref().context("--git-url URL is required")?;
            let added =
                domain::peer::add(backend, cipher, name, web, git, PeerAccessLevel::Full, false, transport).await?;
            ensure!(added.is_some(), "a peer called '{name}' already exists");
            record(ctx, "peer.add", name, Some(format!("web={web} git={git}"))).await;
            "linked"
        }
        "remove" => {
            let notice = EndNotice::prepare(backend, cipher, name).await;
            let deleted = domain::peer::delete(backend, cipher, name).await;
            if let Some(notice) = notice {
                notice.send(backend, cipher, transport).await;
            }
            if let Some(partly) = deleted.as_ref().err().and_then(PartlyUnlinked::of) {
                record(ctx, "peer.remove", name, Some(partly.audit_note())).await;
            }
            // `known_peer` found it, so another admin unlinked it since.
            ensure!(deleted?, "no peer is called '{name}'");
            record(ctx, "peer.remove", name, None).await;
            "unlinked"
        }
        "access" => {
            let level = match args.values[1].as_str() {
                "browse_only" => PeerAccessLevel::BrowseOnly,
                "browse_and_fork" => PeerAccessLevel::BrowseAndFork,
                "full" => PeerAccessLevel::Full,
                other => bail!("'{other}' is not browse_only, browse_and_fork or full"),
            };
            // As for `remove`, here and in `rate-limit`.
            let set = domain::peer::set_access_level(backend, cipher, name, level).await?;
            ensure!(set, "no peer is called '{name}'");
            record(ctx, "peer.access", name, Some(access_level_name(level).to_string())).await;
            "changed"
        }
        "rate-limit" => {
            let max = match args.values[1].as_str() {
                "default" => None,
                value => Some(
                    value
                        .parse()
                        .with_context(|| format!("'{value}' is neither a number of requests nor `default`"))?,
                ),
            };
            let set = domain::peer::set_rate_limit_override(backend, cipher, name, max).await?;
            ensure!(set, "no peer is called '{name}'");
            record(ctx, "peer.rate_limit", name, Some(args.values[1].clone())).await;
            "changed"
        }
        "ban" => {
            let reason = args.reason.as_deref().context("--reason TEXT is required")?;
            let banned = domain::peer::ban(backend, cipher, name, reason, &operator::actor(), transport).await?;
            ensure!(banned, "no peer is called '{name}'");
            record(ctx, "peer.ban", name, Some(reason.trim().to_string())).await;
            "banned"
        }
        _ => {
            let unbanned = domain::peer::unban(backend, cipher, name, transport).await;
            if let Some(partly) = unbanned.as_ref().err().and_then(PartlyUnbanned::of) {
                record(ctx, "peer.unban", name, Some(partly.audit_note())).await;
            }
            ensure!(unbanned?, "peer '{name}' is not banned");
            record(ctx, "peer.unban", name, None).await;
            "unbanned"
        }
    };
    println!("peer '{name}' {done}"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn list_peers(ctx: &AppContext) -> Result<()> {
    println!("name\tweb_url\tgit_url\taccess\trate_limit\tsister\tbanned"); // stdout: the table is the CLI's answer
    let peers = access::list_peer_records(ctx.backend().as_ref(), &ctx.cipher).await?;
    for peer in &peers {
        let sister = if peer.sister_confirmed {
            "confirmed"
        } else if peer.sister_requested {
            "requested"
        } else {
            "no"
        };
        // stdout, not tracing, because the table is the CLI's answer
        println!(
            "{}\t{}\t{}\t{}\t{}\t{sister}\t{}",
            peer.name,
            shown_url(&peer.web_base_url),
            shown_url(&peer.git_base_url),
            access_level_name(peer.access_level),
            peer.rate_limit_override
                .map_or_else(|| "default".to_string(), |max| max.to_string()),
            access::ban_covering(&peers, peer).map_or("no", |ban| ban.ban_reason.as_deref().unwrap_or("yes")),
        );
    }
    Ok(())
}

async fn sister_action(ctx: &AppContext, config: &Config, action: &str, name: &str) -> Result<()> {
    let backend = ctx.backend();
    let (backend, cipher) = (backend.as_ref(), ctx.cipher.as_ref());
    known_peer(ctx, name).await?;
    if action == "end" {
        let notice = EndNotice::prepare(backend, cipher, name).await;
        let ended = sister::end(backend, cipher, name).await;
        if let Some(notice) = notice {
            notice.send(backend, cipher, config.peer_transport()).await;
        }
        if let Some(partly) = ended.as_ref().err().and_then(PartlyEnded::of) {
            record(ctx, "peer.end_sister", name, Some(partly.audit_note())).await;
        }
        ended?;
        record(ctx, "peer.end_sister", name, None).await;
        println!("'{name}' is no longer a sister"); // stdout, not tracing, because the outcome is the CLI's answer
        return Ok(());
    }
    let secret = sister::request(backend, cipher, name).await?;
    record(ctx, "peer.request_sister", name, None).await;
    // From here on the request stands, whatever becomes of the call: the other
    // side's own request completes it.
    let stands = || format!("the request to '{name}' is stored, but not confirmed; run this again to retry");
    let peer = known_peer(ctx, name).await?;
    let agreed = instance_client::sister_handshake(
        &peer.web_base_url,
        &config.instance_name,
        &secret,
        config.peer_transport(),
    )
    .await
    .with_context(stands)?;
    let outcome = if agreed {
        sister::confirm_after_handshake(backend, cipher, name, &secret)
            .await
            .with_context(stands)?;
        format!("'{name}' is now a sister")
    } else {
        format!("requested; it is confirmed once '{name}' requests it too")
    };
    println!("{outcome}"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn token(ctx: &AppContext, action: &str, args: &Args, destination: Option<Destination>) -> Result<()> {
    let backend = ctx.backend();
    let (backend, cipher) = (backend.as_ref(), ctx.cipher.as_ref());
    let username = args.user.as_deref().context("--user NAME is required")?;
    core_access::validate_username(username)?;
    let (user, _etag) = core_access::get_user(backend, cipher, username).await?;
    let user = user.with_context(|| format!("no account is called '{username}'"))?;
    let owner = TokenOwner {
        username: user.username,
        uid: user.uid,
    };
    if let Some(destination) = destination {
        return create_token(ctx, &owner, args, destination).await;
    }
    match action {
        "list" => list_tokens(ctx, &owner).await,
        _ => {
            let uid = args.values[0].as_str();
            let revoked = domain::token::revoke(backend, cipher, &owner, uid).await;
            if let Some(note) = domain::token::audit_note(backend, cipher, username, uid, &revoked).await {
                record(ctx, &note.action, &note.target, note.detail).await;
            }
            ensure!(revoked?, "'{username}' has no federation token {uid}");
            println!("token {uid} revoked"); // stdout, not tracing, because the outcome is the CLI's answer
            Ok(())
        }
    }
}

async fn create_token(ctx: &AppContext, owner: &TokenOwner, args: &Args, destination: Destination) -> Result<()> {
    let username = owner.username.as_str();
    let backend = ctx.backend();
    let label = args.label.as_deref().context("--label TEXT is required")?;
    ensure!(!args.repos.is_empty(), "--repo OWNER/NAME is required");
    ensure!(
        args.repos.len() <= MAX_REPOS_PER_TOKEN,
        "a token names at most {MAX_REPOS_PER_TOKEN} repos"
    );
    let days = args
        .expires_days
        .map_or(Lifetime::Default, Lifetime::Days)
        .days(ctx.api_limits.max_token_lifetime_days())?;
    let mut repos = BTreeSet::new();
    for name in &args.repos {
        // The two questions `/_account/tokens` puts to core's
        // `/_internal/uid-for-name` and `/_internal/authorize`.
        let resolved = ctx.resolve_repo(name).await?;
        let live = match &resolved {
            Some(repo) => settings::find_repo_config(backend.as_ref(), repo.uid.as_str(), &ctx.cipher)
                .await?
                .is_some_and(|(config, _etag)| config.deleted_at.is_none()),
            None => false,
        };
        let granted = live
            && core_access::effective_permission_for(backend.as_ref(), &ctx.cipher, username, name).await?
                >= Some(Permission::Reporter);
        match resolved {
            Some(repo) if granted => repos.insert(repo.uid),
            _ => bail!("there is no repo '{name}' that '{username}' may read"),
        };
    }
    let ceiling = domain::token::Ceiling {
        write: args.write,
        merge: args.merge,
    };
    let (token, secret) = domain::token::create(backend.as_ref(), &ctx.cipher, owner, label, repos, ceiling, days)
        .await?
        .context("the new token's id was already in use; run the command again")?;
    let uid = token.uid.as_str();
    record(ctx, "federation_token.create", uid, Some(format!("owner={username}"))).await;
    let expires = token.expires_at.as_deref().unwrap_or("never");
    // stderr, not tracing: part of the CLI's answer, kept apart from the secret.
    eprintln!("federation token {uid} for '{username}' (expires: {expires}); it is not shown again");
    match destination.write(&[&secret]).await {
        Ok(written) => written.commit(),
        Err(error) => return Err(withdraw(ctx, owner, uid, error).await),
    }
    Ok(())
}

/// Revokes a token whose secret reached nobody, and says so.
async fn withdraw(ctx: &AppContext, owner: &TokenOwner, uid: &str, cause: anyhow::Error) -> anyhow::Error {
    let backend = ctx.backend();
    let (backend, cipher) = (backend.as_ref(), ctx.cipher.as_ref());
    let revoked = domain::token::revoke(backend, cipher, owner, uid).await;
    if let Some(note) = domain::token::audit_note(backend, cipher, &owner.username, uid, &revoked).await {
        record(ctx, &note.action, &note.target, note.detail).await;
    }
    match revoked {
        Ok(_) => cause.context(format!("federation token {uid} was revoked, as nobody got it")),
        Err(error) => cause.context(format!(
            "federation token {uid} was created and could not be revoked ({error:#}): revoke it with 'gitquarry federation token revoke'"
        )),
    }
}

async fn list_tokens(ctx: &AppContext, owner: &TokenOwner) -> Result<()> {
    let backend = ctx.backend();
    println!("uid\tlabel\tgrants\trepos\tcreated\texpires\tlast_used"); // stdout: the table is the CLI's answer
    for token in domain::token::list_for_owner(backend.as_ref(), &ctx.cipher, owner).await? {
        let mut repos = Vec::with_capacity(token.repos.len());
        for uid in &token.repos {
            let config = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await?;
            repos.push(config.map_or_else(|| uid.to_string(), |(config, _etag)| config.full_name));
        }
        let grants = match (token.write, token.merge) {
            // It opens nothing, whatever it was made for.
            _ if token.is_ownerless() => "none",
            (false, false) => "read",
            (true, false) => "read,write",
            (false, true) => "read,merge",
            (true, true) => "read,write,merge",
        };
        // stdout, not tracing, because the table is the CLI's answer
        println!(
            "{}\t{}\t{grants}\t{}\t{}\t{}\t{}",
            token.uid,
            token.label,
            repos.join(","),
            token.created_at,
            token.expires_at.as_deref().unwrap_or("never"),
            token.last_used_at.as_deref().unwrap_or("never"),
        );
    }
    Ok(())
}
