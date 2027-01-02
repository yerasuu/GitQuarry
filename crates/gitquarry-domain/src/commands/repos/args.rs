//! Flag parsing for `gitquarry repos`, kept apart from what the command does
//! so every refusal that depends only on the command line happens before the
//! bucket is opened.

use super::purge::Grace;
use crate::commands::args;
use anyhow::{Context, Result, bail};
use gitquarry_core::domain::repo_batch::BatchAction;
use gitquarry_core::domain::repo_select::Selector;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::validate;

pub(super) const USAGE: &str = "\
usage:
  gitquarry repos list|archive|unarchive|delete|restore|purge [SELECTORS] [OPTIONS]
  gitquarry repos reconcile-usage [SELECTORS] [--apply] [--json]
  gitquarry repos move NAMESPACE [--drop-grants] [SELECTORS] [OPTIONS]
  gitquarry repos visibility public|limited|private|unlisted [SELECTORS] [OPTIONS]
  gitquarry repos grant USER guest|reporter|developer|maintainer|owner [SELECTORS] [OPTIONS]
  gitquarry repos revoke USER [SELECTORS] [OPTIONS]

Selects repos by their own config and lists them, or plans (and with
--apply performs) one action on every repo selected. Selectors combine
with AND; with none, every repo is selected.

selectors:
  --namespace NAME        first path segment of the repo's name
  --owner user:UID|group:UID
  --no-owner              no owner on record, or one that no longer has the
                          namespace, as it was deleted: nobody reaches these
                          for their namespace. 'gitquarry repo move OWNER/NAME
                          OWNER/NAME' gives one to whoever is called OWNER now
  --visibility VALUE      public, limited, private or unlisted
  --archived | --not-archived
  --deleted | --not-deleted
  --inactive-since WHEN   last push (else creation) older than WHEN: unix
                          seconds, or Nd for N days ago; repos with neither
                          stamp match too
  --min-bytes N           pack plus LFS bytes of at least N
  --name GLOB             matched against the full name; * any run, ? one char
  --uid UID               only this repo; repeatable

options:
  --bucket NAME
  --usage                 list only: per-owner totals against the owner's quota
                          and the largest repos of the selection, instead of
                          the repo list
  --top N                 with --usage: how many largest repos to show (10)
  --json                  one JSON document on stdout instead of the table
  --apply                 write; without it nothing is written and the plan
                          and its digest are printed
  --plan-digest HEX       the digest of the plan --apply was reviewed against;
                          required with --apply, and refused on a mismatch
  --i-understand-purge    purge only: acknowledges that it can't be undone
  --ignore-grace          purge only: also take repos still in their grace
                          window (by default only those past it)
  --drop-grants           move only: once a repo has moved, remove every
                          permission users were given on it; the plan lists
                          whose. They can't be brought back by another move

'grant' gives USER that permission on every repo selected, over the one they
were given there before; 'revoke' takes it away. Neither touches what USER
holds through a repo's namespace (its owner, a group's members).

'reconcile-usage' compares each repo's recorded LFS bytes with what its LFS
objects hold; without --apply it only prints the drift, with --apply it
writes the measured value (no --plan-digest: each write is checked against
the config it read, and the value is measured again at write time).
Release assets need no reconcile: their bytes are read from the release
metadata each time the quota or --usage sums them.

Actions refuse to run when the selection changed since the plan was made.
'purge' acts only on soft-deleted repos (it forces --deleted and refuses
--not-deleted) whose grace window has run out unless --ignore-grace,
wipes their data for good, and needs --apply, --plan-digest and
--i-understand-purge. Stdout carries the table or JSON;
progress notes go to stderr.";

#[derive(Debug)]
pub(super) enum Command {
    List,
    Usage { top: usize },
    Act(BatchAction),
    Purge,
    Reconcile,
}

#[derive(Debug)]
pub(super) struct Args {
    pub bucket: Option<String>,
    pub command: Command,
    pub selector: Selector,
    pub json: bool,
    pub apply: bool,
    pub plan_digest: Option<String>,
    pub grace: Grace,
}

/// `None` when the user asked for help.
pub(super) fn parse(rest: &[String], now: u64) -> Result<Option<Args>> {
    let mut it = rest.iter();
    let verb = it.next().context(format!("missing subcommand\n\n{USAGE}"))?;
    if matches!(verb.as_str(), "--help" | "-h") {
        return Ok(None);
    }

    let mut bucket = None;
    let mut selector = Selector::default();
    let (mut json, mut apply, mut understand_purge, mut drop_grants) = (false, false, false, false);
    let mut grace = Grace::Respect;
    let mut plan_digest = None;
    let (mut usage, mut top) = (false, None);
    let mut positional = Vec::new();
    while let Some(arg) = it.next() {
        let mut value = |flag: &str| it.next().cloned().with_context(|| format!("{flag} needs a value"));
        match arg.as_str() {
            "--bucket" => bucket = Some(value("--bucket")?),
            "--namespace" => selector.namespace = Some(value("--namespace")?),
            "--owner" => selector.owner = Some(parse_owner(&value("--owner")?)?),
            "--no-owner" => selector.ownerless = true,
            "--visibility" => selector.visibility = Some(args::visibility(&value("--visibility")?)?),
            "--archived" => selector.archived = Some(true),
            "--not-archived" => selector.archived = Some(false),
            "--deleted" => selector.deleted = Some(true),
            "--not-deleted" => selector.deleted = Some(false),
            "--inactive-since" => selector.inactive_since = Some(parse_when(&value("--inactive-since")?, now)?),
            "--min-bytes" => {
                let raw = value("--min-bytes")?;
                selector.min_bytes = Some(
                    raw.parse()
                        .with_context(|| format!("--min-bytes: {raw:?} is not a number"))?,
                );
            }
            "--name" => selector.name_glob = Some(value("--name")?),
            "--uid" => selector.uids.push(parse_repo_uid(&value("--uid")?)?),
            "--usage" => usage = true,
            "--top" => {
                let raw = value("--top")?;
                top = Some(
                    raw.parse::<usize>()
                        .with_context(|| format!("--top: {raw:?} is not a number"))?,
                );
            }
            "--json" => json = true,
            "--apply" => apply = true,
            "--plan-digest" => plan_digest = Some(value("--plan-digest")?),
            "--i-understand-purge" => understand_purge = true,
            "--ignore-grace" => grace = Grace::Ignore,
            "--drop-grants" => drop_grants = true,
            "--help" | "-h" => return Ok(None),
            other if !other.starts_with('-') => positional.push(other),
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }

    let values = match verb.as_str() {
        "grant" => 2,
        "move" | "visibility" | "revoke" => 1,
        _ => 0,
    };
    if positional.len() != values {
        bail!("'{verb}' takes {values} value(s), got {}\n\n{USAGE}", positional.len());
    }
    if drop_grants && verb != "move" {
        bail!("--drop-grants only goes with move");
    }
    let command = match (verb.as_str(), positional.as_slice()) {
        ("list", _) => Command::List,
        ("archive", _) => Command::Act(BatchAction::Archive),
        ("unarchive", _) => Command::Act(BatchAction::Unarchive),
        ("delete", _) => Command::Act(BatchAction::SoftDelete),
        ("restore", _) => Command::Act(BatchAction::Restore),
        ("move", &[namespace]) => Command::Act(BatchAction::Move {
            namespace: namespace.to_string(),
            drop_grants,
        }),
        ("visibility", &[value]) => Command::Act(BatchAction::SetVisibility(args::visibility(value)?)),
        ("grant", &[username, permission]) => Command::Act(BatchAction::Grant {
            username: username.to_string(),
            permission: args::permission(permission)?,
        }),
        ("revoke", &[username]) => Command::Act(BatchAction::Revoke {
            username: username.to_string(),
        }),
        ("purge", _) => Command::Purge,
        ("reconcile-usage", _) => Command::Reconcile,
        (other, _) => bail!("unknown subcommand: {other}\n\n{USAGE}"),
    };

    if matches!(command, Command::Purge) {
        // A selector that could match a live repo must never reach the
        // wipe: the deleted filter is forced, not trusted from the flags.
        if selector.deleted == Some(false) {
            bail!("purge acts only on soft-deleted repos; --not-deleted can't be combined with it");
        }
        selector.deleted = Some(true);
        if apply && !understand_purge {
            bail!("purge can't be undone: add --i-understand-purge to --apply");
        }
    } else if understand_purge {
        bail!("--i-understand-purge only goes with purge");
    } else if grace == Grace::Ignore {
        bail!("--ignore-grace only goes with purge");
    }
    let command = match command {
        Command::List if usage => Command::Usage { top: top.unwrap_or(10) },
        _ if usage => bail!("--usage only goes with list, not '{verb}'"),
        _ if top.is_some() => bail!("--top only goes with --usage"),
        other => other,
    };
    if apply && matches!(command, Command::List | Command::Usage { .. }) {
        bail!("list writes nothing; --apply goes with an action");
    }
    if matches!(command, Command::Reconcile) {
        if plan_digest.is_some() {
            bail!("reconcile-usage takes no --plan-digest: it measures again when it writes");
        }
    } else if apply && plan_digest.is_none() {
        bail!("--apply needs --plan-digest: run the same command without --apply and pass the digest it prints");
    }
    if !apply && plan_digest.is_some() && !matches!(command, Command::Reconcile) {
        bail!("--plan-digest only goes with --apply");
    }

    Ok(Some(Args {
        bucket,
        command,
        selector,
        json,
        apply,
        plan_digest,
        grace,
    }))
}

/// Exactly the shape a uid is minted in, untrimmed: a `--uid` becomes the
/// `repos/<uid>/` prefix the selection reads under, so anything looser could
/// name another repo's subtree or every repo at once.
fn parse_repo_uid(raw: &str) -> Result<Uid> {
    validate::validate_repo_uid(raw)
        .ok()
        .filter(|uid| uid.as_str() == raw)
        .with_context(|| format!("--uid: expected 32 lowercase hex digits, got {raw:?}"))
}

fn parse_owner(raw: &str) -> Result<OwnerRef> {
    let owner = match raw.split_once(':') {
        Some(("user", uid)) => OwnerRef::User(Uid::from(uid.to_string())),
        Some(("group", uid)) => OwnerRef::Group(Uid::from(uid.to_string())),
        _ => bail!("--owner: expected user:UID or group:UID, got {raw:?}"),
    };
    let (OwnerRef::User(uid) | OwnerRef::Group(uid)) = &owner;
    validate::validate_owner_uid(uid.as_str()).with_context(|| format!("--owner: {raw:?}"))?;
    Ok(owner)
}

fn parse_when(raw: &str, now: u64) -> Result<u64> {
    let bad = || format!("--inactive-since: expected unix seconds or Nd (days ago), got {raw:?}");
    match raw.strip_suffix('d') {
        Some(days) => {
            let days: u64 = days.parse().with_context(bad)?;
            Ok(now.saturating_sub(days.saturating_mul(86_400)))
        }
        None => raw.parse().with_context(bad),
    }
}
