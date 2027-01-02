//! `gitquarry restore`: writes a snapshot back over the live data, or brings
//! back one repo (`--repo <uid>`) from the replica and a snapshot — see
//! `gitquarry_core::backup::restore_repo`.
//!
//! Deliberately CLI-only, with no web equivalent. A restore overwrites live
//! config, users, groups, permissions and repo metadata wholesale — it is
//! not an "undo" button, it's the thing you do once, on purpose, after
//! something went wrong, and it should require reaching the machine.
//!
//! Dry-run by default (same `--apply` shape as `fsck`/`repack`/
//! `backfill-repo-index`): it prints how many objects it would write and
//! from which snapshot, and does nothing until asked twice.
//!
//! Note what a restore is *not* needed for. The replica half of a backup
//! keeps every object at its own key in a bucket carrying the source's own
//! encryption config — so recovering a whole dead instance is
//! `gitquarry --bucket <replica>`, not a restore. This command is for the
//! other case: the instance is fine, but its config or metadata is wrong and
//! there's a snapshot of when it wasn't.

use anyhow::{Context, Result, bail};
use gitquarry_core::backup::deletion::{DeletionOutcome, RestoredDeletion};
use gitquarry_core::backup::dest::{self, Dest, Resolved, Source};
use gitquarry_core::backup::restore_accounts::{AccountKind, AccountOutcome, RestoredAccount};
use gitquarry_core::backup::restore_avatars::{AvatarOutcome, RestoredAvatar};
use gitquarry_core::backup::restore_blobs::BlobReport;
use gitquarry_core::backup::restore_config::RestoredVisibility;
use gitquarry_core::backup::restore_guards::RestoredGuards;
use gitquarry_core::backup::restore_issues::{IssueOutcome, RestoredIssue};
use gitquarry_core::backup::restore_mirrors::{MirrorOutcome, RestoredMirror};
use gitquarry_core::backup::restore_outbound::{OutboundOutcome, RestoredOutbound};
use gitquarry_core::backup::restore_peers::{PeerOutcome, RestoredPeer};
use gitquarry_core::backup::restore_refs::{ChangedRepo, ReposDiffer};
use gitquarry_core::backup::restore_repo::{self, EntitySource, Mode, RefsDiffer, RepoRestoreReport};
use gitquarry_core::backup::snapshot::{self, RestoreReport};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::{config, storage, validate};
use std::sync::Arc;
use tracing::{info, warn};

const USAGE: &str = "\
usage:
  gitquarry restore --list [--bucket NAME] [--from DEST]
  gitquarry restore <snapshot-id> [--bucket NAME] [--from DEST]
                    [--apply [--overwrite-refs | --keep-refs]]
  gitquarry restore --repo UID [<snapshot-id>] [--bucket NAME] [--from DEST]
                    [--apply [--overwrite-refs]]

Writes a snapshot's objects back over the live data, at their original
keys: the config set, plus git data, LFS objects and release files when the
snapshot holds them (--list shows its classes). A repo whose pack fails to
restore keeps its live refs.json. A repo that was deleted when the snapshot was
taken stays live if it is live now; otherwise it comes back deleted, with a new
30-day window to recover it. A restored package whose files are not in
the live bucket gets them from the replica at the same destination; the ones
it doesn't hold are listed. So does a user whose avatar in the snapshot is no
longer there; without it in the replica they keep the one they have now, if any.
An issue that is confidential now stays so, with its assignees and for those who
can read it now, even if the backup has it from when it was public; if it is gone,
as in a purged repo, the replica's copy tells whether it was. The ones the
backup would have published are listed. Nor does a repo show itself to anybody it
is closed to now: one that is private stays private, and is listed.

What was revoked since the backup stays so, and is listed. An account or group
that was deleted is not restored. One that is still there keeps its current
password, two-factor setup, keys and emails, and gets each right, role and quota
only as far as both the backup and the live bucket give it. Access tokens,
passkeys and the instance's own keys are never restored over the current ones.
The instance's settings keep the current sign-in, addresses and backup
destination. A repo keeps its current owner, and the protected branches and tags, required
reviewers and limits of both. Its webhooks and external mirrors keep their current
settings, and the ones that are gone come back turned off. If that leaves nobody to administer the instance, it says how to get in again.

Dry-run unless --apply is passed.

--apply is refused, with nothing written, if the branches, tags or default
branch of a live repo aren't the backup's: any repo whose git data the snapshot
holds, or the one of --repo. A repo that is gone, or whose refs.json is
damaged, doesn't stop it.

  --list        list the snapshots available and stop
  --repo UID    restore only this repo (e.g. one purged by mistake): its
                packs, refs, LFS objects and releases from the replica, its
                config and other entities from <snapshot-id> (default: the
                newest complete snapshot holding it, or the newest
                incomplete one if none is). refs.json is written last. Its
                former names redirect to it again, unless something else
                has taken them since.
                The replica is the source of git, LFS and releases even
                when the snapshot holds them too (backup_snapshot_blobs);
                restore the whole <snapshot-id> to take them from there.
  --overwrite-refs
                with --apply, restore even so: what was pushed, moved or
                deleted since the backup is undone, in every repo restored.
  --keep-refs   with <snapshot-id> --apply, restore everything except the git
                data (branches, tags, default branch and packs) of the repos
                that differ, which stays as it is, and list them. Not with
                --repo or --overwrite-refs.
  --from DEST   where the snapshots live, if not the configured backup
                destination (bucket:<name> | path:/abs/dir | self)

A whole-instance recovery does NOT need this: the replica half of a backup
is a bootable bucket, so that case is 'gitquarry --bucket <replica>'. This
command is for putting config/metadata back to what a snapshot holds while
the instance itself is fine.

Restoring rewrites live objects. There is no undo beyond taking another
snapshot first.";

/// What the command line asked for. `None` from [`parse_args`] means
/// `--help` was asked for and already printed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub bucket: Option<String>,
    pub from: Option<String>,
    pub snapshot_id: Option<String>,
    pub list: bool,
    /// Already validated: it becomes the `repos/<uid>/` key prefix.
    pub repo: Option<Uid>,
    /// Dry-run unless this is set — a restore overwrites live data, so it
    /// takes two runs to do anything.
    pub apply: bool,
    /// Restore even the repos whose live refs aren't the backup's.
    pub overwrite_refs: bool,
    /// Restore the rest, and leave the git data of those repos as it is.
    pub keep_refs: bool,
}

pub fn parse_args(rest: &[String]) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bucket" => args.bucket = Some(it.next().cloned().context("--bucket needs a value")?),
            "--from" => args.from = Some(it.next().cloned().context("--from needs a value")?),
            "--list" => args.list = true,
            "--repo" => {
                let raw = it.next().context("--repo needs a repo uid")?;
                args.repo = Some(validate::validate_repo_uid(raw)?);
            }
            "--apply" => args.apply = true,
            "--overwrite-refs" => args.overwrite_refs = true,
            "--keep-refs" => args.keep_refs = true,
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(None);
            }
            other if other.starts_with('-') => bail!("unexpected argument: {other}\n\n{USAGE}"),
            id if args.snapshot_id.is_none() => args.snapshot_id = Some(id.to_string()),
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    if args.list && args.repo.is_some() {
        bail!("--list and --repo don't go together: list first, then restore\n\n{USAGE}");
    }
    if args.overwrite_refs && (args.list || !args.apply) {
        bail!("--overwrite-refs only goes with --apply\n\n{USAGE}");
    }
    if args.keep_refs && (args.list || !args.apply || args.repo.is_some()) {
        bail!("--keep-refs only goes with <snapshot-id> --apply\n\n{USAGE}");
    }
    if args.keep_refs && args.overwrite_refs {
        bail!("--keep-refs and --overwrite-refs don't go together\n\n{USAGE}");
    }
    if !args.list && args.snapshot_id.is_none() && args.repo.is_none() {
        bail!("which snapshot? pass an id, or --list to see them\n\n{USAGE}");
    }
    Ok(Some(args))
}

pub async fn run(rest: &[String]) -> Result<()> {
    let Some(args) = parse_args(rest)? else {
        return Ok(());
    };
    let Args {
        bucket: bucket_arg,
        from,
        snapshot_id,
        list,
        repo,
        apply,
        overwrite_refs,
        keep_refs,
    } = args;

    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match bucket_arg {
        Some(b) => b,
        None => conf
            .default_bucket_name()
            .map(str::to_string)
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(&bucket)?.clone();
    let backend = storage::build_backend(&bucket_cfg)?.backend;
    let cipher = Arc::new(snapshot::open_live_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?);
    gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;

    // Where the snapshots are: `--from`, else whatever the instance's own
    // settings point at. Read from the bucket rather than re-specified, so
    // the common case needs no flag at all.
    let (settings, _etag) = storage::settings::get_settings(backend.as_ref(), &cipher).await?;
    let configured = from
        .as_deref()
        .or(settings.backup_dest.as_deref())
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .context("no backup destination configured and no --from given: where are the snapshots?")?;
    let target = Dest::parse(configured)?;
    let source = Source {
        bucket_name: &bucket,
        backend: &backend,
        cipher: &cipher,
        config_path: &config_path,
    };
    let resolved = dest::resolve(&target, &source).await?;

    let mode = match (apply, overwrite_refs, keep_refs) {
        (false, _, _) => Mode::DryRun,
        (true, true, _) => Mode::ApplyOverRefs,
        (true, false, true) => Mode::ApplyKeepRefs,
        (true, false, false) => Mode::Apply,
    };
    if let Some(uid) = repo {
        return run_repo(
            &resolved,
            &backend,
            &cipher,
            &bucket,
            &uid,
            snapshot_id.as_deref(),
            mode,
        )
        .await;
    }

    let available = snapshot::list(&resolved.backend, &resolved.cipher).await?;
    if list {
        if available.is_empty() {
            info!("gitquarry: no snapshots at {configured}");
            return Ok(());
        }
        info!("snapshots at {configured} (newest first):");
        for manifest in &available {
            info!(
                "  {}  {} object(s), {} bytes  [{}]{}",
                manifest.id,
                manifest.objects,
                manifest.bytes,
                manifest.classes.join(","),
                if manifest.complete { "" } else { "  (INCOMPLETE)" }
            );
        }
        return Ok(());
    }

    let id = snapshot_id.expect("checked above");
    let restored = snapshot::restore(
        &resolved.backend,
        &resolved.cipher,
        backend.as_ref(),
        &cipher,
        &id,
        mode,
    )
    .await;
    let report = match restored {
        Ok(report) => report,
        Err(e) => {
            let Some(ReposDiffer(repos)) = e.downcast_ref() else {
                return Err(e);
            };
            warn!(
                "repos whose branches or tags aren't as the snapshot has them ({}):",
                repos.len()
            );
            list_changed(repos);
            bail!(
                "the live refs of {} repo(s) differ from those of snapshot {id}, so nothing was written; add \
                 --overwrite-refs to put them back to the snapshot's and lose what was pushed, moved or deleted since, \
                 or --keep-refs to leave their git data as it is and restore the rest",
                repos.len()
            );
        }
    };

    if !report.manifest.complete {
        // Restoring a partial snapshot is allowed — it's still the best copy
        // available — but it must never look like a full one.
        warn!("warning: snapshot {id} is INCOMPLETE (some objects failed to capture, or were deleted since)");
    }
    if !report.refs_changed.is_empty() {
        let outcome = match mode {
            Mode::DryRun => {
                "--apply also needs --overwrite-refs, which moves them back, removes them or brings them back, or \
                 --keep-refs, which leaves the git data of those repos as it is"
            }
            Mode::ApplyKeepRefs => "their git data was left as it is, and the rest restored",
            Mode::Apply | Mode::ApplyOverRefs => "the restore moves them back, removes them or brings them back",
        };
        warn!(
            "warning: {} repo(s) have branches or tags that aren't as the snapshot has them; {outcome}:",
            report.refs_changed.len(),
        );
        list_changed(&report.refs_changed);
    }
    say_packs_kept(report.packs_kept);
    if !apply {
        info!(
            "gitquarry: would restore {} object(s) ({} bytes) from snapshot {id} over the live data in {bucket}.",
            report.restored, report.bytes
        );
        if report.blobs.copied > 0 {
            info!(
                "it would also copy {} missing package file(s) ({} bytes) from the replica.",
                report.blobs.copied, report.blobs.bytes
            );
        }
        warn_missing_blobs(&report.blobs);
        list_settled(&report);
        if !report.failures.is_empty() {
            warn!("objects that would fail ({}):", report.failures.len());
            for failure in &report.failures {
                warn!("  - {failure}");
            }
            bail!(
                "{} object(s) don't open, so --apply would fail on them",
                report.failures.len()
            );
        }
        info!("(dry-run -- run again with --apply to actually overwrite them)");
        return Ok(());
    }

    info!(
        "gitquarry: restored {} object(s) ({} bytes) from snapshot {id}.",
        report.restored, report.bytes
    );
    if report.blobs.copied > 0 {
        info!(
            "copied {} missing package file(s) ({} bytes) from the replica.",
            report.blobs.copied, report.blobs.bytes
        );
    }
    warn_missing_blobs(&report.blobs);
    list_settled(&report);
    if !report.failures.is_empty() {
        warn!("failures ({}):", report.failures.len());
        for failure in &report.failures {
            warn!("  - {failure}");
        }
    }
    // The derived indexes aren't in a snapshot (see `backup::inventory`),
    // and a restored entity set can disagree with whatever they currently
    // hold — saying so here is the difference between a working restore and
    // a repo that exists but shows up nowhere.
    info!("next: run 'gitquarry backfill-repo-index --apply' to rebuild the derived indexes.");
    if !report.failures.is_empty() {
        bail!("{} object(s) failed to restore", report.failures.len());
    }
    let kept = match mode {
        Mode::ApplyKeepRefs => format!(", git data of {} repo(s) left as it was", report.refs_changed.len()),
        Mode::DryRun | Mode::Apply | Mode::ApplyOverRefs => String::new(),
    };
    gitquarry_core::storage::audit::record(
        backend.as_ref(),
        &cipher,
        &super::operator::actor(),
        "instance.restore",
        &bucket,
        Some(format!(
            "snapshot {id}: {} object(s) restored, {} package file(s) copied from the replica, {} not found{kept}",
            report.restored,
            report.blobs.copied,
            report.blobs.missing.len()
        )),
    )
    .await;
    Ok(())
}

/// Doesn't fail the command: everything the backup holds was restored, and
/// running it again wouldn't find these.
fn warn_missing_blobs(blobs: &BlobReport) {
    if blobs.missing.is_empty() {
        return;
    }
    warn!(
        "package files that neither the live bucket nor the backup holds ({}); downloading them answers 404 until \
         they are published again:",
        blobs.missing.len()
    );
    for missing in &blobs.missing {
        warn!("  - {missing}");
    }
}

fn say_packs_kept(packs: u64) {
    if packs > 0 {
        info!("{packs} pack(s) are already live and intact, so they stay as they are");
    }
}

fn list_changed(repos: &[ChangedRepo]) {
    for repo in repos {
        warn!("  - {repo}");
    }
}

/// Everything that doesn't come back as the snapshot has it. Said of a dry run too,
/// which finds the same.
fn list_settled(report: &RestoreReport) {
    if report.kept > 0 {
        info!(
            "{} object(s) of the snapshot aren't restored, so as not to bring back what was revoked or deleted since",
            report.kept
        );
    }
    list_accounts(&report.accounts);
    list_revoked(report);
    if !report.settings_kept.is_empty() {
        warn!(
            "settings of the instance that stay as they are now, or as strict, and not as in the backup: {}",
            report.settings_kept.join(", ")
        );
    }
    list_avatars(&report.avatars);
    list_deletions(&report.deletions);
    list_visibilities(&report.visibilities);
    list_guards(&report.guards);
    list_peers(&report.peers);
    list_mirrors(&report.mirrors);
    list_outbound("webhooks", &report.webhooks);
    list_outbound("external mirrors", &report.external_mirrors);
    list_issues(&report.issues);
    if report.no_administrator {
        warn!(
            "no account administers the instance once this is restored: make one with 'gitquarry admin create NAME', \
             or make an account that is there one with 'gitquarry user admin set NAME on' (and 'gitquarry user \
             password set NAME' if it has no password)"
        );
    }
}

fn list_accounts(accounts: &[RestoredAccount]) {
    if accounts.is_empty() {
        return;
    }
    warn!(
        "accounts and groups that don't come back as the backup has them ({}):",
        accounts.len()
    );
    for RestoredAccount { kind, name, outcome } in accounts {
        let outcome = match outcome {
            AccountOutcome::StaysDeleted => "deleted since: not restored".to_string(),
            AccountOutcome::NameTaken => {
                "the name is of another one now, which stays as it is: not restored".to_string()
            }
            AccountOutcome::Disabled if *kind == AccountKind::Group => {
                "its current record is lost: restored without members, whom an administrator has to add".to_string()
            }
            AccountOutcome::Disabled => "its current record is lost, so what was revoked can't be told: restored with \
                                         no password, two-factor setup, keys, emails or rights; give it back what it \
                                         should have"
                .to_string(),
            AccountOutcome::Kept(kept) => {
                let kept: Vec<_> = kept.iter().map(ToString::to_string).collect();
                format!("restored, but as it is now in: {}", kept.join(", "))
            }
        };
        let kind = match kind {
            AccountKind::User => "user",
            AccountKind::Group => "group",
        };
        warn!("  - {kind} {name}: {outcome}");
    }
}

fn list_revoked(report: &RestoreReport) {
    if !report.revoked.is_empty() {
        warn!("credentials of the backup that were revoked since, and stay so:");
        for revoked in &report.revoked {
            warn!("  - {} {}(s)", revoked.count, revoked.kind);
        }
    }
    if !report.instance_keys.is_empty() {
        warn!(
            "keys of the instance that were replaced since the backup, and stay as they are: {}",
            report.instance_keys.join(", ")
        );
    }
}

fn list_deletions(deletions: &[RestoredDeletion]) {
    if deletions.is_empty() {
        return;
    }
    info!(
        "repos that were deleted when the snapshot was taken ({}):",
        deletions.len()
    );
    for RestoredDeletion { uid, name, outcome } in deletions {
        let outcome = match outcome {
            DeletionOutcome::KeptLive => "not deleted now, stays live",
            DeletionOutcome::GraceRestarted => "deleted, with a new 30-day window to recover it",
        };
        info!("  - {name} ({uid}): {outcome}");
    }
}

fn list_avatars(avatars: &[RestoredAvatar]) {
    if avatars.is_empty() {
        return;
    }
    info!(
        "users whose avatar in the snapshot is no longer in the live bucket ({}):",
        avatars.len()
    );
    for RestoredAvatar { username, outcome } in avatars {
        let outcome = match outcome {
            AvatarOutcome::FromReplica => "copied from the replica",
            AvatarOutcome::KeptLive => "no usable copy in the replica, keeps the current one",
            AvatarOutcome::Removed => "no usable copy in the replica, left with none",
        };
        info!("  - {username}: {outcome}");
    }
}

/// Said of a dry run too, which finds the same.
fn list_visibilities(repos: &[RestoredVisibility]) {
    if repos.is_empty() {
        return;
    }
    warn!(
        "repos that the backup would have left more open than they are now, or than the replica has them if they are \
         gone ({}):",
        repos.len()
    );
    for RestoredVisibility {
        repo,
        name,
        backup,
        now,
        restored,
    } in repos
    {
        match now {
            Some(now) => warn!("  - {name} ({repo}): {now} now and {backup} in the backup: restored as {restored}"),
            None => warn!(
                "  - {name} ({repo}): its config can't be read now, and it is {backup} in the backup: restored as \
                 {restored}; change it if it was more open"
            ),
        }
    }
}

fn list_guards(repos: &[RestoredGuards]) {
    if repos.is_empty() {
        return;
    }
    warn!(
        "repos that keep their current owner or stricter rules, which the backup lacks ({}):",
        repos.len()
    );
    for RestoredGuards { repo, name, kept } in repos {
        let kept: Vec<_> = kept.iter().map(ToString::to_string).collect();
        warn!("  - {name} ({repo}): {}", kept.join(", "));
    }
}

/// Said of a dry run too, which finds the same.
fn list_peers(peers: &[RestoredPeer]) {
    if peers.is_empty() {
        return;
    }
    warn!(
        "federation peers that the backup would have left more open than they are now ({}):",
        peers.len()
    );
    for RestoredPeer { name, outcome } in peers {
        let outcome = match outcome {
            PeerOutcome::KeptBan => "banned now, or in the replica if it is gone: stays banned, with its current data",
            PeerOutcome::KeptLevel => "has a lower access level now: keeps it",
            PeerOutcome::KeptLink => {
                "linked in another way now: keeps its current addresses and limit of requests, and is a sister only if \
                 it is now"
            }
            PeerOutcome::Gone => {
                "not linked now: restored as a new link, with the lowest access level, which only lets it browse; raise it if it had \
                 another, or unlink it"
            }
            PeerOutcome::MaybeBanned => {
                "its record can't be read and may have been a ban: restored as banned, which the public list of bans \
                 shows; lift the ban if it had none"
            }
        };
        warn!("  - {name}: {outcome}");
    }
}

/// Said of a dry run too, which finds the same.
fn list_mirrors(mirrors: &[RestoredMirror]) {
    if mirrors.is_empty() {
        return;
    }
    warn!(
        "publish mirrors that don't come back as the backup has them, so as not to publish more than they do now ({}):",
        mirrors.len()
    );
    for RestoredMirror {
        repo,
        id,
        label,
        outcome,
        enabled,
    } in mirrors
    {
        let outcome = match outcome {
            MirrorOutcome::KeptCurrent => "publishes less now than in the backup: keeps its current settings",
            MirrorOutcome::CantTell => {
                "its settings aren't the backup's, and which publish less can't be told: keeps the current ones"
            }
            MirrorOutcome::Rewrites => {
                "publishes more now than in the backup: restored with the backup's settings, which rewrite the public \
                 history the next time it is published"
            }
            MirrorOutcome::KeptOff => "turned off now: restored with the backup's settings",
            MirrorOutcome::Unknown => {
                "gone or unreadable now, so it may have been deleted or changed: restored with the stricter of the \
                 settings that the backup has"
            }
        };
        let state = if *enabled {
            "turned on"
        } else {
            "turned off; check its settings before turning it on"
        };
        let name = if label.is_empty() { id } else { label };
        warn!("  - {name} ({id}) of repo {repo}: {outcome}; {state}");
    }
}

/// Said of a dry run too, which finds the same.
fn list_outbound(kind: &str, restored: &[RestoredOutbound]) {
    if restored.is_empty() {
        return;
    }
    warn!(
        "{kind} that don't come back as the backup has them ({}):",
        restored.len()
    );
    for RestoredOutbound { repo, id, outcome } in restored {
        let outcome = match outcome {
            OutboundOutcome::KeptCurrent => "keeps its current settings, and is on only if it was in the backup too",
            OutboundOutcome::TurnedOff => {
                "gone or unreadable now, so it may have been deleted or changed: restored turned off; check its \
                 settings before turning it on"
            }
        };
        warn!("  - {id} of repo {repo}: {outcome}");
    }
}

/// Said of a dry run too, which finds the same.
fn list_issues(issues: &[RestoredIssue]) {
    if issues.is_empty() {
        return;
    }
    warn!(
        "issues that the backup could have published, and what becomes of each, as they are now or, if they are gone, \
         as the replica has them ({}):",
        issues.len()
    );
    for RestoredIssue { repo, number, outcome } in issues {
        let outcome = match outcome {
            IssueOutcome::KeptConfidential => {
                "confidential now and public in the backup: stays confidential, with its current readers and assignees"
            }
            IssueOutcome::OtherIssue => {
                "confidential now, and the backup has another issue under its number: restored as confidential, which \
                 only the repo's developers can read"
            }
            IssueOutcome::LiveUnreadable => {
                "can't be read now and may be confidential: restored as confidential, which only the repo's developers \
                 can read; take the mark off if it was public"
            }
            IssueOutcome::BackupUnreadable => {
                "is or may be confidential now, and the backup's copy is damaged: not restored"
            }
            IssueOutcome::ThreadLeftOut => {
                "public now, and the backup has its comments, history, questions or time but not the issue, which may \
                 have been confidential: they weren't restored"
            }
        };
        warn!("  - issue {number} of repo {repo}: {outcome}");
    }
}

/// [`warn_missing_blobs`] for one repo, and as little of a failure.
fn warn_missing_from_repo(report: &RepoRestoreReport) {
    if !report.missing.is_empty() {
        warn!(
            "objects of this repo that neither the live bucket nor the replica holds ({}); downloading them fails \
             until they are uploaded again:",
            report.missing.len()
        );
        for missing in &report.missing {
            warn!("  - {missing}");
        }
    }
    for unchecked in &report.unchecked {
        warn!("couldn't check whether anything is missing from the replica: {unchecked}");
    }
}

fn list_redirects(report: &RepoRestoreReport, mode: Mode) {
    if report.redirects.is_empty() {
        return;
    }
    info!(
        "former names of this repo that {} to it again ({}):",
        if mode == Mode::DryRun {
            "would redirect"
        } else {
            "redirect"
        },
        report.redirects.len()
    );
    for former in &report.redirects {
        info!("  - {former}");
    }
    if report.entities_from == EntitySource::Replica {
        warn!(
            "these come from the replica alone, which can't tell a redirect that the purge deleted from one that had \
             ended before it: if another repo or a group took one of these names after the repo left it, and was gone \
             by the next backup, the name leads to this repo again. Creating a repo under a name ends its redirect"
        );
    }
}

/// Last of all, so that the operator has the rest of the answer by then.
///
/// # Errors
///
/// A redirect couldn't be read or written.
fn check_redirects(report: &RepoRestoreReport) -> Result<()> {
    if report.redirect_failures.is_empty() {
        return Ok(());
    }
    warn!(
        "redirects from a former name that couldn't be read or written ({}):",
        report.redirect_failures.len()
    );
    for failure in &report.redirect_failures {
        warn!("  - {failure}");
    }
    bail!(
        "{} redirect(s) can't be restored, so a former name of this repo may not lead to it; nothing else of the \
         repo is affected",
        report.redirect_failures.len()
    )
}

async fn run_repo(
    resolved: &Resolved,
    live: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    bucket: &str,
    uid: &Uid,
    snapshot_id: Option<&str>,
    mode: Mode,
) -> Result<()> {
    if !resolved.replica {
        bail!(
            "restoring a repo needs the replica for its git data, and a 'self' backup destination \
             holds only snapshots: pass --from with the replica's destination"
        );
    }
    let restored = restore_repo::restore_repo(&resolved.backend, live, cipher, uid, snapshot_id, mode).await;
    let report = match restored {
        Ok(report) => report,
        Err(e) => {
            let Some(RefsDiffer(names)) = e.downcast_ref() else {
                return Err(e);
            };
            warn!("branches or tags that aren't as the backup has them ({}):", names.len());
            for name in names {
                warn!("  - {name}");
            }
            bail!(
                "the live refs of repo {uid} differ from the backup's, so nothing was written; add --overwrite-refs to \
                 put them back to the backup's and lose what was pushed, moved or deleted since"
            );
        }
    };
    let entities_from = match &report.entities_from {
        EntitySource::Snapshot(id) => format!("snapshot {id}"),
        EntitySource::Replica => "the replica (no snapshot holds this repo)".to_string(),
    };
    if report.snapshot_incomplete {
        warn!(
            "warning: {entities_from} is INCOMPLETE (some objects failed to capture, or were deleted since): the \
             repo may come back without some of its merge requests, locks or mirrors"
        );
    }
    if !report.passed_over.is_empty() {
        warn!(
            "newer snapshots hold this repo too, but they are incomplete: {} (pass one's id to use it instead)",
            report.passed_over.join(", ")
        );
    }
    if !report.refs_changed.is_empty() {
        warn!(
            "warning: {} branch(es) or tag(s) aren't as the backup has them; the restore moves them back, removes them \
             or brings them back{}:",
            report.refs_changed.len(),
            if mode == Mode::DryRun {
                ", so --apply also needs --overwrite-refs"
            } else {
                ""
            }
        );
        for name in &report.refs_changed {
            warn!("  - {name}");
        }
    }
    if !report.refs_restored && report.failures.is_empty() {
        warn!("the replica holds no refs.json for repo {uid}: it comes back with no branches or tags");
    }
    if report.lfs_kept > 0 {
        info!(
            "{} LFS object(s) are already live and intact, so they stay as they are",
            report.lfs_kept
        );
    }
    say_packs_kept(report.packs_kept);
    if report.undeleted {
        info!("the backed-up config marks repo {uid} as deleted; the restore clears that so it serves again");
    }
    list_visibilities(report.visibility.as_slice());
    list_guards(report.guards.as_slice());
    list_mirrors(&report.mirrors);
    list_outbound("webhooks", &report.webhooks);
    list_outbound("external mirrors", &report.external_mirrors);
    list_issues(&report.issues);
    if mode == Mode::DryRun {
        info!(
            "gitquarry: would restore repo {uid}: {} object(s) ({} bytes) from the replica and {} entity object(s) \
             from {entities_from}, refs.json last.",
            report.replica_objects, report.replica_bytes, report.entity_objects
        );
        if !report.failures.is_empty() {
            warn!("objects that would fail ({}):", report.failures.len());
            for failure in &report.failures {
                warn!("  - {failure}");
            }
            bail!(
                "{} object(s) don't open, so --apply would fail on them",
                report.failures.len()
            );
        }
        warn_missing_from_repo(&report);
        list_redirects(&report, mode);
        info!("(dry-run -- run again with --apply to actually overwrite them)");
        return check_redirects(&report);
    }

    info!(
        "gitquarry: restored repo {uid}: {} object(s) ({} bytes) from the replica and {} entity object(s) from \
         {entities_from}.",
        report.replica_objects, report.replica_bytes, report.entity_objects
    );
    if !report.failures.is_empty() {
        warn!("failures ({}):", report.failures.len());
        for failure in &report.failures {
            warn!("  - {failure}");
        }
        bail!(
            "{} object(s) failed to restore, so refs.json was not written and the repo isn't usable yet; \
             run the restore again",
            report.failures.len()
        );
    }
    warn_missing_from_repo(&report);
    list_redirects(&report, mode);
    // The repo's name claim and its owner/visible/permission indexes are
    // derived and not part of a per-repo restore: without the backfill the
    // repo exists but nothing resolves its name.
    info!("next: run 'gitquarry backfill-repo-index --apply' so the repo's name and listings point at it again.");
    gitquarry_core::storage::audit::record(
        live.as_ref(),
        cipher,
        &super::operator::actor(),
        "instance.restore",
        &format!("{bucket}/repo:{uid}"),
        Some(format!(
            "{} object(s) restored from {entities_from}",
            report.replica_objects + report.entity_objects
        )),
    )
    .await;
    check_redirects(&report)
}
