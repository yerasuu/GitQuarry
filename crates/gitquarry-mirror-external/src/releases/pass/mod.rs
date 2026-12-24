//! One release pass over a mirror: read both sides and the links, plan each
//! tag, apply, then write every tag's status in one mirror write.

use super::assets::{self, AssetPass, AssetSkip, TagAssets};
use super::confirm::{self, Reached};
use super::delete::{self, Candidate, Doomed, Survivor, Verdict};
use super::{ReleasePlan, ReleaseReport, ReleaseSide, ReleaseSkip, plan_release, resolve};
use crate::access::{self, ExternalMirror, RefDeletionMode, ReleaseSyncState};
use crate::engine::SyncTrigger;
use crate::rate_limit::limited_until;
use crate::release_link::{self, ExternalReleaseLink};
use anyhow::Result;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_core::storage::remote::ReleaseMeta;
use gitquarry_core::storage::uid::Uid;
use gitquarry_forge_clients::{Conditional, ReleaseApi, ReleaseCaps, ReleaseFields, RemoteRelease};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

mod preview;
mod state;
mod status;
mod target;

pub(super) use preview::preview;
use state::{Local, Remote, mass_vanish, remote_maybe_draft, synced, tag_synced};
pub(super) use status::{CONFLICT_TEXT, redact, skip_text};
pub(super) use target::Target;

pub(in crate::releases) fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(in crate::releases) fn local_fields(meta: &ReleaseMeta) -> ReleaseFields {
    ReleaseFields {
        title: meta.title.clone(),
        notes: meta.notes.clone(),
        draft: meta.is_draft,
        prerelease: meta.is_prerelease,
    }
}

pub(super) async fn run(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    api: &dyn ReleaseApi,
    trigger: SyncTrigger,
    deletions_spent: u32,
) -> Result<ReleaseReport> {
    let mut report = ReleaseReport::default();
    let backend = ctx.backend();
    let uid = &resolved.uid;

    let mut locals = local_releases(resolved).await?;
    let links = links_by_tag(ctx, uid, mirror).await?;

    // A forge deletion acts only on a fresh listing: after a 304 the forge's
    // side is what the links remember, not what the forge holds now. A
    // `Confirm` one is queued against the id that listing holds.
    let may_delete_remote = mirror.deletions != RefDeletionMode::Off
        && mirror.direction.allows_push()
        && links.values().any(|l| synced(l) && !locals.contains_key(&l.tag));
    let offered_etag = match may_delete_remote {
        true => None,
        false => mirror.release_list_etag.as_deref(),
    };
    let listing = match api.list_releases(offered_etag).await {
        Ok(listing) => listing,
        Err(e) => {
            return match limited_until(&e) {
                Some(postponed) => {
                    report.postponed = Some(postponed);
                    Ok(report)
                }
                None => Err(e.context("listing the forge's releases")),
            };
        }
    };
    let (remote_list, list_etag) = match listing {
        Conditional::Fresh { value, etag } => (Some(value), etag),
        Conditional::NotModified => (None, mirror.release_list_etag.clone()),
    };

    let (remotes, duplicated) = match &remote_list {
        Some(list) => listed_by_tag(list),
        None => {
            let remembered = links.values().filter(|l| synced(l));
            (
                remembered.map(|l| (l.tag.as_str(), Remote::Unchanged(l))).collect(),
                BTreeSet::new(),
            )
        }
    };

    let vanished = match remote_list {
        Some(_) => mass_vanish(&links, &locals, &remotes),
        None => None,
    };

    // A tag only the forge names is network input headed for the mirror
    // record's status map: one that could never be a synced tag is
    // dropped here rather than stored.
    let mut ignored = 0usize;
    let mut tags: BTreeSet<String> = locals.keys().chain(links.keys()).cloned().collect();
    for &tag in remotes.keys() {
        if tags.contains(tag) || crate::validate::validate_mirror_ref_name(&format!("refs/tags/{tag}")).is_ok() {
            tags.insert(tag.to_string());
        } else {
            ignored += 1;
        }
    }
    if ignored > 0 {
        warn!(repo = %uid, mirror = %mirror.id, ignored, "forge listed releases on tags no ref could have");
    }

    let mut candidates = Vec::new();
    let mut reached = Reached::default();
    let mut status = mirror.release_status.clone();
    status.retain(|tag, _| tags.contains(tag));
    let mut asset_status = mirror.release_asset_status.clone();
    asset_status.retain(|tag, _| tags.contains(tag));
    let mut asset_pass: Option<AssetPass> = None;
    let mut clean = ignored == 0;
    let now = now_unix();
    let caps = api.capabilities();

    for tag in &tags {
        let tag = tag.as_str();
        let link = links.get(tag);
        if duplicated.contains(tag) {
            let error = format!("the forge lists more than one release for tag {tag}");
            status.insert(tag.to_string(), ReleaseSyncState::Error(error.clone()));
            report.errors.push((tag.to_string(), error));
            clean = false;
            continue;
        }
        if !matches!(trigger, SyncTrigger::Manual) && link.is_some_and(|l| l.retry_after > now) {
            report.backing_off.push(tag.to_string());
            clean = false;
            continue;
        }
        reached.judged.insert(tag.to_string());
        let local = locals.remove(tag);
        let remote = remotes.get(tag);
        let (plan, resolution) = settle_plan(mirror, tag, local.as_ref(), remote, link, caps, now);
        let plan = match (plan, link) {
            (ReleasePlan::Skip(ReleaseSkip::DeletedOn(deleted_on)), Some(link)) => {
                match judge_deletion(resolved, mirror, link, deleted_on, local.as_ref(), remote, trigger).await? {
                    Verdict::Leave(skip) => ReleasePlan::Skip(skip),
                    Verdict::Conflict => {
                        status.insert(
                            tag.to_string(),
                            ReleaseSyncState::Skipped(delete::DELETE_CONFLICT_TEXT.to_string()),
                        );
                        report.conflicts.push(tag.to_string());
                        clean = false;
                        continue;
                    }
                    verdict @ (Verdict::Delete | Verdict::Queue) => {
                        clean = false;
                        let Some(doomed) = doomed(local.as_ref(), remote) else {
                            let error = format!("release {tag} to delete without a fresh view of the side keeping it");
                            status.insert(tag.to_string(), ReleaseSyncState::Error(error.clone()));
                            report.errors.push((tag.to_string(), error));
                            continue;
                        };
                        candidates.push(Candidate::new(tag, None, doomed, matches!(verdict, Verdict::Queue)));
                        continue;
                    }
                }
            }
            (plan, _) => plan,
        };
        let target = Target {
            ctx,
            resolved,
            mirror,
            api,
            tag,
        };
        let both_sides = assets_follow(plan, resolution.is_some());
        // Even when the plan leaves the release alone: a queued deletion of one
        // of its assets, or a user's refusal of it, still stands.
        if local.is_some() && remote.is_some() {
            reached.assets_unjudged.insert(tag.to_string());
        }
        let asset_inputs = match both_sides {
            true if !caps.binary_assets => {
                if let Some(local) = &local {
                    report.assets_skipped.extend(
                        local
                            .meta
                            .assets
                            .iter()
                            .map(|a| (tag.to_string(), a.filename.clone(), AssetSkip::NoBinaryAssets)),
                    );
                }
                None
            }
            true => {
                let pass = match &mut asset_pass {
                    Some(pass) => pass,
                    None => asset_pass.insert(AssetPass::new(resolved).await?),
                };
                let (local_assets, excluded) = match &local {
                    Some(local) => assets::local_assets(&local.meta, &pass.repo),
                    None => Default::default(),
                };
                Some((local_assets, excluded, remote.map(Remote::assets).unwrap_or_default()))
            }
            false => None,
        };
        let applied = match (resolution, local) {
            (Some((side, r)), Some(local)) => target.overwrite(side, local.meta, &local.etag, r).await.map(|()| None),
            (_, local) => target.apply(plan, local, remote, link).await,
        };
        let created_id = applied.as_ref().ok().copied().flatten();
        let applied = applied.map(|_| ());
        let synced_both = applied.is_ok() && both_sides;
        match applied {
            Ok(()) if let Some((side, _)) = resolution => {
                status.insert(tag.to_string(), ReleaseSyncState::InSync);
                report.resolved.push((tag.to_string(), side));
            }
            Ok(()) => match plan {
                ReleasePlan::Forget => {
                    status.remove(tag);
                    asset_status.remove(tag);
                }
                ReleasePlan::Conflict => {
                    status.insert(tag.to_string(), ReleaseSyncState::Skipped(CONFLICT_TEXT.to_string()));
                    report.conflicts.push(tag.to_string());
                    clean = false;
                }
                ReleasePlan::Skip(skip) => {
                    status.insert(tag.to_string(), ReleaseSyncState::Skipped(skip_text(skip).to_string()));
                    report.skipped.push((tag.to_string(), skip));
                    clean = false;
                }
                ReleasePlan::InSync | ReleasePlan::Link | ReleasePlan::Create(_) | ReleasePlan::Update(_) => {
                    status.insert(tag.to_string(), ReleaseSyncState::InSync);
                    match plan {
                        ReleasePlan::Create(side) => report.created.push((tag.to_string(), side)),
                        ReleasePlan::Update(side) => report.updated.push((tag.to_string(), side)),
                        _ => {}
                    }
                }
            },
            Err(e) => {
                clean = false;
                if let Some(postponed) = limited_until(&e) {
                    report.postponed = Some(postponed);
                    break;
                }
                let error = redact(mirror, &e);
                warn!(repo = %uid, mirror = %mirror.id, tag, %error, "release sync failed");
                target.record_failure(&error, now).await;
                status.insert(tag.to_string(), ReleaseSyncState::Error(error.clone()));
                report.errors.push((tag.to_string(), error));
            }
        }
        if let (true, Some(pass), Some((local, excluded, listed))) = (synced_both, asset_pass.as_mut(), asset_inputs) {
            // Only a remembered link holding no numeric forge id has none;
            // its assets wait for a fresh listing, which names the release.
            let Some(release_id) = created_id.or_else(|| remote.and_then(|r| r.id().ok())) else {
                continue;
            };
            let no_entries = Default::default();
            let tag_assets = TagAssets {
                release_id,
                local,
                excluded,
                remote: &listed,
                entries: link.map_or(&no_entries, |l| &l.assets),
                prior: mirror.release_asset_status.get(tag),
            };
            let mut states = assets::sync_tag(&target, pass, tag_assets, trigger, &mut report, &mut candidates).await;
            reached.assets_unjudged.remove(tag);
            let others: usize = asset_status
                .iter()
                .filter(|(other, _)| other.as_str() != tag)
                .map(|(_, s)| s.len())
                .sum();
            let room = assets::MAX_ASSET_STATUS_TOTAL.saturating_sub(others);
            if states.len() > room {
                states = states.into_iter().take(room).collect();
            }
            match states.is_empty() {
                true => asset_status.remove(tag),
                false => asset_status.insert(tag.to_string(), states),
            };
            if report.postponed.is_some() {
                clean = false;
                break;
            }
        }
    }
    // A queued deletion has to be seen again from a fresh listing once it
    // is approved, not from a 304 over the listing it was found in.
    if !asset_status.is_empty() || !report.assets_backing_off.is_empty() || !candidates.is_empty() {
        clean = false;
    }

    if report.postponed.is_none() {
        reached.tags = tags;
        let repo = repo_name(resolved).await?;
        let run = delete::Run {
            ctx,
            resolved,
            mirror,
            api,
            spent: deletions_spent,
            prior: &mirror.release_status,
            prior_assets: &mirror.release_asset_status,
            repo: &repo,
            vanished,
        };
        let candidates =
            confirm::settle(&run, candidates, &reached, &mut report, &mut status, &mut asset_status).await?;
        delete::apply(&run, candidates, &mut report, &mut status, &mut asset_status).await;
    }

    // An ETag names one state of the list. Once this pass wrote to the
    // forge, neither the one just read nor the stored one is the forge's
    // state any more, and a later 304 for either would only mean the list
    // went back to it: what a forge-side deletion of the release this pass
    // created looks like. So a write drops it.
    let wrote_forge = report
        .created
        .iter()
        .chain(&report.updated)
        .chain(&report.deleted)
        .chain(&report.resolved)
        .any(|(_, side)| *side == ReleaseSide::Remote)
        || asset_pass.as_ref().is_some_and(|p| p.wrote_forge)
        || report
            .assets_deleted
            .iter()
            .any(|(_, _, side)| *side == ReleaseSide::Remote);
    let etag = match (wrote_forge, clean, remote_list.is_some()) {
        (true, _, _) => None,
        (false, true, true) => list_etag,
        _ => mirror.release_list_etag.clone(),
    };
    if status != mirror.release_status
        || asset_status != mirror.release_asset_status
        || etag != mirror.release_list_etag
    {
        access::update_mirror(backend.as_ref(), &ctx.cipher, uid, &mirror.id, "release status", |m| {
            m.release_status = status.clone();
            m.release_asset_status = asset_status.clone();
            m.release_list_etag = etag.clone();
        })
        .await?;
    }
    if !report.created.is_empty() || !report.updated.is_empty() {
        info!(
            repo = %uid,
            mirror = %mirror.id,
            created = report.created.len(),
            updated = report.updated.len(),
            "releases synced"
        );
    }
    Ok(report)
}

/// Every release here, by tag.
async fn local_releases(resolved: &ResolvedRepo) -> Result<BTreeMap<String, Local>> {
    let mut locals = BTreeMap::new();
    for tag in resolved.remote.list_release_tags().await? {
        let (meta, etag) = resolved.remote.get_release(&tag).await?;
        if let Some(etag) = etag {
            locals.insert(tag, Local { meta, etag });
        }
    }
    Ok(locals)
}

async fn links_by_tag(
    ctx: &AppContext,
    uid: &Uid,
    mirror: &ExternalMirror,
) -> Result<BTreeMap<String, ExternalReleaseLink>> {
    let links = release_link::list_release_links(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror.id).await?;
    Ok(links.into_iter().map(|link| (link.tag.clone(), link)).collect())
}

/// The forge's listing by tag, and the tags it names more than once.
fn listed_by_tag(list: &[RemoteRelease]) -> (BTreeMap<&str, Remote<'_>>, BTreeSet<&str>) {
    let mut remotes = BTreeMap::new();
    let mut duplicated = BTreeSet::new();
    for release in list {
        if remotes.insert(release.tag.as_str(), Remote::Listed(release)).is_some() {
            duplicated.insert(release.tag.as_str());
        }
    }
    (remotes, duplicated)
}

/// What one tag needs, with no I/O: [`plan_release`], narrowed to what this
/// side may store and the forge can hold, and, for a conflict the mirror's
/// level settles, the side to write and the forge's release.
fn settle_plan<'a>(
    mirror: &ExternalMirror,
    tag: &str,
    local: Option<&Local>,
    remote: Option<&Remote<'a>>,
    link: Option<&ExternalReleaseLink>,
    caps: ReleaseCaps,
    now: u64,
) -> (ReleasePlan, Option<(ReleaseSide, &'a RemoteRelease)>) {
    let too_large = |r: &RemoteRelease| {
        release::check_text(&r.fields.title, &r.fields.notes, gitquarry_i18n::Locale::DEFAULT).is_err()
    };
    let plan = plan_release(
        local.map(|l| local_fields(&l.meta).digest()).as_deref(),
        remote.map(Remote::digest).as_deref(),
        link,
        tag_synced(mirror, tag),
        mirror.direction,
    );
    let plan = match (plan, remote) {
        (
            ReleasePlan::Create(ReleaseSide::Local) | ReleasePlan::Update(ReleaseSide::Local),
            Some(Remote::Listed(r)),
        ) if too_large(r) => ReleasePlan::Skip(ReleaseSkip::TooLarge),
        (plan, _) => plan,
    };
    let plan = match (plan, local) {
        (ReleasePlan::Create(_) | ReleasePlan::Update(_) | ReleasePlan::Link | ReleasePlan::Conflict, Some(local))
            if (local.meta.is_draft && !caps.drafts) || (local.meta.is_prerelease && !caps.prerelease) =>
        {
            ReleasePlan::Skip(ReleaseSkip::Unrepresentable)
        }
        (plan, _) => plan,
    };
    let resolution = match (plan, local, remote) {
        (ReleasePlan::Conflict, Some(local), Some(Remote::Listed(r))) => {
            resolve::written_side(mirror, &local.meta, r, link, now).map(|side| (side, *r))
        }
        _ => None,
    };
    match resolution {
        Some((ReleaseSide::Local, r)) if too_large(r) => (ReleasePlan::Skip(ReleaseSkip::TooLarge), None),
        resolution => (plan, resolution),
    }
}

/// Whether the assets of a release with this plan are synced after it:
/// those of a release on both sides, once its metadata did.
fn assets_follow(plan: ReleasePlan, resolved: bool) -> bool {
    resolved
        || matches!(
            plan,
            ReleasePlan::InSync | ReleasePlan::Link | ReleasePlan::Create(_) | ReleasePlan::Update(_)
        )
}

/// What a release linked by `link` and missing on `deleted_on` gets.
async fn judge_deletion(
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    link: &ExternalReleaseLink,
    deleted_on: ReleaseSide,
    local: Option<&Local>,
    remote: Option<&Remote<'_>>,
    trigger: SyncTrigger,
) -> Result<Verdict> {
    let digest = match deleted_on {
        ReleaseSide::Local => remote.map(Remote::digest),
        ReleaseSide::Remote => local.map(|l| local_fields(&l.meta).digest()),
    }
    .unwrap_or_default();
    let survivor = match deleted_on {
        ReleaseSide::Local => Survivor {
            digest: &digest,
            same_remote_id: Some(match remote {
                Some(Remote::Listed(r)) => link.remote_id == r.id.to_string(),
                _ => true,
            }),
            maybe_hidden_draft: false,
        },
        ReleaseSide::Remote => Survivor {
            digest: &digest,
            same_remote_id: None,
            maybe_hidden_draft: remote_maybe_draft(link, local),
        },
    };
    let prior = mirror.release_status.get(&link.tag);
    Ok(
        match delete::judge(mirror, &link.tag, deleted_on, &survivor, link, prior, trigger) {
            Verdict::Delete | Verdict::Queue if !only_synced_assets(resolved, link, local, remote).await? => {
                Verdict::Conflict
            }
            verdict => verdict,
        },
    )
}

/// The release a deletion removes: the one side that still holds it, as this
/// pass read it. `None` when it only remembers that side.
fn doomed(local: Option<&Local>, remote: Option<&Remote<'_>>) -> Option<Doomed> {
    match (local, remote) {
        (Some(local), None) => Some(Doomed::Local {
            etag: local.etag.clone(),
        }),
        (None, Some(Remote::Listed(r))) => Some(Doomed::Remote {
            seen: Box::new((*r).clone()),
        }),
        _ => None,
    }
}

/// Whether the side that still holds a release deleted on the other holds
/// only assets the last sync left on both. The link can't gain one while the
/// release is on one side only, so this stands however long a queued deletion
/// waits for its approval.
async fn only_synced_assets(
    resolved: &ResolvedRepo,
    link: &ExternalReleaseLink,
    local: Option<&Local>,
    remote: Option<&Remote<'_>>,
) -> Result<bool> {
    Ok(match (local, remote) {
        (Some(local), _) => assets::local_all_synced(&local.meta, &repo_name(resolved).await?, &link.assets),
        (None, Some(Remote::Listed(release))) => assets::remote_all_synced(release, &link.assets),
        // Remembered, not seen: refused right after for want of a fresh view.
        (None, Some(Remote::Unchanged(_)) | None) => true,
    })
}

/// The name a repo's audit entries are recorded under: its full name, or
/// its uid when it has none.
pub(in crate::releases) async fn repo_name(resolved: &ResolvedRepo) -> Result<String> {
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    Ok(match config.full_name.as_str() {
        "" => resolved.uid.to_string(),
        name => name.to_string(),
    })
}
