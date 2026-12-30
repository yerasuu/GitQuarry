//! One publish run (`docs/publish-mirror-concept.md` §4–§5): host gate →
//! build and gate every ref locally ([`super::snapshot`], or
//! [`super::history`] for a history mirror) → push → record.
//!
//! The order is the contract. Every gate of every ref has run, on the
//! objects actually written, before anything leaves this machine; one
//! blocked ref blocks the whole run, and the push of all refs is one atomic
//! `git push`, so a run publishes everything or nothing. A snapshot's
//! public branch only ever moves by fast-forward: its parent is the public
//! head as the run found it. A history run forces only onto a new epoch,
//! and then only with a lease.
//!
//! Direction is push-only by construction: nothing in this module writes
//! into the private repo or reads a public object back into it.

use super::audit::{self, Finding, GateReport};
use super::epoch::{Fingerprint, config_fingerprint, published_epoch, repo_files_fingerprint};
use super::log::{self, GateRecord, PublicHead, PublishLog, PublishRun, RefRun, RunOutcome, stored_error};
use super::mapping::mirror_prefix;
use super::objects::{Oid, to_hex};
use super::snapshot::{self, RefBuild, RefError, Snapshot};
use super::{PublishMirror, PublishMode};
use crate::access::RefSyncStatus;
use crate::archived::allow_writes;
use crate::force::purged_meanwhile;
use crate::git_remote;
use crate::sweep_lease;
use anyhow::{Context, Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::{REPOS_PREFIX, list_all_keys};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use std::path::Path;
use std::time::Instant;
use tracing::{debug, info, warn};

/// The "publish now" button: one mirror, enabled or not, with the error
/// handed back to the click instead of only to the log. Queues behind any
/// sweep of the same repo, the same exclusion as
/// [`crate::engine::sync_one_mirror_now`].
///
/// What is published is the stored mirror as it is once its turn comes.
/// `mirror`, as the user saw it, only tells which one, and whether it was
/// disabled while this waited.
///
/// # Errors
///
/// Whatever stopped the run from publishing: a gate, a public branch moved
/// by somebody else, the remote, the repo archived or deleted meanwhile, the
/// mirror changed meanwhile. The run is recorded either way. Or the repo is
/// archived or deleted already, the mirror is gone or was disabled since
/// `mirror` was read, or another server on the same bucket kept its mirrors to
/// itself ([`crate::sweep_lease`]), and then nothing ran.
pub async fn publish_mirror_now(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &PublishMirror,
) -> Result<PublishRun> {
    let _sweep_guard = ctx.locks.lock(&crate::engine::sweep_lock_key(&resolved.uid)).await;
    let lease = sweep_lease::take(ctx, &resolved.uid).await?;
    let publish = async {
        allow_writes(resolved).await?;
        let Some((stored, etag)) = super::get_latest(ctx, &resolved.uid, &mirror.id).await? else {
            bail!("no such publish mirror: {}", mirror.id);
        };
        if mirror.enabled && !stored.enabled {
            bail!("the publish mirror was disabled before its turn came: nothing was published");
        }
        publish_once(ctx, resolved, &stored, &etag).await
    };
    match lease.run(publish).await {
        Some(run) => run,
        None => bail!(sweep_lease::LOST),
    }
}

/// The periodic sweep's half: every enabled publish mirror of one repo, one
/// at a time. A mirror failing is recorded on it and logged, never a reason
/// to skip the others. While the repo is archived or deleted nothing is
/// published and nothing recorded; the first sweep after unarchiving or
/// restoring it publishes what is due.
///
/// # Errors
///
/// Fails only when the repo's config, its mirror list or its lease can't be
/// read.
pub async fn publish_repo_mirrors(ctx: &AppContext, resolved: &ResolvedRepo) -> Result<()> {
    let _sweep_guard = ctx.locks.lock(&crate::engine::sweep_lock_key(&resolved.uid)).await;
    // Same rule as the external mirrors' sweep: a repo its owner deleted is
    // not published anywhere any more. Neither is one it archived.
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    if config.deleted_at.is_some() || config.archived {
        return Ok(());
    }
    let mirrors = super::list_with_etags(ctx, &resolved.uid).await?;
    if !mirrors.iter().any(|(mirror, _etag)| mirror.enabled) {
        return Ok(());
    }
    let Some(lease) = sweep_lease::try_take(ctx, &resolved.uid).await? else {
        debug!(target: "publish", repo = %resolved.uid, "not published: another instance on this bucket is at this repo's mirrors");
        return Ok(());
    };
    // What is published can't be taken back, so what follows goes past the read
    // cache: another process may have just deleted the repo, disabled a mirror
    // or excluded a path from it.
    if resolved.remote.get_repo_config_uncached().await?.deleted_at.is_some() {
        return Ok(());
    }
    let publish_enabled = async {
        for (listed, _etag) in mirrors.iter().filter(|(mirror, _etag)| mirror.enabled) {
            let (mirror, etag) = match super::get_latest(ctx, &resolved.uid, &listed.id).await {
                Ok(Some((mirror, etag))) if mirror.enabled => (mirror, etag),
                Ok(_) => continue,
                Err(e) => {
                    warn!(target: "publish", repo = %resolved.uid, mirror = %listed.id, error = %without_contents(&e), "couldn't read the publish mirror, not published");
                    continue;
                }
            };
            if let Err(refused) = allow_writes(resolved).await {
                debug!(target: "publish", repo = %resolved.uid, %refused, "not published");
                break;
            }
            if let Err(e) = publish_once(ctx, resolved, &mirror, &etag).await {
                warn!(
                    target: "publish",
                    repo = %resolved.uid,
                    mirror = %mirror.id,
                    error = %stored_error(&without_contents(&e)),
                    "publish run failed"
                );
            }
        }
    };
    if lease.run(publish_enabled).await.is_none() {
        warn!(target: "publish", repo = %resolved.uid, "publish sweep cut: its lease was lost to another instance");
    }
    Ok(())
}

/// One snapshot about to be pushed.
struct Push {
    ref_name: String,
    commit: Oid,
    parent: Option<Oid>,
    head: PublicHead,
}

/// Runs and records one publish of `mirror`. The caller holds the sweep
/// lock and read `mirror`, stored as `etag`, under it: [`allow_push`] refuses
/// the push once another version is stored.
async fn publish_once(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &PublishMirror,
    etag: &str,
) -> Result<PublishRun> {
    let started = Instant::now();
    let mut run = PublishRun {
        started_at: gitquarry_core::storage::audit::format_unix_secs(unix_secs()),
        duration_ms: 0,
        mode: mirror.mode,
        epoch: Some(mirror.filter_epoch),
        forced: false,
        commits_rewritten: 0,
        commits_reused: 0,
        commits_collapsed: 0,
        host: None,
        refs: Vec::new(),
        outcome: RunOutcome::Failed,
        error: None,
    };
    let result = execute(ctx, resolved, mirror, etag, &mut run).await;
    run.duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    // The mirror's own credentials come out of everything the run stores or
    // returns: `stored_error` only strips URL userinfo, and the far side's
    // text inside a git or API error can quote a token in any other shape.
    let secrets = [mirror.token.expose(), mirror.inbound_token.expose()];
    if let Err(e) = &result {
        run.error = Some(stored_error(&git_remote::redact_secrets(
            &without_contents(e),
            &secrets,
        )));
    }
    for error in run.refs.iter_mut().filter_map(|r| r.error.as_mut()) {
        *error = git_remote::redact_secrets(error, &secrets);
    }
    settle_ref_outcomes(&mut run);
    info!(
        target: "publish",
        repo = %resolved.uid,
        mirror = %mirror.id,
        outcome = ?run.outcome,
        epoch = mirror.filter_epoch,
        forced = run.forced,
        duration_ms = run.duration_ms,
        "publish run finished"
    );
    let fingerprint = result.as_ref().ok().cloned();
    let recorded = record(ctx, resolved, mirror, &run, fingerprint).await;
    // A purge that listed the repo before any of it was written doesn't delete
    // it, however the run ended.
    if purged_meanwhile(resolved).await {
        if let Err(e) = discard(ctx, resolved, mirror).await {
            warn!(target: "publish", repo = %resolved.uid, mirror = %mirror.id, error = %without_contents(&e),
                "the repo was purged during a publish run, but what the run stored couldn't be removed");
        }
    // The deletion of a mirror takes its log, and this run may have written another.
    } else if matches!(super::get_latest(ctx, &resolved.uid, &mirror.id).await, Ok(None))
        && let Err(e) = log::delete(ctx, &resolved.uid, &mirror.id).await
    {
        warn!(target: "publish", repo = %resolved.uid, mirror = %mirror.id, error = %without_contents(&e),
            "the mirror was deleted during a publish run, but the run's log couldn't be removed");
    }
    match (result, recorded) {
        (Err(e), _) => Err(anyhow::anyhow!(run.error.unwrap_or_else(|| stored_error(
            &git_remote::redact_secrets(&without_contents(&e), &secrets)
        )))),
        (Ok(_), Err(e)) => Err(e.context("the run finished but couldn't be recorded")),
        (Ok(_), Ok(())) => Ok(run),
    }
}

/// Deletes everything runs of `mirror` keep in the bucket of a purged repo:
/// every epoch's packs and mapping, and the log. By listing, because deleting
/// the log as the entity it is would archive a copy of it.
async fn discard(ctx: &AppContext, resolved: &ResolvedRepo, mirror: &PublishMirror) -> Result<()> {
    let backend = ctx.backend();
    let mut stored = list_all_keys(backend.as_ref(), &mirror_prefix(&resolved.uid, &mirror.id)).await?;
    let logs = format!("{REPOS_PREFIX}/{}/publish-log/", resolved.uid);
    stored.extend(list_all_keys(backend.as_ref(), &logs).await?);
    let outcome = backend.delete_many(&stored).await?;
    if outcome.confirmed < outcome.attempted {
        bail!(
            "{} of {} objects weren't deleted",
            outcome.attempted - outcome.confirmed,
            outcome.attempted
        );
    }
    Ok(())
}

/// Asked right before the push, past the read cache: building what is pushed can
/// take minutes, and what goes out can't be taken back. So the repo has to be
/// neither archived nor deleted, the host still allowed, and the mirror exactly
/// the one the run was built from. Any edit of it refuses the push, a path newly
/// excluded above all; the next run goes by the new version.
///
/// # Errors
///
/// Any of that isn't so, or can't be read.
pub(super) async fn allow_push(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &PublishMirror,
    etag: &str,
) -> Result<()> {
    allow_writes(resolved).await?;
    let host = audit::host_gate(&mirror.remote_url, &super::allowed_hosts(ctx).await?);
    if let Some(error) = host_summary(&host) {
        bail!("blocked by the host gate, nothing was pushed: {error}");
    }
    match super::get_latest(ctx, &resolved.uid, &mirror.id).await? {
        Some((_same, now)) if now == etag => Ok(()),
        Some(_edited) => bail!("the publish mirror was changed during this run: nothing was pushed, publish it again"),
        None => bail!("the publish mirror was deleted during this run: nothing was pushed"),
    }
}

/// The run itself; sets `run`'s outcome, refs and host gate as it goes, and
/// returns the fingerprint of what the public side holds afterwards.
async fn execute(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &PublishMirror,
    etag: &str,
    run: &mut PublishRun,
) -> Result<Fingerprint> {
    // The publish edge of the host allowlist: narrowing it after a mirror
    // was saved must stop the mirror, not wait for its next edit.
    let host = audit::host_gate(&mirror.remote_url, &super::allowed_hosts(ctx).await?);
    let host_error = host_summary(&host);
    run.host = Some(GateRecord::from(host));
    if let Some(error) = host_error {
        run.outcome = RunOutcome::Blocked;
        bail!("blocked by the host gate, nothing was pushed: {error}");
    }
    if mirror.token.is_empty() {
        bail!("no token configured for the public remote");
    }
    let url = mirror.remote_url.as_str();
    let token = mirror.token.expose();
    // Before taking the repo's lock, like the external mirrors: the round
    // trip most likely to be slow must not hold up clones and pushes.
    let remote_refs = git_remote::ls_remote_refs(url, token).await?;
    let log = log::get(ctx, &resolved.uid, &mirror.id).await?;
    match mirror.mode {
        PublishMode::Snapshot => {
            execute_snapshot(ctx, resolved, (mirror, etag), run, remote_refs, log).await?;
            Ok(Fingerprint {
                config: config_fingerprint(mirror),
                repo_files: repo_files_fingerprint(None),
            })
        }
        PublishMode::History => {
            super::history::run::execute(ctx, resolved, (mirror, etag), run, &remote_refs, &log).await
        }
    }
}

async fn execute_snapshot(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    (mirror, etag): (&PublishMirror, &str),
    run: &mut PublishRun,
    remote_refs: std::collections::HashMap<String, String>,
    log: PublishLog,
) -> Result<()> {
    let url = mirror.remote_url.as_str();
    let token = mirror.token.expose();
    let scratch = gitquarry_core::git::scratch_dir(&std::env::temp_dir())?;
    let scratch_path = scratch.path().to_path_buf();
    let local = ctx.open_mirror_read(resolved).await?;
    let owned_mirror = mirror.clone();
    // The private repo's lock moves in with `local`, so it is held for the
    // local half only and released before anything touches the network.
    let build = tokio::task::spawn_blocking(move || {
        let build = snapshot::build(&local.path, &scratch_path, &owned_mirror, &remote_refs, &log);
        drop(local);
        build
    })
    .await
    .context("the publish task panicked")??;

    run.refs = build.refs.iter().map(ref_run).collect();
    if build.refs.is_empty() {
        bail!("no branch of this repo matches the mirror's published branches");
    }
    if let Some((r, error)) = build.refs.iter().find_map(|r| r.error.as_ref().map(|e| (r, e))) {
        if matches!(error, RefError::Foreign { .. }) {
            run.outcome = RunOutcome::Diverged;
        }
        bail!("{}: {error}", r.ref_name);
    }
    let blocked: Vec<String> = build
        .refs
        .iter()
        .filter(|r| !r.gates_passed())
        .map(|r| format!("{} ({})", r.ref_name, failed_gates(&r.gates)))
        .collect();
    if !blocked.is_empty() {
        run.outcome = RunOutcome::Blocked;
        bail!("blocked by the gates, nothing was pushed: {}", blocked.join("; "));
    }

    let pushes: Vec<Push> = build
        .refs
        .iter()
        .filter_map(|r| match r.snapshot {
            Some(Snapshot::New { commit, tree, parent }) => Some(Push {
                ref_name: r.ref_name.clone(),
                commit,
                parent,
                head: PublicHead {
                    commit: to_hex(&commit),
                    tree: to_hex(&tree),
                    private: Some(to_hex(&r.private_head)),
                },
            }),
            _ => None,
        })
        .collect();
    if pushes.is_empty() {
        run.outcome = RunOutcome::Unchanged;
        return Ok(());
    }
    let verify_path = scratch.path().to_path_buf();
    tokio::task::spawn_blocking(move || snapshot::verify_scratch(&verify_path, &build))
        .await
        .context("the publish task panicked")??;

    log::update(ctx, &resolved.uid, &mirror.id, |log| {
        for push in &pushes {
            log.pending.insert(push.ref_name.clone(), push.head.clone());
        }
    })
    .await
    .context("recording the snapshot about to be pushed")?;

    let scratch_repo = scratch.path().join("public.git");
    let mut refspecs = Vec::with_capacity(pushes.len());
    for push in &pushes {
        // Fetched only now, after every check of the scratch repo: these are
        // public objects, and having the parent locally is what lets `git
        // push` see the new commit as the fast-forward it is.
        if let Some(parent) = &push.parent {
            git_remote::fetch_tip_from_remote_url(&scratch_repo, url, token, &push.ref_name, ctx.mirror_pack_memory)
                .await?;
            if !has_commit(&scratch_repo, &to_hex(parent)).await? {
                bail!(
                    "{}: the public branch moved while this run was building on {}; nothing was pushed",
                    push.ref_name,
                    to_hex(parent)
                );
            }
        }
        refspecs.push(format!("{}:{}", to_hex(&push.commit), push.ref_name));
    }
    allow_push(ctx, resolved, mirror, etag).await?;
    git_remote::push_atomic_to_remote_url(&scratch_repo, url, token, &refspecs, ctx.mirror_pack_memory).await?;
    run.outcome = RunOutcome::Published;
    Ok(())
}

/// Each branch as planned; [`settle_ref_outcomes`] corrects it once the
/// run's own outcome is known.
fn ref_run(build: &RefBuild) -> RefRun {
    let (outcome, head) = match (&build.error, build.snapshot) {
        (Some(RefError::Foreign { .. }), _) => (RunOutcome::Diverged, None),
        (Some(RefError::Other(_)), _) => (RunOutcome::Failed, None),
        (None, _) if !build.gates_passed() => (RunOutcome::Blocked, None),
        (None, Some(Snapshot::Unchanged { commit, tree })) => (RunOutcome::Unchanged, Some((commit, tree))),
        (None, Some(Snapshot::New { commit, tree, .. })) => (RunOutcome::Published, Some((commit, tree))),
        // Gates passed and still no snapshot: only a missing publisher does
        // that, and its gate doesn't pass. A failure, not a panic, if a
        // later change ever makes it reachable.
        (None, None) => (RunOutcome::Failed, None),
    };
    RefRun {
        ref_name: build.ref_name.clone(),
        private_head: to_hex(&build.private_head),
        previous_public_head: build.remote_head.clone(),
        public_head: head.map(|(commit, _)| to_hex(&commit)),
        public_tree: head.map(|(_, tree)| to_hex(&tree)),
        published_files: build.published_files,
        excluded_entries: build.excluded_entries,
        gates: build.gates.iter().cloned().map(GateRecord::from).collect(),
        outcome,
        error: build.error.as_ref().map(|e| stored_error(&e.to_string())),
    }
}

/// A branch planned as published was pushed only if the run was.
fn settle_ref_outcomes(run: &mut PublishRun) {
    if run.outcome == RunOutcome::Published {
        return;
    }
    for r in &mut run.refs {
        if r.outcome == RunOutcome::Published {
            r.outcome = RunOutcome::Failed;
            r.public_head = None;
            r.public_tree = None;
        }
    }
}

pub(super) fn failed_gates(gates: &[GateReport]) -> String {
    gates
        .iter()
        .filter(|g| !g.passed())
        .map(|g| format!("{:?}", g.gate))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The host gate's refusal, `None` if it passed.
fn host_summary(host: &GateReport) -> Option<String> {
    if host.passed() {
        return None;
    }
    let errors: Vec<&str> = host
        .findings
        .iter()
        .filter_map(|f| match f {
            Finding::HostNotAllowed { error } => Some(error.as_str()),
            _ => None,
        })
        .collect();
    Some(errors.join("; "))
}

async fn has_commit(repo: &Path, sha: &str) -> Result<bool> {
    let mut cmd = tokio::process::Command::from(gitquarry_config::child_command("git"));
    crate::git_remote::isolate(cmd.as_std_mut())?;
    let status = cmd
        .env("GIT_DIR", repo)
        .args(["cat-file", "-e", "--end-of-options"])
        .arg(format!("{sha}^{{commit}}"))
        .kill_on_drop(true)
        .status()
        .await
        .context("couldn't run git cat-file")?;
    Ok(status.success())
}

/// Stores the run and what it means for the mirror's state. Only a ref the
/// public side now holds at a commit of this mirror moves `heads`, so a
/// failed run can never make the next one build on something it didn't
/// push; and only a run that ended with the public side up to date moves
/// the epoch and fingerprint the next run is checked against.
async fn record(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &PublishMirror,
    run: &PublishRun,
    fingerprint: Option<Fingerprint>,
) -> Result<()> {
    let now = unix_secs();
    // An edit meanwhile dropped the status of the remote this run was at.
    let moved = matches!(
        super::get_latest(ctx, &resolved.uid, &mirror.id).await,
        Ok(Some((stored, _etag))) if stored.remote_url != mirror.remote_url
    );
    log::update(ctx, &resolved.uid, &mirror.id, |log| {
        if let Some(fingerprint) = &fingerprint
            && matches!(run.outcome, RunOutcome::Published | RunOutcome::Unchanged)
        {
            // The epoch leaving the public side starts its GC grace now,
            // whatever its bump recorded: until this run it was protected
            // as the published one, so rollback time is counted from here.
            if let Some(old) = published_epoch(log)
                && Some(old) != run.epoch
            {
                log.abandoned.insert(old, now);
            }
            if let Some(epoch) = run.epoch {
                log.abandoned.remove(&epoch);
            }
            log.epoch = run.epoch;
            log.fingerprint = Some(fingerprint.clone());
        }
        for r in &run.refs {
            let status = match r.outcome {
                RunOutcome::Published | RunOutcome::Unchanged => RefSyncStatus::InSync,
                RunOutcome::Diverged => RefSyncStatus::Diverged,
                RunOutcome::Blocked | RunOutcome::Failed => {
                    RefSyncStatus::Error(r.error.clone().or_else(|| run.error.clone()).unwrap_or_default())
                }
            };
            if !moved {
                log.ref_status.insert(r.ref_name.clone(), status);
            }
            if let (RunOutcome::Published | RunOutcome::Unchanged, Some(commit), Some(tree)) =
                (r.outcome, &r.public_head, &r.public_tree)
            {
                log.heads.insert(
                    r.ref_name.clone(),
                    PublicHead {
                        commit: commit.clone(),
                        tree: tree.clone(),
                        private: Some(r.private_head.clone()),
                    },
                );
                log.pending.remove(&r.ref_name);
            }
        }
        if !moved {
            log.last_error = run.error.clone();
        }
        log.push_run(run.clone());
    })
    .await
}
