//! The ref sweep of one mirror and what it writes.

use super::deletions::{forget_refs_missing_here, is_first_deleting_run, purge_expired};
use super::plan::{RefAction, RefClass, check_inbound, plan_ref_sync};
use super::prefetch::{MAX_FETCH_REFS_PER_SWEEP, needs_remote_objects, prefetch_remote_objects};
use super::report::{SyncReport, record_error, record_outcome};
use super::{SyncTrigger, redacted};
use crate::access::{self, RefStatusReason, RefSyncStatus};
use crate::archived::MirrorWrites;
use crate::pulled_refs::{Persisted, PulledRef, persist_pulled_refs};
use crate::ref_state::{CutSafe, RefChanges};
use crate::unsaved::take_back_unsaved_refs;
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_wire::without_contents;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tracing::{debug, warn};

/// Logged, not propagated: the refs themselves did sync. Losing the
/// bookkeeping only has the next run compare and record them again. What the
/// record had no room for goes to [`SyncReport::unrecorded`].
async fn write_ref_state(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    changes: &RefChanges,
    report: &mut SyncReport,
) {
    match changes.write(ctx, &resolved.uid, &mirror.id).await {
        Ok(unrecorded) => report.unrecorded.extend(unrecorded),
        Err(e) => {
            warn!(repo = %resolved.uid, mirror = %mirror.id, error = %without_contents(&e), "couldn't record the refs' state");
        }
    }
}

/// Writes the refs the loop decided to pull, then brings the served mirror in
/// line. The manifest goes first: a ref moved here and not there would look
/// in sync to the next run, which would then record it and never write it.
/// Returns each ref with the sha it holds now, or why it wasn't pulled.
async fn apply_pulls(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    bare_repo: &Path,
    pulls: &[PulledRef],
    default_branch: Option<&str>,
    moved_tags: &BTreeSet<String>,
) -> Vec<(String, Result<String>)> {
    if pulls.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::with_capacity(pulls.len());
    let outcomes = persist_pulled_refs(ctx, resolved, mirror, bare_repo, pulls, default_branch).await;
    for (pull, outcome) in pulls.iter().zip(outcomes) {
        let PulledRef {
            ref_name,
            sha,
            expected,
            ..
        } = pull;
        if let Ok(persisted) = outcome {
            // Logged: the manifest is what every reader goes by, and the next
            // `open_mirror` applies it.
            if let Err(e) = gitquarry_core::git::update_ref(bare_repo, ref_name, sha).await {
                warn!(repo = %resolved.uid, ref_name, error = %without_contents(&e), "pulled into the manifest, not yet into the bare repo");
            }
            if persisted == Persisted::Written
                && moved_tags.contains(ref_name)
                && let Some(old) = expected
            {
                audit_ref_move(ctx, resolved, mirror, "local", ref_name, old, sha).await;
            }
        }
        let outcome = outcome.map(|_| sha.clone()).map_err(anyhow::Error::msg);
        results.push((ref_name.clone(), outcome));
    }
    results
}

/// Syncs every ref of one mirror against its `last_synced` memory and the
/// external side's own current state — push/pull/fast-forward per
/// [`plan_ref_sync`], never forcing a genuine divergence. One ref failing (a
/// bad credential, a rejected non-fast-forward on the remote side, a git
/// error mid-fetch, ...) only marks that ref [`RefSyncStatus::Error`] and
/// moves on — never aborts the rest of this mirror's refs, same
/// log-and-continue discipline [`sync_repo_mirrors`](super::sync_repo_mirrors) applies one level up
/// for mirrors themselves.
///
/// On an archived repo it only purges what expired and reports
/// [`SyncReport::archived`]; on a deleted one it does nothing and reports
/// [`SyncReport::repo_deleted`]. One that becomes either meanwhile ends the
/// sweep there, before its next write to the remote, and so does a change to the
/// mirror as stored ([`SyncReport::mirror_changed`]): `mirror` has to be it.
///
/// Moving a tag (`move_tags`), propagating a deletion (`deletions`) and
/// resolving a divergence by the mirror's conflict level (`on_diverge`) are
/// the steps that `trigger` can forbid: under [`SyncTrigger::PreServe`] a
/// moved tag is reported, never moved, a deletion is left alone and a
/// diverged ref is only reported. The release phase still to come (#266)
/// branches on it the same way.
///
/// A mirror whose `deletions_ready` is still `false` propagates no deletion,
/// and forgets the refs missing here ([`forget_refs_missing_here`]). The
/// caller sets it once the run is over ([`allow_deletions_from_now_on`](super::deletions::allow_deletions_from_now_on)).
///
/// Under [`SyncTrigger::Sweep`] and [`SyncTrigger::Manual`] a diverged branch
/// or tag whose class level isn't `Manual` is forced after the ref loop,
/// through `crate::force`'s checks, record, lease and audit (see
/// `crate::conflict`), with the repo's own lock released first. The caller
/// holds the repo's sweep lock and read `mirror` under it, as
/// [`sync_repo_mirrors`](super::sync_repo_mirrors) and [`sync_one_mirror_now`](super::sync_one_mirror_now) do: another mirror's sync
/// may correct this one's `last_synced`.
pub async fn sync_mirror_once(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    trigger: SyncTrigger,
) -> Result<SyncReport> {
    debug!(repo = %resolved.uid, mirror = %mirror.id, ?trigger, "mirror ref sync");
    let mut report = SyncReport::default();
    let writes = MirrorWrites { ctx, resolved, mirror };
    if let Err(refused) = writes.allowed().await {
        if !report.wait_for(&refused) {
            return Err(refused.into());
        }
        // A deleted repo is left whole for its restore.
        if report.archived && trigger.may_change_history_or_delete() {
            purge_expired(ctx, resolved, &mirror.id).await;
        }
        return Ok(report);
    }
    // The sync edge of the instance's host allowlist. `domain::create`/
    // `update` already refuse a host that isn't listed, but this is what
    // makes an admin *narrowing* the list bite: a mirror stored while its
    // host was allowed stops syncing here rather than carrying on because
    // it slipped in before the policy changed.
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.latest_backend().as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(&mirror.remote_url, &crate::validate::effective_allowed_hosts(&settings))?;
    // The plain stored URL: the token rides in `git`'s environment instead
    // of its argv or this string — see `git_remote::TOKEN_ENV`.
    let url = mirror.remote_url.clone();
    let token = mirror.token.expose().to_string();
    // Before `open_mirror`, deliberately: this is the one round trip that
    // needs no local repo at all, and it's the one most likely to be slow
    // (an unreachable or throttling forge). Taking the repo's lock first
    // would make every clone and push of this repo wait behind it.
    let mut remote_refs = crate::git_remote::ls_remote_refs(&url, &token).await?;
    let first_deleting_run = is_first_deleting_run(mirror, trigger);
    let default_branch = default_branch_to_pull(resolved, mirror, &remote_refs).await?;
    let prefetch = prefetch_remote_objects(
        ctx,
        resolved,
        mirror,
        &remote_refs,
        default_branch.as_deref(),
        first_deleting_run,
    )
    .await?;

    let (local_mirror, synced_to) = ctx.open_mirror_with_manifest(resolved).await?;
    let bare_repo = &local_mirror.path;
    let fetch_error = prefetch.adopt_into(bare_repo).await;
    let unsaved = take_back_unsaved_refs(ctx, resolved, mirror, bare_repo, &synced_to, &remote_refs).await?;
    let mirror = unsaved.corrected.as_ref().unwrap_or(mirror);
    let mut local_refs = crate::git_remote::list_refs_with_sha(bare_repo).await?;
    // This repo has these refs, but not where the plan looks for them: one that
    // is missing there would be taken for deleted here, and deleted on the
    // forge, or for new on the forge, and overwritten here.
    let mut refused = gitquarry_core::mirror::refused_refs(bare_repo).await?;
    let without_missing = match first_deleting_run {
        true => Some(forget_refs_missing_here(ctx, resolved, mirror, &local_refs, &refused).await?),
        false => None,
    };
    let mirror = without_missing.as_ref().unwrap_or(mirror);
    refused.retain(|r| crate::deletion::in_scope(mirror, &r.name));
    for r in &refused {
        local_refs.remove(&r.name);
        remote_refs.remove(&r.name);
    }
    let missing = gitquarry_core::git::missing_objects(
        bare_repo,
        remote_refs.iter().filter_map(|(name, sha)| {
            needs_remote_objects(
                local_refs.get(name).map(String::as_str),
                Some(sha),
                mirror.last_synced.get(name).map(String::as_str),
                mirror.direction,
            )
            .then_some(sha.as_str())
        }),
    )
    .await?;
    // A pulled ref lands in S3 without ever passing through
    // `git receive-pack`, so the repo's own push policy (protected refs,
    // required signatures, blob ceiling, owner quota) has to be applied
    // here or not at all. Loaded once per sweep, and only for a mirror
    // that can actually pull: a push-only one never writes anything local.
    // Kept as a `Result`, not `?`-ed: a config or manifest read failing is
    // a reason to refuse *pulls* (they're what needs the policy), never a
    // reason to abandon this mirror's pushes along with them.
    let gate = match mirror.direction.allows_pull() {
        true => Some(
            gitquarry_core::mirror::policy::InboundGate::load(ctx, resolved)
                .await
                .map_err(|e| without_contents(&e)),
        ),
        false => None,
    };
    // `Some` (the repo's protected tags, which are never moved) only when
    // this run may move a tag at all. A config read failing moves no tag:
    // each is reported as moved instead, the side that overwrites nothing.
    let protected_tags = match mirror.move_tags && trigger.may_change_history_or_delete() {
        true => match resolved.remote.get_repo_config_uncached().await {
            Ok(config) => Some(config.protected_tags),
            Err(e) => {
                let error = without_contents(&e);
                warn!(repo = %resolved.uid, mirror = %mirror.id, %error, "couldn't read protected tags, moving no tag");
                None
            }
        },
        false => None,
    };
    // `last_synced` too, so a ref gone from both sides still gets a pass
    // and its stale entry is dropped instead of lingering forever. A ref
    // outside `branch_patterns`/`tag_patterns` is dropped before that: its
    // entries, if any, stay exactly as they are.
    let ref_names: BTreeSet<String> = local_refs
        .keys()
        .chain(remote_refs.keys())
        .chain(mirror.last_synced.keys())
        .filter(|name| crate::deletion::in_scope(mirror, name))
        .cloned()
        .collect();

    // Deletions first, so the loop below sees which refs they settled. `Off`
    // skips the phase altogether: no extra read, no reason, exactly the
    // behaviour from before deletions could be propagated.
    let mut changes = CutSafe::new(ctx, resolved, mirror);
    let mut deletion_reasons = BTreeMap::new();
    let mut settled = BTreeSet::new();
    for r in refused {
        let error = format!(
            "not synced: git refuses to write this ref at {}, which this repo has",
            r.sha
        );
        record_error(&mut changes, &r.name, error, &mut report);
        settled.insert(r.name);
    }
    if trigger.may_change_history_or_delete() && mirror.deletions != access::RefDeletionMode::Off && !first_deleting_run
    {
        match crate::deletion::run_deletions(ctx, resolved, mirror, bare_repo, &local_refs, &remote_refs).await {
            Ok(run) => {
                for (ref_name, error) in run.failed {
                    record_error(&mut changes, &ref_name, error, &mut report);
                    settled.insert(ref_name);
                }
                settled.extend(run.applied.iter().cloned());
                report.deletions_applied = run.applied;
                report.deletions_pending = run.pending;
                report.deletions_blocked = run.blocked;
                report.deletions_notice = run.notice;
                if let Some(refused) = run.refused {
                    report.wait_for(&refused);
                }
                deletion_reasons = run.reasons;
            }
            Err(e) => {
                let error = redacted(&e, mirror);
                warn!(repo = %resolved.uid, mirror = %mirror.id, %error, "deletion phase failed, nothing deleted");
                report.deletions_blocked = Some(format!("deletions not applied this run: {error}"));
            }
        }
    }

    // Settled after the loop, once the repo's lock is released: a force
    // opens its own workspace over the served mirror and takes that lock
    // shared.
    let mut to_resolve = Vec::new();
    // Written together after the loop, see `pulled_refs`.
    let mut pulls = Vec::new();
    let mut moved_tags = BTreeSet::new();
    for ref_name in ref_names {
        if report.waits() {
            break;
        }
        if settled.contains(&ref_name) {
            continue;
        }
        let local_sha = local_refs.get(&ref_name).map(String::as_str);
        let remote_sha = remote_refs.get(&ref_name).map(String::as_str);
        let last_synced = mirror.last_synced.get(&ref_name).map(String::as_str);

        if local_sha.is_none() && remote_sha.is_none() {
            changes.forget(&ref_name);
            continue;
        }

        // Every ref whose objects the plan needs was fetched before the
        // repo's lock was taken (`prefetch_remote_objects`); one still
        // missing here was left out of that fetch or lost with it.
        let tag = ref_name.starts_with("refs/tags/");
        if needs_remote_objects(local_sha, remote_sha, last_synced, mirror.direction)
            && remote_sha.is_some_and(|sha| missing.contains(sha))
        {
            if !mirror.direction.allows_pull() {
                // Nothing is fetched for a mirror that can't pull. A remote
                // sha this repo doesn't hold can't be an ancestor of the
                // local one, so no push of it would fast-forward. Not a
                // conflict candidate: without the remote's objects, a remote
                // that is merely ahead can't be told from a divergence, and
                // forcing the first would throw its commits away.
                let reason = tag.then_some(RefStatusReason::TagMoved);
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.diverged.push(ref_name.clone());
                continue;
            }
            if prefetch.deferred.contains(&ref_name) {
                // No status: the refs past the cap are the ones a remote with
                // thousands of new refs makes plentiful, and their messages
                // would crowd synced refs out of the mirror's record. The next
                // run fetches them.
                report.errors.push((
                    ref_name.clone(),
                    format!("deferred to the next run: more than {MAX_FETCH_REFS_PER_SWEEP} refs needed objects"),
                ));
                continue;
            }
            let error = fetch_error
                .as_deref()
                .unwrap_or("the remote's objects for this ref weren't fetched")
                .to_string();
            record_error(&mut changes, &ref_name, error, &mut report);
            continue;
        }

        if unsaved.left.contains(&ref_name) {
            // Only a pull could settle it, and it would drop the commits only
            // the served mirror has.
            if mirror.direction.allows_pull() && remote_sha.is_some_and(|sha| local_sha != Some(sha)) {
                let reason = tag.then_some(RefStatusReason::TagMoved);
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.diverged.push(ref_name);
            }
            continue;
        }

        let class = match ref_name.strip_prefix("refs/tags/") {
            Some(tag) => RefClass::Tag {
                may_move: protected_tags
                    .as_ref()
                    .is_some_and(|protected| !protected.contains(tag)),
            },
            None => RefClass::Branch,
        };
        let action = match plan_ref_sync(bare_repo, local_sha, remote_sha, last_synced, mirror.direction, class).await {
            Ok(action) => action,
            Err(e) => {
                record_error(&mut changes, &ref_name, e.to_string(), &mut report);
                continue;
            }
        };

        if let Some(RefAction::Push(_) | RefAction::MoveRemote { .. }) = &action
            && let Err(refused) = writes.allowed().await
        {
            if !report.wait_for(&refused) {
                record_error(&mut changes, &ref_name, refused.to_string(), &mut report);
            }
            continue;
        }

        let outcome = match action {
            // Back at what was last synced after a divergence or an error:
            // there is nothing to move, but a status left standing would hold
            // the tag's release back for good.
            None if let Some(sha) = local_sha
                && remote_sha == Some(sha)
                && mirror
                    .ref_status
                    .get(&ref_name)
                    .is_some_and(|s| *s != RefSyncStatus::InSync) =>
            {
                Ok(sha.to_string())
            }
            None => continue,
            Some(RefAction::Record(sha)) => Ok(sha),
            Some(RefAction::Push(sha)) => crate::git_remote::push_to_remote_url(
                bare_repo,
                &url,
                &token,
                &[format!("{ref_name}:{ref_name}")],
                ctx.mirror_pack_memory,
            )
            .await
            .inspect(|()| report.pushed += 1)
            .map(|()| sha),
            Some(RefAction::Pull(sha)) => {
                let allowed = async {
                    check_inbound(gate.as_ref(), ctx, bare_repo, &ref_name, local_sha, &sha).await?;
                    crate::git_remote::check_ref_update(bare_repo, &ref_name, &sha).await
                }
                .await;
                match allowed {
                    Ok(()) => {
                        pulls.push(PulledRef {
                            ref_name,
                            sha,
                            expected: local_sha.map(str::to_string),
                            unless_head: false,
                        });
                        continue;
                    }
                    Err(e) => Err(e),
                }
            }
            Some(RefAction::MoveRemote { lease, to }) => {
                let pushed = crate::git_remote::push_atomic_with_leases(
                    bare_repo,
                    &url,
                    &token,
                    &[(ref_name.clone(), lease.clone())],
                    &[format!("{ref_name}:{ref_name}")],
                    ctx.mirror_pack_memory,
                )
                .await;
                if pushed.is_ok() {
                    report.pushed += 1;
                    audit_ref_move(ctx, resolved, mirror, "remote", &ref_name, &lease, &to).await;
                }
                pushed.map(|()| to)
            }
            Some(RefAction::MoveLocal { lease, to }) => {
                match check_inbound(gate.as_ref(), ctx, bare_repo, &ref_name, local_sha, &to).await {
                    Ok(()) => {
                        moved_tags.insert(ref_name.clone());
                        pulls.push(PulledRef {
                            ref_name,
                            sha: to,
                            expected: Some(lease),
                            unless_head: false,
                        });
                        continue;
                    }
                    Err(e) => Err(e),
                }
            }
            // Both get `RefSyncStatus::Diverged`: the two sides disagree
            // and this sweep refuses to force either one. Giving a deletion
            // its own stored variant would mean migrating an enum for no
            // behavioural difference — the *report* is where they part
            // ways, since only one of them is a failure.
            // Forcing one side is `crate::force`'s: a user's (#296), or the
            // mirror's conflict level (#298) through the same path, never
            // under `SyncTrigger::PreServe`.
            Some(RefAction::Diverged(reason)) => {
                if trigger.may_change_history_or_delete()
                    && let (Some(local), Some(remote)) = (local_sha, remote_sha)
                    && let Some(candidate) = crate::conflict::candidate(
                        &resolved.uid,
                        bare_repo,
                        mirror,
                        &ref_name,
                        (local, remote),
                        last_synced,
                        reason,
                    )
                    .await
                {
                    to_resolve.push(candidate);
                    continue;
                }
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.diverged.push(ref_name.clone());
                continue;
            }
            Some(RefAction::DeletedOneSide) => {
                // A pre-serve run doesn't plan deletions, so it keeps the
                // reason the last run that did plan them wrote.
                let reason = match (mirror.deletions, trigger.may_change_history_or_delete()) {
                    (access::RefDeletionMode::Off, _) => None,
                    (_, true) => deletion_reasons.get(&ref_name).copied(),
                    (_, false) => mirror.ref_status_reasons.get(&ref_name).copied(),
                };
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.deleted.push(ref_name.clone());
                continue;
            }
        };

        record_outcome(&mut changes, &ref_name, outcome, &mut report);
    }
    // A pull is a write too, and the patterns that chose it may be others by now.
    if !report.waits()
        && !pulls.is_empty()
        && let Err(refused) = writes.allowed().await
        && !report.wait_for(&refused)
    {
        for pull in pulls.drain(..) {
            record_error(&mut changes, &pull.ref_name, refused.to_string(), &mut report);
        }
    }
    if report.waits() {
        // Neither would be written: an archived or deleted repo takes no change from a
        // mirror, and is overwritten on neither side.
        pulls.clear();
        to_resolve.clear();
    }
    changes.pulling(&pulls);
    let pulled = apply_pulls(
        ctx,
        resolved,
        mirror,
        bare_repo,
        &pulls,
        default_branch.as_deref(),
        &moved_tags,
    )
    .await;
    for (ref_name, outcome) in pulled {
        report.pulled += usize::from(outcome.is_ok());
        record_outcome(&mut changes, &ref_name, outcome, &mut report);
    }
    // Before the conflicts: a force records its own ref.
    write_ref_state(ctx, resolved, mirror, &changes, &mut report).await;
    changes.settled();
    // The quarantine sits inside the served mirror: removed while its lock
    // is still held.
    drop(prefetch);
    drop(local_mirror);
    if !to_resolve.is_empty() {
        resolve_conflicts(ctx, resolved, mirror, to_resolve, &mut report).await;
    }
    // Not under `PreServe`, which has a latency bound.
    if trigger.may_change_history_or_delete() {
        purge_expired(ctx, resolved, &mirror.id).await;
    }
    Ok(report)
}

/// The remote's default branch when this run is the one to choose the repo's
/// `HEAD`, which later ones leave alone. `None` otherwise, without asking, and
/// when the remote names no branch this mirror takes: the first branch pulled
/// is the default then.
///
/// # Errors
///
/// The manifest can't be read, or the remote doesn't answer: a `HEAD` chosen
/// without it would stay wrong, while the next run can ask again.
async fn default_branch_to_pull(
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    remote_refs: &std::collections::HashMap<String, String>,
) -> Result<Option<String>> {
    let pulls_a_branch = mirror.direction.allows_pull()
        && remote_refs
            .keys()
            .any(|name| name.starts_with("refs/heads/") && crate::deletion::in_scope(mirror, name));
    if !pulls_a_branch || !crate::pulled_refs::lacks_head(&resolved.remote.get_manifest().await?.0) {
        return Ok(None);
    }
    let default_branch = crate::git_remote::remote_default_branch(&mirror.remote_url, mirror.token.expose()).await?;
    Ok(default_branch.filter(|name| remote_refs.contains_key(name) && crate::deletion::in_scope(mirror, name)))
}

/// Applies the conflict levels' candidates and records each ref's outcome:
/// a resolved ref was already recorded `InSync` by the force; the others
/// stay `Diverged`, or `Error` when the force failed.
async fn resolve_conflicts(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    candidates: Vec<crate::conflict::Candidate>,
    report: &mut SyncReport,
) {
    use crate::conflict::Settled;
    let mut changes = RefChanges::default();
    for (candidate, settled) in crate::conflict::resolve(ctx, resolved, mirror, candidates).await {
        let ref_name = candidate.ref_name;
        match settled {
            Settled::Resolved => report.resolved.push(ref_name),
            Settled::Left(reason) => {
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.diverged.push(ref_name);
            }
            Settled::Capped(reason) => {
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.resolutions_capped.push(ref_name.clone());
                report.diverged.push(ref_name);
            }
            Settled::Failed(error) => {
                record_error(&mut changes, &ref_name, error, report);
            }
        }
    }
    write_ref_state(ctx, resolved, mirror, &changes, report).await;
}

/// Action of the audit entry for a tag a sync moved to follow the other side.
pub const AUDIT_REF_MOVED: &str = "mirror.ref.move";

/// Audits a tag move the sweep applied on `side` (the side that was moved).
/// Best-effort like every audit write; the detail carries ids, the ref and
/// shas only, never the mirror's URL or token.
async fn audit_ref_move(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    side: &str,
    ref_name: &str,
    old: &str,
    new: &str,
) {
    let repo = match resolved.remote.get_repo_config().await {
        Ok((config, _etag)) if !config.full_name.is_empty() => config.full_name,
        _ => resolved.uid.to_string(),
    };
    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &format!("mirror:{}", mirror.id),
        AUDIT_REF_MOVED,
        &repo,
        Some(format!("{}: {side} {ref_name} {old} -> {new}", mirror.id)),
    )
    .await;
}

/// Refuses a mirror whose two sides can't exchange objects at all, before
/// any fetch or push. git refuses those itself ("the receiving end does not
/// support this repository's hash algorithm", "mismatched algorithms"), but
/// only after a round trip per ref and with a message that names neither
/// side; caught here, every sweep costs the one `ls-remote` a healthy
/// mirror costs too, and `last_error` says what to fix.
///
/// The target's format is read off the ids it advertises. One with no refs
/// shows none, and is taken for SHA-1: no forge in
/// [`access::ExternalMirrorProvider`] creates SHA-256 repositories by
/// default, and a target created as SHA-256 proves it after a first push by
/// hand.
pub(super) fn check_object_formats(
    local: gitquarry_core::git::ObjectFormat,
    remote_refs: &std::collections::HashMap<String, String>,
    provider: access::ExternalMirrorProvider,
) -> Result<()> {
    use gitquarry_core::git::ObjectFormat;
    let remote = remote_refs.values().find_map(|oid| ObjectFormat::of_oid(oid));
    let provider = match provider {
        access::ExternalMirrorProvider::GitHub => "GitHub",
        access::ExternalMirrorProvider::GitLab => "GitLab",
        access::ExternalMirrorProvider::Codeberg => "Codeberg",
        access::ExternalMirrorProvider::Other => "the target forge",
    };
    match (local, remote) {
        (ObjectFormat::Sha256, None | Some(ObjectFormat::Sha1)) => bail!(
            "this repo uses sha256 object format and {provider} only accepts sha1: \
             nothing is pushed or pulled until the target is a sha256 repository \
             or this repo is rebuilt as sha1 (see docs/object-format.md)"
        ),
        (ObjectFormat::Sha1, Some(ObjectFormat::Sha256)) => bail!(
            "this repo uses sha1 object format and the target repository on {provider} is sha256: \
             nothing is pushed or pulled until both use the same format"
        ),
        (ObjectFormat::Sha1, None | Some(ObjectFormat::Sha1)) | (ObjectFormat::Sha256, Some(ObjectFormat::Sha256)) => {
            Ok(())
        }
    }
}
