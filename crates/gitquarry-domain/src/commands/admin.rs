//! `gitquarry admin create`: an instance admin without the setup wizard or
//! `/_users`, through the same [`gitquarry_core::auth::domain::user::create`].

use super::{operator, public_key, secret_input};
use anyhow::{Context, Result, bail};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::token_revocations;
use gitquarry_core::auth::domain::user::{self, NewUser};
use gitquarry_core::storage::{audit, settings};
use gitquarry_core::validate::validate_secondary_email;
use gitquarry_i18n::Locale;
use std::path::PathBuf;

const USAGE: &str = "\
usage:
  gitquarry admin create NAME [--email EMAIL] [--pubkey KEY | --pubkey-file FILE]
                         [--password-file FILE] [--bucket NAME] [--config PATH]

Creates an account that administers the instance: the first one of a new
bucket (after 'gitquarry init'), or one more.

The password is asked for twice on a terminal, else read from stdin; or it
is the content of FILE. A final line break is not part of it. It is never
taken as an argument.

KEY is an OpenSSH public key ('ssh-ed25519 AAAA... comment'), and
--pubkey-file reads it from a file such as ~/.ssh/id_ed25519.pub. With one the
account can push over ssh at once.

Works beside a running server, except on a local `redb` bucket whose
filesystem has no byte-range locks: stop the server there first.";

struct Args {
    username: String,
    email: Option<String>,
    pubkey: Option<public_key::Source>,
    password_file: Option<PathBuf>,
    bucket: Option<String>,
}

/// `Ok(None)` asks for the usage text.
fn parse(rest: &[String]) -> Result<Option<Args>> {
    let mut it = rest.iter();
    match it.next().map(String::as_str) {
        Some("create") => {}
        Some("--help" | "-h") => return Ok(None),
        Some(other) => bail!("unknown subcommand: {other}\n\n{USAGE}"),
        None => bail!("missing subcommand\n\n{USAGE}"),
    }
    let (mut username, mut email, mut pubkey, mut password_file, mut bucket) = (None, None, None, None, None);
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--email" => email = Some(validate_secondary_email(&value()?)?),
            "--pubkey" | "--pubkey-file" if pubkey.is_some() => {
                bail!("--pubkey and --pubkey-file are one key, given once\n\n{USAGE}")
            }
            "--pubkey" => pubkey = Some(public_key::Source::Argument(value()?)),
            "--pubkey-file" => pubkey = Some(public_key::Source::File(PathBuf::from(value()?))),
            "--password-file" => password_file = Some(PathBuf::from(value()?)),
            "--bucket" => bucket = Some(value()?),
            "--help" | "-h" => return Ok(None),
            other if !other.starts_with('-') && username.is_none() => username = Some(other.to_string()),
            // Not quoted: it might be a password.
            _ => bail!("unexpected argument (a password is never one)\n\n{USAGE}"),
        }
    }
    let username = username.with_context(|| format!("missing the account's name\n\n{USAGE}"))?;
    access::validate_username(&username)?;
    Ok(Some(Args {
        username,
        email,
        pubkey,
        password_file,
        bucket,
    }))
}

pub async fn run(rest: &[String]) -> Result<()> {
    let Some(args) = parse(rest)? else {
        println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
        return Ok(());
    };
    // Before the password is asked for, which a wrong key would waste.
    let pubkey = args.pubkey.map(public_key::read_ssh).transpose()?;
    let ctx = operator::instance(args.bucket)
        .await
        .context("couldn't open the bucket (`gitquarry init` sets up a new one)")?;
    let password = secret_input::read_password(args.password_file).await?;
    let username = args.username.as_str();
    let new_user = NewUser {
        username,
        email: args.email,
        pubkey: pubkey.as_deref(),
        password_plain: Some(&password),
        is_admin: true,
        repos_field: "",
        locale: Locale::En,
    };
    let mut revoked = Vec::new();
    let created = user::create(&ctx, new_user, &mut revoked).await;
    for entry in token_revocations::to_audit(username, &revoked, created.as_ref().err()) {
        audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &operator::actor(),
            entry.action,
            &entry.target,
            Some(entry.detail),
        )
        .await;
    }
    if created?.is_none() {
        let backend = ctx.backend();
        if !access::namespace_reserved(backend.as_ref(), &ctx.cipher, username).await?
            && settings::repos_left_under(backend.as_ref(), &ctx.cipher, username).await?
        {
            bail!(
                "{}",
                gitquarry_i18n::shared::auth::repos_left_under_name(Locale::En, username)
            );
        }
        bail!(
            "'{username}', its email or its ssh key is already taken by an account, a group or a repo; nothing was created"
        );
    }
    audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &operator::actor(),
        "user.add_user",
        username,
        Some("is_admin=true".to_string()),
    )
    .await;
    println!("admin '{username}' created"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}
