//! `gitquarry mirror releases-trash list|restore|purge`, and its spelling
//! `gitquarry mirror restore --release TAG`: the operator side of the release
//! trash. The records, the claims and the refusals are
//! `gitquarry_core::storage::remote`'s; this side parses, picks the record and
//! reports, and audits what it changed as `operator`.
//!
//! A restore and a purge only say what they would do until `--apply`. A
//! record a restore or a purge has claimed is listed as in progress; the
//! command is what settles one whose operation died halfway, so a restore
//! takes a `restoring` record over and a purge finishes a `purging` one.

use super::command::{ACTOR, open};
use anyhow::{Context, Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::domain::release;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::audit::format_unix_secs;
use gitquarry_core::storage::remote::{TrashEntry, TrashId, TrashKind, TrashRefusal, TrashStatus};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::unix_secs;

pub(crate) const USAGE: &str = "\
usage:
  gitquarry mirror releases-trash list --repo OWNER/NAME [--release TAG] [--bucket NAME]
  gitquarry mirror releases-trash restore --repo OWNER/NAME (--id ID | --release TAG) [--apply] [--bucket NAME]
  gitquarry mirror releases-trash purge --repo OWNER/NAME --id ID [--apply --confirm-id ID] [--bucket NAME]
  gitquarry mirror releases-trash purge --repo OWNER/NAME --older-than-days N [--apply] [--bucket NAME]
  gitquarry mirror restore --repo OWNER/NAME --release TAG [--apply] [--bucket NAME]

The release trash holds the releases and assets that an external mirror's
sync (or a user) deleted, with their bytes still in the bucket.

list shows every record: id, state, what it holds, who deleted it and when,
and the cause. 'restoring' and 'purging' mean an operation holds the record.

restore puts a record back: the whole release, or the one asset. It refuses
when the tag has a live release again or the asset's file name is taken, and
on an archived repo.
--release TAG picks the record of that tag when only one can be restored,
else lists the ids. Audited as release.trash.restore.

purge deletes a record's bytes for good. By id it needs --apply and the same
id again in --confirm-id. --older-than-days N purges, with --apply, every
record deleted more than N days ago that is trashed, restored or half purged.
Audited as release.trash.purge.

A mirror's sync purges by itself what that mirror deleted longer ago than its
release_trash_retention_days (30 by default, 0 for never; mirrors tab).

Without --apply both only say what they would do.";

#[derive(Debug)]
enum Sub {
    List { tag: Option<String> },
    Restore { target: Target, apply: bool },
    Purge { target: PurgeTarget, apply: bool },
}

#[derive(Debug)]
enum Target {
    Id(TrashId),
    Tag(String),
}

#[derive(Debug)]
enum PurgeTarget {
    Id { id: TrashId, confirm: Option<TrashId> },
    OlderThanDays(u64),
}

#[derive(Debug)]
struct Args {
    bucket: Option<String>,
    repo: String,
    sub: Sub,
}

/// `rest` is what follows `releases-trash`, or `restore ...` when the
/// operator used `mirror restore --release`.
fn parse_args(rest: &[String]) -> Result<Option<Args>> {
    let mut it = rest.iter();
    let sub = match it.next().map(String::as_str) {
        Some("--help" | "-h") | None => {
            println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
            return Ok(None);
        }
        Some(sub @ ("list" | "restore" | "purge")) => sub,
        Some(other) => bail!("unknown releases-trash command: {other}\n\n{USAGE}"),
    };
    let (mut bucket, mut repo, mut tag, mut id, mut confirm, mut days) = (None, None, None, None, None, None);
    let mut apply = false;
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--bucket" => bucket = Some(value()?),
            "--repo" => repo = Some(gitquarry_core::validate::sanitize_path(&value()?)?),
            "--release" => {
                let raw = value()?;
                gitquarry_core::validate::validate_rev(&raw)?;
                tag = Some(raw);
            }
            "--id" => id = Some(value()?.parse::<TrashId>()?),
            "--confirm-id" if sub == "purge" => confirm = Some(value()?.parse::<TrashId>()?),
            "--older-than-days" if sub == "purge" => {
                let raw = value()?;
                days = Some(
                    raw.parse::<u64>()
                        .with_context(|| format!("--older-than-days: {raw:?} is not a number of days"))?,
                );
            }
            "--apply" if sub != "list" => apply = true,
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(None);
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    let repo = repo.with_context(|| format!("--repo is required\n\n{USAGE}"))?;
    let sub = match sub {
        "list" if id.is_some() => bail!("list takes --release, not --id\n\n{USAGE}"),
        "list" => Sub::List { tag },
        "restore" => Sub::Restore {
            target: match (id, tag) {
                (Some(id), None) => Target::Id(id),
                (None, Some(tag)) => Target::Tag(tag),
                _ => bail!("restore takes --id or --release, one of them\n\n{USAGE}"),
            },
            apply,
        },
        _ => Sub::Purge {
            target: match (id, days) {
                (Some(id), None) => PurgeTarget::Id { id, confirm },
                (None, Some(days)) if tag.is_none() && confirm.is_none() => PurgeTarget::OlderThanDays(days),
                _ => bail!("purge takes --id or --older-than-days, one of them\n\n{USAGE}"),
            },
            apply,
        },
    };
    Ok(Some(Args { bucket, repo, sub }))
}

fn state(status: TrashStatus) -> &'static str {
    match status {
        TrashStatus::Trashed => "trashed",
        TrashStatus::Restored => "restored",
        TrashStatus::Restoring => "restoring",
        TrashStatus::Purging => "purging",
        TrashStatus::Unknown => "unknown",
    }
}

/// `<id> <state> <tag> <what> <deleted_at> by <who> [(<origin>: <reason>)]`.
fn render(entry: &TrashEntry) -> String {
    let record = &entry.record;
    let what = match (record.kind, record.meta.assets.first()) {
        (TrashKind::Release, _) => format!("release, {} asset(s)", record.meta.assets.len()),
        (TrashKind::Asset, Some(asset)) => format!("asset {}", asset.filename),
        (TrashKind::Asset | TrashKind::Unknown, _) => "unknown".to_string(),
    };
    let mut line = format!(
        "{} {:<9} {} [{what}] {} by {}",
        entry.id,
        state(record.status),
        record.meta.tag,
        format_unix_secs(record.deleted_at),
        record.deleted_by
    );
    if !record.origin.is_empty() || !record.reason.is_empty() {
        line.push_str(&format!(" ({}: {})", record.origin, record.reason));
    }
    line
}

pub(crate) async fn run(rest: &[String]) -> Result<()> {
    let Some(args) = parse_args(rest)? else {
        return Ok(());
    };
    let cache = tempfile::tempdir().context("creating a temporary mirror directory")?;
    let ctx = open(args.bucket, cache.path()).await?;
    let resolved = ctx
        .resolve_repo(&args.repo)
        .await?
        .with_context(|| format!("repo '{}' doesn't exist in bucket '{}'", args.repo, ctx.bucket))?;
    let remote = &resolved.remote;
    match args.sub {
        Sub::List { tag } => {
            let entries = remote.list_release_trash(tag.as_deref()).await?;
            if entries.is_empty() {
                println!("(none)"); // stdout, not tracing, because the listing is the CLI's answer
            }
            for entry in &entries {
                println!("{}", render(entry)); // stdout, not tracing, because the listing is the CLI's answer
            }
        }
        Sub::Restore { target, apply } => {
            release::require_unarchived(&resolved, Locale::En).await?;
            let entry = pick_for_restore(remote.list_release_trash(None).await?, target)?;
            let verb = if apply { "restoring" } else { "would restore" };
            println!("{verb}: {}", render(&entry)); // stdout, not tracing, because the outcome is the CLI's answer
            if apply {
                match remote.restore_release(&entry.id).await {
                    Ok(Cas::Ok) => audit(&ctx, &args.repo, "release.trash.restore", &entry).await,
                    Ok(Cas::Conflict) => bail!(
                        "not restored: tag {} has a live release again or that asset already exists",
                        entry.record.meta.tag
                    ),
                    Err(e) => return Err(refusal_context(e)),
                }
                println!("restored."); // stdout, not tracing, because the outcome is the CLI's answer
            } else {
                tracing::info!("(dry-run -- run again with --apply to restore)");
            }
        }
        Sub::Purge { target, apply } => {
            let entries = remote.list_release_trash(None).await?;
            let chosen = match target {
                PurgeTarget::Id { id, confirm } => {
                    let entry = entries
                        .into_iter()
                        .find(|e| e.id == id)
                        .with_context(|| format!("no release trash record {id}"))?;
                    if apply && confirm.as_ref() != Some(&id) {
                        bail!("purging {id} deletes its bytes for good: repeat the id as --confirm-id {id}");
                    }
                    vec![entry]
                }
                PurgeTarget::OlderThanDays(days) => older_than(entries, days),
            };
            for entry in &chosen {
                println!("{}{}", if apply { "purging: " } else { "would purge: " }, render(entry)); // stdout, not tracing, because the outcome is the CLI's answer
            }
            if chosen.is_empty() {
                println!("(nothing to purge)"); // stdout, not tracing, because the outcome is the CLI's answer
            }
            if apply {
                for entry in &chosen {
                    remote.purge_trashed(&entry.id).await.map_err(refusal_context)?;
                    audit(&ctx, &args.repo, super::AUDIT_RELEASE_TRASH_PURGED, entry).await;
                }
            } else if !chosen.is_empty() {
                tracing::info!("(dry-run -- run again with --apply to purge)");
            }
        }
    }
    Ok(())
}

/// A record that is being restored counts, so an operator can settle one a
/// crashed restore left claimed; a restored one never does.
fn pick_for_restore(entries: Vec<TrashEntry>, target: Target) -> Result<TrashEntry> {
    let mut candidates: Vec<TrashEntry> = match &target {
        Target::Id(id) => entries.into_iter().filter(|e| &e.id == id).collect(),
        Target::Tag(tag) => entries
            .into_iter()
            .filter(|e| &e.record.meta.tag == tag)
            .filter(|e| matches!(e.record.status, TrashStatus::Trashed | TrashStatus::Restoring))
            .collect(),
    };
    match candidates.len() {
        0 => bail!("no release trash record to restore for {target:?}"),
        1 => Ok(candidates.remove(0)),
        _ => bail!(
            "several records match, pick one with --id:\n{}",
            candidates.iter().map(render).collect::<Vec<_>>().join("\n")
        ),
    }
}

/// Never a record an operation holds as `restoring`: its owner may still be
/// running. A half-purged one is finished.
fn older_than(entries: Vec<TrashEntry>, days: u64) -> Vec<TrashEntry> {
    let now = unix_secs();
    let cutoff = now.saturating_sub(days.saturating_mul(24 * 60 * 60));
    entries
        .into_iter()
        .filter(|e| {
            matches!(
                e.record.status,
                TrashStatus::Trashed | TrashStatus::Restored | TrashStatus::Purging
            )
        })
        .filter(|e| e.record.deleted_at < cutoff)
        .collect()
}

fn refusal_context(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<TrashRefusal>() {
        Some(refusal) => anyhow::anyhow!("refused: {refusal}"),
        None => error,
    }
}

async fn audit(ctx: &AppContext, repo: &str, action: &str, entry: &TrashEntry) {
    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        ACTOR,
        action,
        repo,
        Some(format!("{} ({})", entry.record.meta.tag, entry.id)),
    )
    .await;
}
