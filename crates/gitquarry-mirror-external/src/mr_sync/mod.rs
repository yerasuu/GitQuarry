//! Track B of `docs/external-mirror-concept.md`: bidirectional merge-request
//! sync against a linked [`crate::access::ExternalMirror`] with
//! `sync_merge_requests` on. Called from [`crate::engine::sync_repo_mirrors`]
//! right after that mirror's own ref sync — MR discovery assumes Track A
//! already pulled the head/base branches locally, so an MR's branches
//! always exist by the time this runs.
//!
//! [`ExternalMirror::direction`] governs this track exactly as it governs
//! Track A's refs: a `PullOnly` mirror never creates, patches, merges or
//! comments on the external side, and a `PushOnly` one never imports
//! anything from it.
//!
//! Anti-loop bookkeeping (the riskiest part, per the design doc) lives
//! entirely in [`sync_one_linked_mr`]: outbound comments are filtered by
//! `origin.is_none()` *and* `ExternalPrLink::synced_local_comment_keys` (the
//! second set isn't in the original design — `origin` alone only says
//! "mine to export", it never stops the same export from repeating every
//! tick), inbound comments by `synced_remote_comment_ids`.

use crate::access::{self, ExternalMirror, ExternalMirrorProvider, ExternalPrLink};
use crate::archived::{MirrorWrites, WhileWritable, WritesRefused};
use crate::engine::{SyncTrigger, redacted};
use crate::rate_limit::{self, limited_until};
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::merge_request::{self, NewMergeRequest};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::merge_requests::{self, MrComment, MrStatus};
use gitquarry_forge_clients::{self as forge, ForgeApi, ForgeError, MrPatch, NewRemoteMr, RemoteMr, RemoteMrState};
use std::collections::{BTreeSet, HashMap};
use tracing::{info, warn};

/// What a local comment's body looks like on the external side. A plain
/// thread comment goes out verbatim; a line comment gets its `path:line`
/// prepended, since [`ForgeApi::add_comment`] posts an issue-style comment
/// with nowhere to put a diff position. Prefixing is lossy on the way back
/// (a re-imported copy is a plain comment whose body happens to start with
/// a path) but that round trip can't happen: an imported comment carries
/// `origin`, and `origin.is_some()` is exactly what the export filter
/// skips.
fn export_body(comment: &MrComment) -> String {
    match &comment.anchor {
        Some(anchor) => format!("`{}:{}`\n\n{}", anchor.path, anchor.line, comment.body),
        None => comment.body.clone(),
    }
}

/// How an external forge login is stored as a local MR/comment author:
/// `host/login`. Local usernames can't contain `/`
/// (`auth::access::validate_username`), so an imported author can never
/// equal a local one — otherwise a same-named local user would get author
/// rights over the imported MR and be barred from reviewing it.
fn imported_author(mirror: &ExternalMirror, login: &str) -> String {
    let host = crate::validate::mirror_host(&mirror.remote_url).unwrap_or_else(|| "external".to_string());
    format!("{host}/{login}")
}

/// `Other` is the only provider tag with no real [`ForgeApi`] impl — it's a
/// UI label for "some other git host", not a specific REST API this trait
/// could target, so enabling `sync_merge_requests` on one fails loudly here
/// rather than silently doing nothing.
fn build_forge(mirror: &ExternalMirror) -> Result<Box<dyn ForgeApi>> {
    match mirror.provider {
        ExternalMirrorProvider::GitHub => Ok(Box::new(forge::github::GitHubForge::new(
            &mirror.remote_url,
            mirror.token.expose(),
        )?)),
        ExternalMirrorProvider::GitLab => Ok(Box::new(forge::gitlab::GitLabForge::new(
            &mirror.remote_url,
            mirror.token.expose(),
        )?)),
        ExternalMirrorProvider::Codeberg => Ok(Box::new(forge::codeberg::CodebergForge::new(
            &mirror.remote_url,
            mirror.token.expose(),
        )?)),
        other => bail!("MR sync isn't implemented for provider {other:?}"),
    }
}

/// One MR-sync pass for `mirror`: discovers new MRs in both directions,
/// links them, then syncs every linked MR's fields/merge/comments. Errors
/// on one MR (a forge call failing, a CAS conflict) are logged and never
/// abort the rest — same log-and-continue discipline
/// [`crate::engine::sync_repo_mirrors`] already applies one level up for
/// mirrors themselves. The forge's rate limit does end the pass: every request
/// after it would only be refused, and may make the limit longer. Until it
/// ends, only a [`SyncTrigger::Manual`] pass asks the forge again. The repo being
/// archived or deleted meanwhile, or the mirror changed, ends it too, before the
/// next write to either side.
///
/// # Errors
///
/// [`WritesRefused`], the forge's rate limit, or the list of its MRs or something in the bucket
/// couldn't be read. Before any request, when the instance's host allowlist no
/// longer allows the mirror's host: the sweep runs this even after the ref sync
/// failed on that same check, and the token would otherwise keep going out to it.
pub async fn sync_merge_requests_once(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    trigger: SyncTrigger,
) -> Result<()> {
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.latest_backend().as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(&mirror.remote_url, &crate::validate::effective_allowed_hosts(&settings))?;
    if let Some(until) = rate_limit::standing(mirror, trigger) {
        return Err(postponed(ForgeError::RateLimited { until }.into()));
    }
    let writes = MirrorWrites { ctx, resolved, mirror };
    let forge = WhileWritable {
        writes,
        api: build_forge(mirror)?,
    };
    match sync_merge_requests_once_with(writes, &forge).await {
        Ok(()) => {
            rate_limit::remember(ctx, &resolved.uid, mirror, None).await;
            Ok(())
        }
        Err(e) => match limited_until(&e) {
            Some(until) => {
                rate_limit::remember(ctx, &resolved.uid, mirror, Some(until)).await;
                Err(postponed(e))
            }
            None => Err(e),
        },
    }
}

fn postponed(e: anyhow::Error) -> anyhow::Error {
    e.context("merge request sync postponed")
}

/// Whether nothing else is to be asked of the forge after `e`. Neither is a
/// failure of the merge request it happened to.
fn ends_the_pass(e: &anyhow::Error) -> bool {
    limited_until(e).is_some() || WritesRefused::of(e).is_some()
}

/// Takes `forge` separately from `mirror` so the provider-specific client is
/// built once per pass in [`sync_merge_requests_once`].
async fn sync_merge_requests_once_with(writes: MirrorWrites<'_>, forge: &dyn ForgeApi) -> Result<()> {
    let MirrorWrites { ctx, resolved, mirror } = writes;
    let uid = &resolved.uid;

    let links = access::list_mr_links(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror.remote_key()).await?;
    let cursor = match mirror.mr_discovery_cursor.as_str() {
        "" => links
            .iter()
            .map(|l| l.remote_updated_cursor.as_str())
            .filter(|c| !c.is_empty())
            .reduce(crate::stamp::max)
            .map(str::to_string),
        stored => Some(stored.to_string()),
    };

    let mut linked_by_external: HashMap<u64, u64> = links.iter().map(|l| (l.external_number, l.local_number)).collect();
    // `BTreeSet`, not `HashSet`: the per-MR pass below walks this, and a
    // sync whose order changes run to run is that much harder to read a
    // log of.
    let mut linked_locals: BTreeSet<u64> = links.iter().map(|l| l.local_number).collect();

    let remote_mrs = forge.list_merge_requests(cursor.as_deref()).await?;
    // An MR's head/base have to exist here before a local one can be
    // created for it (`domain::merge_request::create` refuses otherwise) —
    // and for an MR opened from a *fork* on the external side, the head
    // branch lives in that fork and Track A never mirrors it, so it can
    // never exist. Checked up front so those MRs are skipped once with a
    // count, instead of each failing `create` again on every single tick.
    let (manifest, _etag) = resolved.remote.get_manifest().await?;
    let mirrored_branch = |branch: &str| manifest.refs.contains_key(&format!("refs/heads/{branch}"));
    let mut unmirrored_branches = 0usize;
    let mut oldest_failed: Option<&str> = None;
    for remote_mr in &remote_mrs {
        if linked_by_external.contains_key(&remote_mr.number) || !mirror.direction.allows_pull() {
            continue;
        }
        if !mirrored_branch(&remote_mr.source_branch) || !mirrored_branch(&remote_mr.target_branch) {
            unmirrored_branches += 1;
            continue;
        }
        match create_local_mr_from_remote(writes, remote_mr).await {
            Ok(local_number) => {
                linked_by_external.insert(remote_mr.number, local_number);
                linked_locals.insert(local_number);
            }
            // Before the cursor moves, so that the next pass lists the rest again.
            Err(e) if ends_the_pass(&e) => return Err(e),
            Err(e) => {
                warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, external_number = remote_mr.number, error = %redacted(&e, mirror), "couldn't mirror an external MR locally");
                let updated = remote_mr.updated_at.as_str();
                oldest_failed =
                    Some(oldest_failed.map_or(updated, |o| if crate::stamp::later(o, updated) { updated } else { o }));
            }
        }
    }
    if mirror.direction.allows_pull() {
        let newest = remote_mrs
            .iter()
            .map(|m| m.updated_at.as_str())
            .reduce(crate::stamp::max);
        let next = oldest_failed.or(newest.map(|n| cursor.as_deref().map_or(n, |c| crate::stamp::max(c, n))));
        if let Some(next) = next.filter(|n| *n != mirror.mr_discovery_cursor)
            && let Err(e) =
                access::set_mr_discovery_cursor(ctx.backend().as_ref(), &ctx.cipher, uid, mirror, next).await
        {
            warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, error = %redacted(&e, mirror), "couldn't record the MR discovery cursor");
        }
    }

    if unmirrored_branches > 0 {
        info!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, count = unmirrored_branches, "merge requests aren't importable: their branches aren't mirrored here (an MR opened from a fork can't be)");
    }

    let local_mrs = merge_requests::list_merge_requests(&ctx.backend(), &ctx.cipher, uid).await?;
    for mr in &local_mrs {
        if linked_locals.contains(&mr.number) || !mirror.direction.allows_push() {
            continue;
        }
        // Only open MRs between this repo's own branches: a fork MR's head
        // lives in a repo the external side never sees, and a closed or
        // merged one would be opened there as if it were live.
        if mr.status != MrStatus::Open || mr.source_repo != *uid {
            continue;
        }
        if mirror.mr_export_failures.get(&mr.number).copied().unwrap_or(0) >= access::MAX_MR_EXPORT_ATTEMPTS {
            continue;
        }
        match forge
            .create_merge_request(NewRemoteMr {
                title: mr.title.clone(),
                body: mr.description.clone(),
                head: mr.source_branch.clone(),
                base: mr.target_branch.clone(),
            })
            .await
        {
            Ok(created) => {
                let link = ExternalPrLink {
                    local_number: mr.number,
                    external_number: created.number,
                    remote_updated_cursor: created.updated_at,
                    ..Default::default()
                };
                // A `Cas::Conflict` matters as much as an `Err` here and
                // used to be dropped on the floor: with no link stored,
                // the next pass sees this local MR as unlinked and creates
                // a *second* one on the external side.
                match access::put_mr_link(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    uid,
                    &mirror.remote_key(),
                    &link,
                    None,
                )
                .await
                {
                    Ok(Cas::Ok) => {}
                    Ok(Cas::Conflict) => {
                        warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = mr.number, "created an external MR but a link for it already existed, it won't be synced: remove the stale link to recover")
                    }
                    Err(e) => {
                        warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = mr.number, error = %redacted(&e, mirror), "created an external MR but couldn't persist its link")
                    }
                }
                linked_by_external.insert(created.number, mr.number);
                linked_locals.insert(mr.number);
            }
            // Not a failed export: the forge never looked at the MR.
            Err(e) if ends_the_pass(&e) => return Err(e),
            Err(e) => {
                warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = mr.number, error = %redacted(&e, mirror), "couldn't create the MR on the external side");
                if let Err(e) =
                    access::record_mr_export_failure(ctx.backend().as_ref(), &ctx.cipher, uid, mirror, mr.number).await
                {
                    warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = mr.number, error = %redacted(&e, mirror), "couldn't record the failed export of an MR");
                }
            }
        }
    }

    for local_number in linked_locals {
        if let Err(e) = sync_one_linked_mr(writes, forge, local_number).await {
            if ends_the_pass(&e) {
                return Err(e);
            }
            warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = local_number, error = %redacted(&e, mirror), "MR sync failed");
        }
    }
    Ok(())
}

/// Creates the local MR, then immediately mirrors an already-`Closed`
/// remote state (`merge_request::create` has no status param — every new MR
/// starts `Open`). An already-`Merged` remote MR is deliberately left
/// `Open` here instead: `sync_one_linked_mr`'s merge-propagation check right
/// after this returns is unconditional on current status, not gated by the
/// link's cursor the way the closed-state catch-up would be, so it fires on
/// its own very next pass and drives the real `mark_merged_externally` path
/// (with its `merged_at`/`merge_commit_sha` bookkeeping) instead of this
/// function half-doing that job with less information.
async fn create_local_mr_from_remote(writes: MirrorWrites<'_>, remote_mr: &RemoteMr) -> Result<u64> {
    // Once for all of it: cut before the link is stored, the merge request would
    // be imported again.
    writes.allowed().await?;
    let MirrorWrites { ctx, resolved, mirror } = writes;
    let author = imported_author(mirror, &remote_mr.author);
    let mr = merge_request::import(
        ctx,
        resolved,
        NewMergeRequest {
            source_repo: &resolved.uid,
            source_branch: &remote_mr.source_branch,
            target_branch: &remote_mr.target_branch,
            title: &remote_mr.title,
            description: &remote_mr.body,
            author: &author,
        },
        gitquarry_i18n::Locale::DEFAULT,
    )
    .await?;
    // Stored before the close, which an archive meanwhile refuses: without the
    // link the next pass would import this merge request again. A closed one has
    // no cursor until the close lands, so that the next pass takes the forge's
    // state instead of reopening it there with ours.
    let closed = remote_mr.state == RemoteMrState::Closed;
    let link = ExternalPrLink {
        local_number: mr.number,
        external_number: remote_mr.number,
        remote_updated_cursor: match closed {
            true => String::new(),
            false => remote_mr.updated_at.clone(),
        },
        ..Default::default()
    };
    // The `Cas` is checked, not discarded: a conflict means the local MR
    // exists but nothing records which external one it mirrors, and the
    // next pass would import that same external MR all over again. Loud
    // beats silent — the caller logs it and the operator sees one stray
    // local MR instead of a new one every tick.
    if access::put_mr_link(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &resolved.uid,
        &mirror.remote_key(),
        &link,
        None,
    )
    .await?
        == Cas::Conflict
    {
        bail!(
            "local MR #{} was created for external #{} but a link for it already existed",
            mr.number,
            remote_mr.number
        );
    }
    if closed {
        // `Conflict`: someone changed it already; it stays open here as they left it.
        let _ = merge_request::close(ctx, resolved, mr.number, None, gitquarry_i18n::Locale::DEFAULT).await?;
        access::merge_mr_link(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &resolved.uid,
            &mirror.remote_key(),
            mr.number,
            |stored| stored.remote_updated_cursor.clone_from(&remote_mr.updated_at),
        )
        .await?;
    }
    Ok(mr.number)
}

/// Writes one comment's anti-loop bookkeeping through immediately, instead
/// of waiting for the end-of-pass merge. Best-effort: the comment itself
/// already landed either way, and the end-of-pass merge is still there to
/// catch what this couldn't write — this exists to shrink the window where
/// a dropped future costs a duplicate, not to be the only writer.
async fn record_synced_comment(
    ctx: &AppContext,
    uid: &gitquarry_core::storage::uid::Uid,
    mirror: &ExternalMirror,
    local_number: u64,
    local_key: Option<&str>,
    remote_id: u64,
) {
    let outcome = access::merge_mr_link(
        ctx.backend().as_ref(),
        &ctx.cipher,
        uid,
        &mirror.remote_key(),
        local_number,
        |stored| {
            if let Some(key) = local_key {
                stored.synced_local_comment_keys.insert(key.to_string());
            }
            stored.synced_remote_comment_ids.insert(remote_id);
        },
    )
    .await;
    if let Err(e) = outcome {
        warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = local_number, error = %redacted(&e, mirror), "a comment synced but recording it failed, it may be synced twice");
    }
}

/// Syncs one already-linked MR: merge propagation (its own dedicated forge
/// endpoint, never a plain field patch), then — only if neither side just
/// merged this tick — ordinary title/description/open-closed last-write-wins
/// against the link's `remote_updated_cursor`, then comments both ways.
async fn sync_one_linked_mr(writes: MirrorWrites<'_>, forge: &dyn ForgeApi, local_number: u64) -> Result<()> {
    let MirrorWrites { ctx, resolved, mirror } = writes;
    let uid = &resolved.uid;
    let (Some(mut link), _link_etag) = access::get_mr_link(
        ctx.backend().as_ref(),
        &ctx.cipher,
        uid,
        &mirror.remote_key(),
        local_number,
    )
    .await?
    else {
        bail!("missing MR link for local #{local_number}");
    };
    let Some(remote_mr) = forge.get_merge_request(link.external_number).await? else {
        // Deleted upstream — nothing sane to reconcile against; leave the
        // local MR and link exactly as they are rather than guessing.
        return Ok(());
    };
    let (Some(mut local_mr), local_etag) =
        merge_requests::get_merge_request(ctx.backend().as_ref(), &ctx.cipher, uid, local_number).await?
    else {
        bail!("missing local MR #{local_number}");
    };

    let allows_push = mirror.direction.allows_push();
    let allows_pull = mirror.direction.allows_pull();
    if allows_pull && remote_mr.state == RemoteMrState::Merged && local_mr.status != MrStatus::Merged {
        if let Some(sha) = remote_mr.merge_commit_sha.as_deref() {
            gitquarry_core::validate::validate_sha(sha)?;
            let merged_by = remote_mr
                .merged_by
                .as_deref()
                .map(|login| imported_author(mirror, login));
            writes.allowed().await?;
            merge_request::mark_merged_externally(ctx, resolved, local_number, sha, merged_by.as_deref()).await?;
        }
    } else if allows_push && local_mr.status == MrStatus::Merged && remote_mr.state != RemoteMrState::Merged {
        // Best-effort: the local merge already succeeded and is the source
        // of truth regardless of whether the external side accepts it (same
        // tolerance `domain::merge_request::merge`'s own CAS-conflict warning
        // already applies to its metadata write).
        if let Err(e) = forge.accept_merge_request(link.external_number).await {
            if ends_the_pass(&e) {
                return Err(e);
            }
            warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = local_number, error = %redacted(&e, mirror), "couldn't propagate the merge externally");
        }
    } else {
        // Parsed instants, not raw strings: the two sides don't agree on
        // sub-second precision or on how UTC is spelled (see
        // [`crate::stamp`]).
        let remote_is_newer = crate::stamp::later(&remote_mr.updated_at, &link.remote_updated_cursor);
        let local_is_newer = crate::stamp::later(&local_mr.updated_at, &link.remote_updated_cursor);
        if remote_is_newer && allows_pull {
            local_mr.title = remote_mr.title.clone();
            local_mr.description = remote_mr.body.clone();
            match remote_mr.state {
                RemoteMrState::Closed => local_mr.status = MrStatus::Closed,
                RemoteMrState::Open => local_mr.status = MrStatus::Open,
                RemoteMrState::Merged => {}
            }
            local_mr.updated_at = remote_mr.updated_at.clone();
            writes.allowed().await?;
            if merge_requests::put_merge_request(
                ctx.backend().as_ref(),
                &ctx.cipher,
                uid,
                &local_mr,
                local_etag.as_deref(),
            )
            .await?
                == Cas::Conflict
            {
                warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = local_number, "MR field sync hit a concurrent local edit, retrying next tick");
            }
        } else if local_is_newer && allows_push {
            let state = match (local_mr.status, remote_mr.state) {
                (MrStatus::Closed, RemoteMrState::Open) => Some(RemoteMrState::Closed),
                (MrStatus::Open, RemoteMrState::Closed) => Some(RemoteMrState::Open),
                _ => None,
            };
            if let Err(e) = forge
                .update_merge_request(
                    link.external_number,
                    MrPatch {
                        title: Some(local_mr.title.clone()),
                        body: Some(local_mr.description.clone()),
                        state,
                    },
                )
                .await
            {
                if ends_the_pass(&e) {
                    return Err(e);
                }
                warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = local_number, error = %redacted(&e, mirror), "couldn't push MR field edits");
            }
        }
    }
    link.remote_updated_cursor = crate::stamp::max(&link.remote_updated_cursor, &remote_mr.updated_at).to_string();

    // Outbound: local comments never yet exported, and never something
    // imported from this same mirror in the first place. A line comment
    // goes out with its position spelled into the body (see
    // [`export_body`]) — [`ForgeApi::add_comment`] posts issue-style
    // comments, which carry no diff position of their own.
    let local_comments = match allows_push {
        true => merge_requests::list_mr_comments_with_keys(&ctx.backend(), &ctx.cipher, uid, local_number).await?,
        false => Vec::new(),
    };
    // Returned only at the end, so that what this pass did sync is on the link.
    let mut ended = None;
    for (key, comment) in &local_comments {
        if comment.origin.is_some() || link.synced_local_comment_keys.contains(key) {
            continue;
        }
        match forge.add_comment(link.external_number, &export_body(comment)).await {
            Ok(remote_comment) => {
                link.synced_local_comment_keys.insert(key.clone());
                link.synced_remote_comment_ids.insert(remote_comment.id);
                // Persisted here, not only in the merge at the end of this
                // function: the comment is already on the external forge,
                // and this future can be dropped at any await — the
                // pre-serve sync runs it under a 5s timeout, and a forge
                // call is exactly what that timeout tends to land on.
                // Losing the key would mean posting this same comment
                // again on the next tick.
                record_synced_comment(ctx, uid, mirror, local_number, Some(key), remote_comment.id).await;
            }
            Err(e) if ends_the_pass(&e) => {
                ended = Some(e);
                break;
            }
            Err(e) => {
                warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = local_number, error = %redacted(&e, mirror), "couldn't export an MR comment")
            }
        }
    }

    // Inbound: remote comments never yet imported (including ones this
    // same pass just exported — pre-seeded into `synced_remote_comment_ids`
    // above, so they never round-trip back in as if new).
    let remote_comments = match allows_pull && ended.is_none() {
        true => forge.list_comments(link.external_number).await?,
        false => Vec::new(),
    };
    for rc in &remote_comments {
        if link.synced_remote_comment_ids.contains(&rc.id) {
            continue;
        }
        if let Err(refused) = writes.allowed().await {
            ended = Some(refused.into());
            break;
        }
        // No anchor: the forge APIs this imports from expose issue-style
        // comments, which carry no diff position of their own.
        let comment = MrComment {
            author: imported_author(mirror, &rc.author),
            author_uid: None,
            body: rc.body.clone(),
            created_at: rc.created_at.clone(),
            origin: Some(mirror.id.clone()),
            anchor: None,
        };
        if let Err(e) =
            merge_requests::add_mr_comment(ctx.backend().as_ref(), &ctx.cipher, uid, local_number, &comment).await
        {
            warn!(repo = %uid, mirror = %mirror.id, label = ?mirror.label, number = local_number, error = %redacted(&e, mirror), "couldn't import an MR comment");
            continue;
        }
        link.synced_remote_comment_ids.insert(rc.id);
        // Same cancellation window as the export side above, mirrored: the
        // comment is already in local storage, so losing its id would
        // import a second copy next tick.
        record_synced_comment(ctx, uid, mirror, local_number, None, rc.id).await;
    }

    // Merged rather than written over `link_etag`: everything this pass
    // accumulated is set insertions and a monotonic cursor, so re-applying
    // it on top of whatever landed meanwhile is both correct and the only
    // way a lost race doesn't cost the anti-loop bookkeeping (and with it
    // a second copy of every comment on the next tick).
    access::merge_mr_link(
        ctx.backend().as_ref(),
        &ctx.cipher,
        uid,
        &mirror.remote_key(),
        local_number,
        |stored| {
            stored
                .synced_local_comment_keys
                .extend(link.synced_local_comment_keys.iter().cloned());
            stored
                .synced_remote_comment_ids
                .extend(link.synced_remote_comment_ids.iter());
            stored.remote_updated_cursor =
                crate::stamp::max(&stored.remote_updated_cursor, &link.remote_updated_cursor).to_string();
        },
    )
    .await?;
    ended.map_or(Ok(()), Err)
}
