//! `gitquarry user`: what `/_users` changes in an account that exists, and
//! what its own `/_account` pages do, through the same
//! [`gitquarry_core::auth::domain`]. Accounts are created by
//! `gitquarry admin create`, `/_users` and the API, and deleted on `/_users`: a
//! deletion revokes the account's tokens in every module, which only the
//! server has.

use super::args::{self, Args, Shape, shown_on_off};
use super::secret_output::{self, Choice};
use super::{operator, public_key, secret_input, vouch};
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{EditedBy, RoleTokens};
use gitquarry_core::auth::domain::user::AdminTokensKept;
use gitquarry_core::auth::domain::{passkey, sessions, user};
use gitquarry_core::auth::entities::User;
use gitquarry_core::mirror::gc::parse_size;
use gitquarry_core::storage::{Cas, audit, settings};
use gitquarry_i18n::Locale;
use std::path::PathBuf;

const USAGE: &str = "\
usage:
  gitquarry user list
  gitquarry user show NAME
  gitquarry user password set NAME [--password-file FILE]
  gitquarry user password remove NAME
  gitquarry user ssh-key list NAME
  gitquarry user ssh-key add NAME --pubkey KEY | --pubkey-file FILE
  gitquarry user ssh-key remove NAME FINGERPRINT
  gitquarry user gpg-key list NAME
  gitquarry user gpg-key add NAME [--file FILE]
  gitquarry user gpg-key remove NAME FINGERPRINT
  gitquarry user passkey list NAME
  gitquarry user passkey remove NAME ID
  gitquarry user 2fa start NAME (--out FILE | --copy | --show)
  gitquarry user 2fa confirm NAME [--code-file FILE] (--out FILE | --copy | --show)
  gitquarry user 2fa recovery-codes NAME (--out FILE | --copy | --show)
  gitquarry user 2fa disable NAME
  gitquarry user sessions revoke NAME | --all
  gitquarry user email set NAME EMAIL
  gitquarry user email add NAME EMAIL
  gitquarry user email remove NAME EMAIL
  gitquarry user admin set NAME on|off
  gitquarry user moderator set NAME on|off
  gitquarry user quota set NAME SIZE|none
  gitquarry user permission set NAME OWNER/NAME|'*' PERMISSION|none
  gitquarry user vouch NAME [--since DATE] [--apply]
  gitquarry user vouch --all [--apply --plan-digest DIGEST]
  gitquarry user unvouch NAME [--apply]
Every one of them takes [--bucket NAME].

Manages an account that exists. 'admin create', the web page /_users and the
API make one, and /_users deletes one.

A password is typed twice on the terminal, else read from stdin, or is the
content of FILE; it is never taken as an argument. A new password, a key or
passkey removed and 2FA turned on or off end the account's web sessions, as
'sessions revoke' does alone. With --all it ends those of every account: do it
when a replica takes over from its source, as it doesn't know the sessions that
ended after its last backup, and they would open again there.

'ssh-key add' takes an OpenSSH public key; 'gpg-key add' an armored OpenPGP
public key from FILE or stdin, which release signatures are checked against.

'2fa start' makes a new secret and gives it out, only this once, as the
otpauth:// address an authenticator app takes. '2fa confirm' reads a code of
that app, turns 2FA on and gives out the recovery codes. Both, and
'2fa recovery-codes', put it where --out, --copy or --show says and change
nothing without one of them. Someone who lost both
gets in again after '2fa disable'.

A passkey is made by a browser, so it can be listed and removed here but not
added.

'email set' is the address OIDC sign-in and commits are matched by; '' takes
it away. 'email add' and 'email remove' are for the other addresses.

'permission set' grants a repo to the account, or with '*' every repo. The
tiers are guest, reporter, developer, maintainer and owner.

'admin set NAME off' also revokes, whole, their access tokens with any admin_*
permission and those that create repos in any namespace, as repo:admin does.
'admin set NAME on' takes the creation of repos off their older repo:admin
tokens, which would otherwise start making them in any namespace, and keeps
the rest. If either can't do it for them all, the account is left without the
role: run it again.

'moderator' may manage the linked instances without being an admin.

'vouch' is for an account created before 0.9.0, whose creation date nobody
recorded, so it isn't known whether older issues, merge requests, comments
and repos of its name are its own. Your word that it has had the name since
DATE (YYYY-MM-DD, or YYYY-MM-DDTHH:MM:SSZ in UTC) makes what is from later
count as its own. Give the day it was created, or a later one: with an
earlier one it gets what somebody else of that name wrote. A date from when
the bucket shows the name was somebody else's is refused, and a creation
date on record is never changed. Without --since it is the creation in the
audit trail, and --all lists every account that has one there. Nothing is
written without --apply. 'unvouch' takes it back.";

/// `None` for a command there isn't.
fn shape(command: &str) -> Option<Shape> {
    const NAME: &str = "the account's name";
    let switches: &[_] = match command {
        "2fa start" | "2fa confirm" | "2fa recovery-codes" => &["--copy", "--show"],
        _ => &[],
    };
    let (values, options): (&[_], &[_]) = match command {
        "list" => (&[], &[]),
        "show" | "password remove" | "ssh-key list" | "gpg-key list" | "passkey list" | "2fa disable"
        | "sessions revoke" => (&[NAME], &[]),
        "2fa start" | "2fa recovery-codes" => (&[NAME], &["--out"]),
        "password set" => (&[NAME], &["--password-file"]),
        "2fa confirm" => (&[NAME], &["--code-file", "--out"]),
        "ssh-key add" => (&[NAME], &["--pubkey", "--pubkey-file"]),
        "gpg-key add" => (&[NAME], &["--file"]),
        "ssh-key remove" | "gpg-key remove" => (&[NAME, "the key's fingerprint"], &[]),
        "passkey remove" => (&[NAME, "the passkey's id"], &[]),
        "email set" | "email add" | "email remove" => (&[NAME, "the email address"], &[]),
        "admin set" | "moderator set" => (&[NAME, "on or off"], &[]),
        "quota set" => (&[NAME, "the size, or none"], &[]),
        "permission set" => (&[NAME, "the repo, or '*'", "the permission, or none"], &[]),
        _ => return None,
    };
    Some(Shape {
        values,
        options,
        switches,
    })
}

/// What a change did, for the audit trail and the terminal.
struct Done {
    /// As the web records it where it does.
    action: &'static str,
    detail: Option<String>,
    said: String,
}

impl Done {
    fn new(action: &'static str, said: impl Into<String>) -> Self {
        Self {
            action,
            detail: None,
            said: said.into(),
        }
    }

    fn detail(self, detail: impl Into<String>) -> Self {
        Self {
            detail: Some(detail.into()),
            ..self
        }
    }
}

pub async fn run(rest: &[String]) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        // stdout, not tracing, because --help output is the CLI's answer
        println!("{USAGE}\n\n{}", secret_output::USAGE);
        return Ok(());
    }
    match rest.first().map(String::as_str) {
        Some("vouch") => return vouch::vouch(&rest[1..], USAGE).await,
        Some("sessions") if rest.iter().any(|arg| arg == "--all") => return revoke_every_session(&rest[1..]).await,
        Some("unvouch") => return vouch::unvouch(&rest[1..], USAGE).await,
        _ => {}
    }
    let words = match rest.first().map(String::as_str) {
        None => bail!("missing subcommand\n\n{USAGE}"),
        Some("list" | "show") => 1,
        Some(_) => 2.min(rest.len()),
    };
    let (command, rest) = rest.split_at(words);
    let command = command.join(" ");
    // Not quoted: it may be a value put in the wrong place.
    let shape = shape(&command).with_context(|| format!("unknown subcommand\n\n{USAGE}"))?;
    let mut args = Args::parse(rest, &shape, USAGE)?;
    // Before the bucket is opened and a code is asked for, so that nothing is
    // made with nowhere to go.
    let destination = match command.as_str() {
        "2fa start" | "2fa confirm" | "2fa recovery-codes" => Some(Choice::from_args(&mut args).prepare().await?),
        _ => None,
    };
    let ctx = operator::instance(args.bucket()).await?;
    if command == "list" {
        return list(&ctx).await;
    }
    let username = args.value()?;
    access::validate_username(&username)?;
    let account = access::get_user(ctx.backend().as_ref(), &ctx.cipher, &username)
        .await?
        .0
        .with_context(|| format!("no account is called '{username}'"))?;
    // What the command gives out, after the change is saved and audited.
    let mut secrets = Vec::new();
    let done = match command.as_str() {
        "show" => return show(&ctx, &account).await,
        "ssh-key list" => return ssh_keys(&account),
        "gpg-key list" => return gpg_keys(&account),
        "passkey list" => return passkeys(&ctx, &account).await,
        "password set" => {
            let password = secret_input::read_password(args.path("--password-file")).await?;
            saved(user::set_password(&ctx, &username, Some(&password), Locale::En).await?)?;
            Done::new("user.set_password", "password changed, web sessions ended")
        }
        "password remove" => {
            ensure!(account.password_hash.is_some(), "'{username}' has no password");
            saved(user::set_password(&ctx, &username, None, Locale::En).await?)?;
            Done::new("user.set_password", "password removed, web sessions ended")
        }
        "ssh-key add" => add_ssh_key(&ctx, &account, &mut args).await?,
        "ssh-key remove" => {
            let fingerprint = args.value()?;
            saved(user::remove_pubkey(&ctx, &username, &fingerprint, Locale::En).await?)?;
            Done::new("user.remove_pubkey", "ssh key removed, web sessions ended").detail(fingerprint)
        }
        "gpg-key add" => add_gpg_key(&ctx, &account, args.path("--file")).await?,
        "gpg-key remove" => {
            let fingerprint = args.value()?;
            saved(user::remove_gpg_key(&ctx, &username, &fingerprint, Locale::En).await?)?;
            Done::new("user.remove_gpg_key", "GPG key removed").detail(fingerprint)
        }
        "passkey remove" => {
            let id = args.value()?;
            // The id is a key in the bucket, so only one of the account's own
            // is ever looked up.
            let held = passkey::list(&ctx, &account.uid).await?.iter().any(|key| key.key == id);
            ensure!(
                held && passkey::remove(&ctx, &account, &id, Locale::En).await?,
                "'{username}' has no passkey with that id ('gitquarry user passkey list' shows them)"
            );
            Done::new("passkey.remove", "passkey removed, web sessions ended").detail(id)
        }
        "2fa start" => {
            let (cas, secret) = user::enable_totp(&ctx, &username, Locale::En).await?;
            saved(cas)?;
            secrets.push(gitquarry_auth_crypto::totp::otpauth_uri(
                "gitquarry",
                &username,
                &secret,
            ));
            Done::new(
                "user.enable_totp",
                format!("2FA is off until 'gitquarry user 2fa confirm {username}' has a code of the app"),
            )
        }
        "2fa confirm" => {
            ensure!(!account.totp_enabled, "'{username}' already has 2FA on");
            ensure!(
                account.totp_secret.is_some(),
                "nothing to confirm: run 'gitquarry user 2fa start {username}' first"
            );
            let code = secret_input::read_secret(args.path("--code-file"), "code").await?;
            let (cas, codes) = user::confirm_totp(&ctx, &username, code.trim(), Locale::En).await?;
            saved(cas)?;
            secrets = codes;
            Done::new(
                "user.confirm_totp",
                "2FA is on, web sessions ended; the recovery codes are given out only now",
            )
        }
        "2fa recovery-codes" => {
            let (cas, codes) = user::regenerate_recovery_codes(&ctx, &username, Locale::En).await?;
            saved(cas)?;
            secrets = codes;
            Done::new(
                "user.regenerate_recovery_codes",
                "new recovery codes, given out only now; the old ones no longer work",
            )
        }
        "2fa disable" => {
            ensure!(account.totp_secret.is_some(), "'{username}' has no 2FA to turn off");
            saved(user::disable_totp(&ctx, &username, Locale::En).await?)?;
            Done::new("user.disable_totp", "2FA is off, web sessions ended")
        }
        "sessions revoke" => {
            user::revoke_sessions(&ctx, &username, Locale::En).await?;
            Done::new("user.revoke_sessions", "web sessions ended")
        }
        "email set" => {
            let email = args::cleared_if_empty(&args.value()?);
            saved(user::set_email(&ctx, &username, email.as_deref(), Locale::En).await?)?;
            Done::new("user.set_email", "email changed")
        }
        "email add" => {
            saved(user::add_secondary_email(&ctx, &username, &args.value()?, Locale::En).await?)?;
            Done::new("user.add_secondary_email", "email added")
        }
        "email remove" => {
            let email = args.value()?;
            saved(user::remove_secondary_email(&ctx, &username, &email, Locale::En).await?)?;
            Done::new("user.remove_secondary_email", "email removed")
        }
        "admin set" => {
            let on = args::on_off(&args.value()?)?;
            match set_admin(&ctx, &account, on).await? {
                Some(done) => done,
                None => return already(&username, "admin", on),
            }
        }
        "moderator set" => {
            let on = args::on_off(&args.value()?)?;
            if on == account.is_federation_moderator {
                return already(&username, "moderator", on);
            }
            saved(user::toggle_federation_moderator(&ctx, &username, Locale::En).await?)?;
            Done::new(
                "user.toggle_federation_moderator",
                format!("moderator: {}", shown_on_off(on)),
            )
        }
        "quota set" => {
            let size = args.value()?;
            let quota = match size.as_str() {
                "none" => None,
                size => Some(parse_size(size)?),
            };
            saved(user::set_storage_quota(&ctx, &username, quota, Locale::En).await?)?;
            Done::new("user.set_storage_quota", format!("quota: {size}"))
        }
        _ => {
            let repo = args.value()?;
            let permission = args::permission_or_none(&args.value()?)?;
            if repo != "*" {
                settings::resolve_repo_name(ctx.backend().as_ref(), &ctx.cipher, &repo)
                    .await?
                    .with_context(|| format!("there is no repo '{repo}'"))?;
            }
            saved(user::set_repo_perm(&ctx, &username, &repo, permission, Locale::En).await?)?;
            let action = match permission {
                Some(_) => "user.add_repo_perm",
                None => "user.remove_repo_perm",
            };
            Done::new(action, "permission changed").detail(repo)
        }
    };
    audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &operator::actor(),
        done.action,
        &username,
        done.detail,
    )
    .await;
    if let Some(destination) = destination {
        let secrets: Vec<_> = secrets.iter().map(String::as_str).collect();
        let written = destination.write(&secrets).await.with_context(|| {
            let again = if command == "2fa start" {
                "2fa start"
            } else {
                "2fa recovery-codes"
            };
            format!("the change to '{username}' was saved but what it made reached nobody: run 'gitquarry user {again}' again")
        })?;
        written.commit();
    }
    // stderr, not tracing: it is for the person at the terminal, and stdout is
    // left to the secrets some of these print.
    eprintln!("'{username}': {}", done.said);
    Ok(())
}

/// `rest` is what follows `user sessions`.
///
/// # Errors
///
/// Also if the sessions of some account may still be open: run again, it ends them all
/// once more.
async fn revoke_every_session(rest: &[String]) -> Result<()> {
    let Some(("revoke", rest)) = rest.split_first().map(|(verb, rest)| (verb.as_str(), rest)) else {
        bail!("unknown subcommand\n\n{USAGE}");
    };
    let shape = Shape {
        values: &[],
        options: &[],
        switches: &["--all"],
    };
    let mut args = Args::parse(rest, &shape, USAGE)?;
    let ctx = operator::instance(args.bucket()).await?;
    let ended = sessions::revoke_all(&ctx).await?;
    audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &operator::actor(),
        "user.revoke_all_sessions",
        &ctx.bucket,
        Some(format!("accounts={}, failed={}", ended.accounts, ended.failures.len())),
    )
    .await;
    // stderr, not tracing: for the person at the terminal, like every outcome here.
    eprintln!("web sessions of {} account(s) ended", ended.accounts);
    if ended.failures.is_empty() {
        return Ok(());
    }
    for failure in &ended.failures {
        eprintln!("  - {failure}"); // stderr, as above
    }
    bail!(
        "the sessions of {} account(s) may still be open: repair what is wrong and run it again",
        ended.failures.len()
    )
}

fn saved(cas: Cas) -> Result<()> {
    match cas {
        Cas::Ok => Ok(()),
        Cas::Conflict => bail!("the account changed meanwhile, nothing was saved: run it again"),
    }
}

fn already(username: &str, what: &str, on: bool) -> Result<()> {
    // stderr, not tracing: for the person at the terminal, like every outcome here.
    eprintln!("'{username}': {what} is already {}", shown_on_off(on));
    Ok(())
}

/// `None` if there was nothing to change. Not said before trying: taking the role
/// off somebody without it revokes the tokens an earlier try couldn't.
async fn set_admin(ctx: &AppContext, account: &User, on: bool) -> Result<Option<Done>> {
    let mut tokens = RoleTokens::default();
    let set = user::set_admin(ctx, &account.username, on, &mut tokens, Locale::En).await;
    tokens.record(ctx, &operator::actor(), EditedBy::Operator).await;
    let detail = format!("is_admin={on}");
    if let Err(e) = set {
        if account.is_admin && !on && e.is::<AdminTokensKept>() {
            audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &operator::actor(),
                "user.toggle_admin",
                &account.username,
                Some(detail),
            )
            .await;
        }
        return Err(e);
    }
    if account.is_admin == on && tokens.is_empty() {
        return Ok(None);
    }
    let mut said = format!("admin: {}", shown_on_off(on));
    if !tokens.revoked.is_empty() {
        let revoked = tokens.revoked.len();
        said.push_str(&format!(", {revoked} token(s) that reached the whole instance revoked"));
    }
    if !tokens.narrowed.is_empty() {
        let narrowed = tokens.narrowed.len();
        said.push_str(&format!(", {narrowed} repo:admin token(s) no longer create repos"));
    }
    Ok(Some(Done::new("user.toggle_admin", said).detail(detail)))
}

async fn add_ssh_key(ctx: &AppContext, account: &User, args: &mut Args) -> Result<Done> {
    let source = match (args.option("--pubkey"), args.path("--pubkey-file")) {
        (Some(key), None) => public_key::Source::Argument(key),
        (None, Some(path)) => public_key::Source::File(path),
        _ => bail!("give the key once, with --pubkey or --pubkey-file\n\n{USAGE}"),
    };
    let key = public_key::read_ssh(source)?;
    let fingerprint = access::key_fingerprint(&key)?;
    saved(user::add_pubkey(ctx, &account.username, &key, Locale::En).await?)?;
    let said = format!("ssh key {fingerprint} added");
    Ok(Done::new("user.add_pubkey", said).detail(fingerprint))
}

async fn add_gpg_key(ctx: &AppContext, account: &User, file: Option<PathBuf>) -> Result<Done> {
    let key = public_key::read_gpg(file).await?;
    let fingerprint = gitquarry_gpg::fingerprint(&key).await?;
    saved(user::add_gpg_key(ctx, &account.username, &key, Locale::En).await?)?;
    let said = format!("GPG key {fingerprint} added");
    Ok(Done::new("user.add_gpg_key", said).detail(fingerprint))
}

async fn list(ctx: &AppContext) -> Result<()> {
    // stdout, not tracing, because the list is the CLI's answer
    println!("NAME\tEMAIL\tADMIN\tMODERATOR\tPASSWORD\t2FA\tSSH KEYS");
    let mut names = access::list_usernames(ctx.backend().as_ref()).await?;
    names.sort();
    for name in names {
        // Gone since it was listed.
        let (Some(user), _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, &name).await? else {
            continue;
        };
        // stdout, not tracing, because the list is the CLI's answer
        println!(
            "{name}\t{}\t{}\t{}\t{}\t{}\t{}",
            user.email.as_deref().unwrap_or("-"),
            shown_on_off(user.is_admin),
            shown_on_off(user.is_federation_moderator),
            shown_on_off(user.password_hash.is_some()),
            shown_on_off(user.totp_enabled),
            user.pubkeys.len(),
        );
    }
    Ok(())
}

async fn show(ctx: &AppContext, user: &User) -> Result<()> {
    let quota = user
        .storage_quota_bytes
        .map_or_else(|| "none".to_string(), |bytes| bytes.to_string());
    let mut lines = vec![
        ("name", user.username.clone()),
        ("uid", user.uid.to_string()),
        ("email", user.email.clone().unwrap_or_else(|| "-".to_string())),
        ("admin", shown_on_off(user.is_admin).to_string()),
        ("moderator", shown_on_off(user.is_federation_moderator).to_string()),
        ("password", shown_on_off(user.password_hash.is_some()).to_string()),
        ("2fa", shown_on_off(user.totp_enabled).to_string()),
        ("quota-bytes", quota),
        (
            "created",
            user.created_at.clone().unwrap_or_else(|| "unknown".to_string()),
        ),
    ];
    if let Some(since) = &user.vouched_since {
        lines.push(("vouched-since", since.clone()));
    }
    lines.extend(user.secondary_emails.iter().map(|email| ("other-email", email.clone())));
    if let Some(permission) = user.default_permission {
        lines.push(("permission", format!("* {}", args::permission_name(permission))));
    }
    for (uid, permission) in &user.repos {
        // A deleted repo's grant stays on the account and opens nothing.
        let name = settings::find_repo_config(ctx.backend().as_ref(), uid.as_str(), &ctx.cipher)
            .await?
            .map_or_else(|| uid.to_string(), |(config, _)| config.full_name);
        lines.push(("permission", format!("{name} {}", args::permission_name(*permission))));
    }
    for (name, value) in lines {
        println!("{name}\t{value}"); // stdout, not tracing, because the account is the CLI's answer
    }
    Ok(())
}

fn ssh_keys(user: &User) -> Result<()> {
    println!("FINGERPRINT\tCOMMENT"); // stdout, not tracing, because the list is the CLI's answer
    for key in &user.pubkeys {
        let fingerprint = access::key_fingerprint(key).unwrap_or_else(|_| "unreadable".to_string());
        let comment = key.splitn(3, ' ').nth(2).unwrap_or("-");
        println!("{fingerprint}\t{comment}"); // stdout, not tracing, because the list is the CLI's answer
    }
    Ok(())
}

fn gpg_keys(user: &User) -> Result<()> {
    println!("FINGERPRINT"); // stdout, not tracing, because the list is the CLI's answer
    for key in &user.gpg_keys {
        println!("{}", key.fingerprint); // stdout, not tracing, because the list is the CLI's answer
    }
    Ok(())
}

async fn passkeys(ctx: &AppContext, user: &User) -> Result<()> {
    println!("ID\tLABEL\tCREATED\tLAST USED"); // stdout, not tracing, because the list is the CLI's answer
    for key in passkey::list(ctx, &user.uid).await? {
        let last_used = key.last_used_at.as_deref().unwrap_or("never");
        // stdout, not tracing, because the list is the CLI's answer
        println!("{}\t{}\t{}\t{last_used}", key.key, key.label, key.created_at);
    }
    Ok(())
}
