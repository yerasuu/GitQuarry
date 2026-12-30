//! `gitquarry mirror deletions`, `approve`, `cancel` and `restore`: the
//! operator commands around [`super::list_pending`], the queue's decisions
//! and [`super::restore_deleted_ref`].
//! Here rather than in `gitquarry-domain` for the same reason as
//! `publish-gc`: only this crate reads external mirrors.
//!
//! The repo is read through a throwaway local mirror, never the server's own
//! cache directory, which a running server may be writing at the same time;
//! every write goes to the bucket by compare-and-swap, as the server's own.

use super::{
    DeletionSide, PendingRef, PendingRelease, PendingStatus, RestorePlan, RestoreRequest, list_pending,
    on_former_remote, restorable,
};
use crate::access::{self, ExternalMirror};
use crate::divergence::MirrorRefName;
use crate::validate::validate_mirror_id;
use anyhow::{Context, Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::{config, storage, validate};
use std::fmt::Write as _;
use std::sync::Arc;
use tracing::info;

const USAGE: &str = "\
usage:
  gitquarry mirror deletions --repo OWNER/NAME [--mirror ID] [--bucket NAME]
  gitquarry mirror approve|cancel --repo OWNER/NAME --mirror ID --side local|remote --expect VALUE
                                  (--ref REF | --release TAG [--asset NAME]) [--bucket NAME]
  gitquarry mirror restore --repo OWNER/NAME --mirror ID --ref REF --side local|remote
                           [--expect SHA] [--as REF] [--apply] [--bucket NAME]
  gitquarry mirror diff --repo OWNER/NAME --mirror ID --ref REF [--file PATH]
                        [--local-offset N] [--remote-offset N] [--bucket NAME]
  gitquarry mirror force --repo OWNER/NAME --mirror ID --ref REF --direction local|remote
                         [--apply --confirm-ref REF [--confirm-head]] [--bucket NAME]
  gitquarry mirror restore --repo OWNER/NAME --release TAG [--apply] [--bucket NAME]
  gitquarry mirror releases-trash list|restore|purge ...

'releases-trash' and 'restore --release' (see 'gitquarry mirror releases-trash
--help') list, restore and purge the releases the trash holds.

'diff' and 'force' (see 'gitquarry mirror diff --help') look at, and overwrite
one side of, a ref that diverged between the repo and the mirror's remote.

deletions lists, per external mirror of the repo, the deletions waiting for
approval (pending, approved, cancelled) and the records of the deletions it
applied: 'restorable' while within the mirror's applied_retention_days (30
by default), 'restored' once restored, 'expired' after that. A queued release
or asset deletion is listed as 'release TAG' or 'release TAG asset NAME',
with the etag, sha256 or forge id it was judged on in place of the sha.

approve and cancel decide one queued deletion, the way the settings tab
does: approve lets a later sync apply it, cancel keeps it from ever being
applied until the ref or release changes. --expect is the sha (or, for a
release, the value) the listing shows: a deletion queued again since at
another one is refused rather than decided unseen, and so is approving in an
archived repo, whose mirrors delete nothing. Audited as
mirror.deletion.approved or mirror.deletion.cancelled with actor 'operator'.

restore recreates a branch or tag the mirror deleted, at the sha of the
newest restorable record of that side and ref, or of the one --expect names,
on that same side: 'local' for one deleted in this repo, 'remote' for one
deleted on the forge. It never overwrites a ref that exists again: --as restores it under another name
instead and leaves that ref as it is. It needs the objects still in
the repo's packs, which 'gitquarry repack' keeps while the record is
restorable. Without --apply it only says what it would do, after the same
checks (a remote one asks the forge for its refs). Audited as
mirror.deletion.restored with actor 'operator'.

  --repo OWNER/NAME  the repo
  --mirror ID        the external mirror (16 lowercase hex digits)
  --ref REF          the full ref name, e.g. refs/tags/v1 or refs/heads/main
  --side SIDE        local or remote: where the ref was deleted (restore), or
                     where the deletion applies (approve, cancel)
  --as REF           with restore, the full ref name to restore it under, a
                     branch for a branch and a tag for a tag; one that exists
                     at another commit is refused
  --release TAG      the tag of a queued release deletion
  --asset NAME       with --release, the asset of a queued asset deletion
  --expect VALUE     the sha or value the deletions listing shows; with
                     restore, the sha of the record to restore
  --apply            restore";

/// What the audit log names as the one who restored.
pub(crate) const ACTOR: &str = "operator";

#[derive(Debug)]
enum Command {
    Deletions {
        mirror: Option<String>,
    },
    Restore {
        mirror: String,
        ref_name: String,
        side: DeletionSide,
        expect: Option<String>,
        new_name: Option<MirrorRefName>,
        apply: bool,
    },
    Decide {
        approve: bool,
        mirror: String,
        side: DeletionSide,
        target: Queued,
        expect: String,
    },
}

/// What `approve`/`cancel` names in the queue.
#[derive(Debug)]
enum Queued {
    Ref(String),
    Release { tag: String, asset: Option<String> },
}

#[derive(Debug)]
struct Args {
    bucket: Option<String>,
    /// Already sanitized.
    repo: String,
    command: Command,
}

/// `Ok(None)` when `--help` was asked for and already printed.
fn parse_args(rest: &[String]) -> Result<Option<Args>> {
    let mut it = rest.iter();
    let subcommand = match it.next().map(String::as_str) {
        Some("--help" | "-h") | None => {
            println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
            return Ok(None);
        }
        Some(sub @ ("deletions" | "restore" | "approve" | "cancel")) => sub,
        Some(other) => bail!("unknown mirror command: {other}\n\n{USAGE}"),
    };
    let (mut bucket, mut repo, mut mirror, mut ref_name, mut side) = (None, None, None, None, None);
    let (mut tag, mut asset, mut expect, mut new_name) = (None, None, None, None);
    let mut apply = false;
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--bucket" => bucket = Some(value()?),
            "--repo" => repo = Some(validate::sanitize_path(&value()?)?),
            "--mirror" => {
                let id = value()?;
                validate_mirror_id(&id)?;
                mirror = Some(id);
            }
            "--ref" => {
                let name = value()?;
                if super::DeletionClass::of_ref(&name).is_none() {
                    bail!("--ref takes the full name of a branch or tag, e.g. refs/tags/v1: {name:?}");
                }
                ref_name = Some(name);
            }
            "--side" => {
                side = Some(match value()?.as_str() {
                    "local" => DeletionSide::Local,
                    "remote" => DeletionSide::Remote,
                    other => bail!("--side is local or remote, not {other:?}"),
                })
            }
            "--release" => {
                let name = value()?;
                crate::validate::validate_mirror_ref_name(&format!("refs/tags/{name}"))
                    .with_context(|| format!("--release takes a tag name: {name:?}"))?;
                tag = Some(name);
            }
            "--asset" => {
                let name = value()?;
                if name.is_empty() || name.contains('/') || name.chars().any(char::is_control) {
                    bail!("--asset takes a file name: {name:?}");
                }
                asset = Some(name);
            }
            "--expect" => {
                let value = value()?;
                if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    bail!("--expect takes the value the deletions listing shows: {value:?}");
                }
                expect = Some(value);
            }
            "--as" if subcommand == "restore" => {
                new_name = Some(
                    value()?
                        .parse()
                        .context("--as takes the full name of a branch or tag, e.g. refs/heads/rescued")?,
                )
            }
            "--apply" if subcommand == "restore" => apply = true,
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(None);
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    let repo = repo.with_context(|| format!("--repo is required\n\n{USAGE}"))?;
    let decided = matches!(subcommand, "approve" | "cancel");
    if !decided && (tag.is_some() || asset.is_some()) {
        bail!("only approve and cancel take --release or --asset\n\n{USAGE}");
    }
    let command = match subcommand {
        "deletions" if ref_name.is_some() || side.is_some() || expect.is_some() => {
            bail!("deletions takes no --ref, --side or --expect\n\n{USAGE}")
        }
        "deletions" => Command::Deletions { mirror },
        _ if decided => {
            let target = match (ref_name, tag, asset) {
                (Some(name), None, None) => Queued::Ref(name),
                (None, Some(tag), asset) => Queued::Release { tag, asset },
                (None, None, Some(_)) => bail!("--asset needs --release"),
                _ => bail!("{subcommand} takes either --ref or --release\n\n{USAGE}"),
            };
            let expect = expect.context("--expect is required")?;
            if matches!(target, Queued::Ref(_)) {
                validate::validate_sha(&expect).context("--expect takes the sha of a ref deletion")?;
            }
            Command::Decide {
                approve: subcommand == "approve",
                mirror: mirror.context("--mirror is required")?,
                side: side.context("--side is required")?,
                target,
                expect,
            }
        }
        _ => {
            if let Some(sha) = &expect {
                validate::validate_sha(sha).context("--expect takes the sha of a ref deletion")?;
            }
            Command::Restore {
                mirror: mirror.context("--mirror is required")?,
                ref_name: ref_name.context("--ref is required")?,
                side: side.context("--side is required")?,
                expect,
                new_name,
                apply,
            }
        }
    };
    Ok(Some(Args { bucket, repo, command }))
}

/// Runs the command; `before_manifest_write` first, when it is one that may
/// write to the repo's refs, and before the mirror it acts on is read.
///
/// # Errors
///
/// Bad arguments, a config or bucket that can't be opened, and whatever the
/// action itself is refused for.
pub async fn run(rest: &[String], before_manifest_write: impl AsyncFn(&mut AppContext, &ResolvedRepo)) -> Result<()> {
    if matches!(rest.first().map(String::as_str), Some("diff" | "force")) {
        return crate::force::command::run(rest, before_manifest_write).await;
    }
    if let Some("releases-trash") = rest.first().map(String::as_str) {
        return super::release_trash_command::run(&rest[1..]).await;
    }
    // `restore --release TAG` is the release trash's restore, not a ref's.
    if rest.first().is_some_and(|sub| sub == "restore") && rest.iter().any(|arg| arg == "--release") {
        return super::release_trash_command::run(rest).await;
    }
    let Some(args) = parse_args(rest)? else {
        return Ok(());
    };
    let cache = tempfile::tempdir().context("creating a temporary mirror directory")?;
    let mut ctx = open(args.bucket, cache.path()).await?;
    let resolved = ctx
        .resolve_repo(&args.repo)
        .await?
        .with_context(|| format!("repo '{}' doesn't exist in bucket '{}'", args.repo, ctx.bucket))?;
    match args.command {
        Command::Deletions { mirror } => {
            let mirrors = match mirror {
                Some(id) => vec![stored_mirror(&ctx, &resolved, &id).await?],
                None => access::list_external_mirrors(ctx.backend().as_ref(), &ctx.cipher, &resolved.uid).await?,
            };
            let mut out = String::new();
            for mirror in &mirrors {
                render_mirror(&mut out, &ctx, &resolved, mirror).await?;
            }
            print!("{out}"); // stdout, not tracing, because the listing is the CLI's answer
        }
        Command::Restore {
            mirror,
            ref_name,
            side,
            expect,
            new_name,
            apply,
        } => {
            let id = mirror;
            let mirror = stored_mirror(&ctx, &resolved, &id).await?;
            let mut request = RestoreRequest {
                side,
                ref_name: &ref_name,
                expected_sha: expect.as_deref(),
                new_name: new_name.as_ref(),
            };
            let mut plan = super::preview_restore(&ctx, &resolved, &mirror, request).await?;
            if apply {
                before_manifest_write(&mut ctx, &resolved).await;
                let mirror = stored_mirror(&ctx, &resolved, &id).await?;
                // That may have added a newer record of the same ref.
                request.expected_sha = Some(&plan.record.expected_sha);
                plan = super::restore_deleted_ref(&ctx, &resolved, &mirror, request, ACTOR).await?;
            }
            println!("{}", render_plan(&plan, apply)); // stdout, not tracing, because the outcome is the CLI's answer
            if !apply {
                info!("(dry-run -- run again with --apply to restore)");
            }
        }
        Command::Decide {
            approve,
            mirror,
            side,
            target,
            expect,
        } => {
            let mirror = stored_mirror(&ctx, &resolved, &mirror).await?;
            let (uid, id, repo) = (&resolved.uid, &mirror.id, &args.repo);
            let what = match &target {
                Queued::Ref(ref_name) => {
                    let entry = PendingRef {
                        side,
                        ref_name,
                        expected_sha: &expect,
                    };
                    match approve {
                        true => super::approve(&ctx, uid, repo, id, entry, ACTOR).await?,
                        false => super::cancel(&ctx, uid, repo, id, entry, ACTOR).await?,
                    }
                    ref_name.clone()
                }
                Queued::Release { tag, asset } => {
                    let entry = PendingRelease {
                        side,
                        tag,
                        asset: asset.as_deref(),
                        precondition: &expect,
                    };
                    match approve {
                        true => super::approve_release(&ctx, uid, repo, id, entry, ACTOR).await?,
                        false => super::cancel_release(&ctx, uid, repo, id, entry, ACTOR).await?,
                    }
                    entry.describe()
                }
            };
            let verb = if approve { "approved" } else { "cancelled" };
            // stdout, not tracing, because the outcome is the CLI's answer
            println!("{verb}: {} {what} at {expect}", side.as_str());
        }
    }
    Ok(())
}

/// An instance over the configured bucket whose local mirrors live under
/// `mirrors_root`, with every optional module and the post-push mirror sync
/// off: nothing here serves, and nothing should sync behind the command.
pub(crate) async fn open(bucket: Option<String>, mirrors_root: &std::path::Path) -> Result<AppContext> {
    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match bucket {
        Some(b) => b,
        None => conf
            .default_bucket_name()
            .map(str::to_string)
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(&bucket)?.clone();
    let backend = storage::build_backend(&bucket_cfg)?.backend;
    let cipher =
        gitquarry_core::crypto::bootstrap::open_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?;
    gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;
    Ok(AppContext {
        bucket,
        ssh_bind: String::new(),
        mirrors_root: mirrors_root.to_path_buf(),
        config_path,
        exe_path: std::env::current_exe().context("locating the gitquarry binary")?,
        backend,
        locks: Default::default(),
        names_in_creation: Default::default(),
        copy_slots: Default::default(),
        incoming_bytes: Default::default(),
        cipher: Arc::new(cipher),
        mirror_max_age: std::time::Duration::from_secs(60),
        mirror_max_size_bytes: 0,
        mirror_large_repo_threshold_bytes: u64::MAX,
        oidc: None,
        search_rate_limiter: Default::default(),
        tracker_write_rate_limiter: Default::default(),
        remote_merges_rate_limiter: Default::default(),
        login_attempts: Default::default(),
        gq_logins: Default::default(),
        username_lookups: Default::default(),
        git_rate_limiter: Default::default(),
        suggest_rate_limiter: Default::default(),
        api_limits: Default::default(),
        lfs_limits: Default::default(),
        federation: None,
        tracker: None,
        artifacts: None,
        web_enabled: false,
        ssh_hybrid_host_key: false,
        push_create: None,
        max_repos_per_account: None,
        trust_forwarded_for: false,
        webhooks: Default::default(),
        mirror_asset_trust: Default::default(),
        mirror_pack_memory: conf.mirrors().pack_max_memory(),
        events: Default::default(),
        mirror_sync: None,
        visible_repo_uids_cache: Default::default(),
        home_page_cache: Default::default(),
        shutdown: Default::default(),
        readiness: Default::default(),
    })
}

pub(crate) async fn stored_mirror(ctx: &AppContext, resolved: &ResolvedRepo, id: &str) -> Result<ExternalMirror> {
    access::get_external_mirror(ctx.backend().as_ref(), &ctx.cipher, &resolved.uid, id)
        .await?
        .0
        .with_context(|| format!("the repo has no external mirror {id}"))
}

/// One header line per mirror, then one line per record:
/// `<state> <side> <ref> <sha> <created_at> by <who>`.
async fn render_mirror(
    out: &mut String,
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
) -> Result<()> {
    let days = mirror.applied_retention().as_secs() / (24 * 60 * 60);
    let _ = writeln!(
        out,
        "mirror {} ({}), deletions {:?}, records kept {days} days",
        mirror.id,
        mirror.display_name(),
        mirror.deletions
    );
    let records = list_pending(ctx, &resolved.uid, &mirror.id).await?;
    if records.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for record in &records {
        let state = match record.status {
            PendingStatus::Applied if restorable(mirror, record) => "restorable",
            PendingStatus::Applied if on_former_remote(mirror, record) => "former-remote",
            PendingStatus::Applied => "expired",
            PendingStatus::Restored => "restored",
            PendingStatus::Pending => "pending",
            PendingStatus::Approved => "approved",
            PendingStatus::Cancelled => "cancelled",
        };
        let (what, expected) = match record.release_target() {
            Some(target) => (target.describe(), target.precondition),
            None => (record.ref_name.clone(), record.expected_sha.as_str()),
        };
        let _ = write!(
            out,
            "  {state:<10} {:<6} {what} {expected} {}",
            record.side.as_str(),
            record.created_at
        );
        if let Some(who) = &record.decided_by {
            let _ = write!(out, " by {who}");
        }
        if let (Some(who), Some(at)) = (&record.restored_by, &record.restored_at) {
            let _ = write!(out, ", restored by {who} at {at}");
        }
        out.push('\n');
    }
    Ok(())
}

fn render_plan(plan: &RestorePlan, applied: bool) -> String {
    let record = &plan.record;
    let what = format!(
        "{} {} at {} (deleted {}{})",
        record.side.as_str(),
        record.ref_name,
        record.expected_sha,
        record.created_at,
        record
            .decided_by
            .as_deref()
            .map(|who| format!(" by {who}"))
            .unwrap_or_default()
    );
    let outcome = match (plan.already_there, applied) {
        (true, true) => "already there, record marked restored",
        (true, false) => "already there, would mark the record restored",
        (false, true) => "restored",
        (false, false) => "would restore",
    };
    match plan.ref_name == record.ref_name {
        true => format!("{outcome}: {what}"),
        false => format!("{outcome} as {}: {what}", plan.ref_name),
    }
}
