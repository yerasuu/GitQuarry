//! The release and asset deletions the next pass would find, for the
//! mirror's deletion preview: a pass's own reading and judging, with nothing
//! moved, written or deleted.

use super::super::assets::{self, TagAssets};
use super::super::delete::{self, Candidate, Verdict};
use super::super::{ReleaseDeletionPreview, ReleasePlan, ReleaseSkip};
use super::state::mass_vanish;
use super::{
    assets_follow, doomed, judge_deletion, links_by_tag, listed_by_tag, local_releases, repo_name, settle_plan,
};
use crate::access::{ExternalMirror, RefDeletionMode};
use crate::deletion::{PendingDeletion, PendingStatus, ReleaseDeletion};
use crate::engine::SyncTrigger;
use anyhow::{Context, Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_forge_clients::{Conditional, ReleaseApi};
use gitquarry_wire::time::unix_secs;

/// Judged as a sweep would: "sync now" also retries what is backing off or
/// was refused as immutable. `spent` is what the ref phase would use of the
/// mirror's cap, `queue` the mirror's deletion queue as it stands.
pub(in crate::releases) async fn preview(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    api: &dyn ReleaseApi,
    spent: u32,
    queue: &[PendingDeletion],
) -> Result<ReleaseDeletionPreview> {
    let locals = local_releases(resolved).await?;
    let links = links_by_tag(ctx, &resolved.uid, mirror).await?;
    let list = match api.list_releases(None).await.context("listing the forge's releases")? {
        Conditional::Fresh { value, .. } => value,
        Conditional::NotModified => bail!("the forge answered 304 to an unconditional release list"),
    };
    let (remotes, duplicated) = listed_by_tag(&list);
    let vanished = mass_vanish(&links, &locals, &remotes);
    let repo = repo_name(resolved).await?;
    let caps = api.capabilities();
    let now = unix_secs();

    let mut candidates = Vec::new();
    for (tag, link) in &links {
        if duplicated.contains(tag.as_str()) || link.retry_after > now {
            continue;
        }
        let (local, remote) = (locals.get(tag), remotes.get(tag.as_str()));
        let (plan, resolution) = settle_plan(mirror, tag, local, remote, Some(link), caps, now);
        if let ReleasePlan::Skip(ReleaseSkip::DeletedOn(deleted_on)) = plan {
            let verdict = judge_deletion(resolved, mirror, link, deleted_on, local, remote, SyncTrigger::Sweep).await?;
            let queued = match verdict {
                Verdict::Delete => false,
                Verdict::Queue => true,
                Verdict::Conflict | Verdict::Leave(_) => continue,
            };
            candidates.extend(doomed(local, remote).map(|doomed| Candidate::new(tag, None, doomed, queued)));
        } else if caps.binary_assets
            && assets_follow(plan, resolution.is_some())
            && let (Some(local), Some(remote)) = (local, remote)
        {
            let (held, excluded) = assets::local_assets(&local.meta, &repo);
            let tag_assets = TagAssets {
                release_id: remote.id()?,
                local: held,
                excluded,
                remote: &remote.assets(),
                entries: &link.assets,
                prior: mirror.release_asset_status.get(tag),
            };
            candidates.extend(assets::deletions(mirror, tag, &tag_assets, now));
        }
    }

    let confirm = mirror.deletions == RefDeletionMode::Confirm;
    let found = candidates.len();
    let mut preview = ReleaseDeletionPreview::default();
    for candidate in &candidates {
        let target = candidate.pending();
        let decided = queue.iter().find(|e| target.is(e)).map(|e| e.status);
        let list = match (decided, candidate.queued) {
            (Some(PendingStatus::Cancelled), _) => continue,
            (Some(PendingStatus::Approved), _) | (_, false) => &mut preview.delete,
            (_, true) => &mut preview.queue,
        };
        list.push(ReleaseDeletion {
            side: target.side,
            tag: target.tag.to_string(),
            asset: target.asset.map(str::to_string),
        });
    }
    // Under `Confirm` a pass weighs everything it found before the queue is
    // looked at; under `Auto` only what no user discarded.
    let weighed = if confirm { found } else { preview.delete.len() };
    preview.blocked = delete::breaker(mirror, spent, vanished, weighed);
    Ok(preview)
}
