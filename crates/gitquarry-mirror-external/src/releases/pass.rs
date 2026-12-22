//! One release pass over a mirror: read both sides and the links, plan each
//! tag, apply, then write every tag's status in one mirror write.

use super::assets::{self, AssetPass, TagAssets};
use super::delete::{self, Candidate, Doomed, Survivor, Verdict};
use super::{ReleasePlan, ReleaseReport, ReleaseSide, ReleaseSkip, plan_release, resolve};
use crate::access::{self, ExternalMirror, RefDeletionMode, RefSyncStatus, ReleaseSyncState};
use crate::engine::SyncTrigger;
use crate::release_link::{self, ExternalReleaseLink};
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::ReleaseMeta;
use gitquarry_forge_clients::{Conditional, ForgeError, ReleaseApi, ReleaseFields, RemoteAsset, RemoteRelease};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

/// The wait after a release's second consecutive failure; the first is
/// retried on the next sweep. Doubles per failure up to [`MAX_RETRY_DELAY`],
/// so a release the forge keeps refusing stops costing a request every
/// fifteen minutes.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(10 * 60);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(24 * 60 * 60);

fn retry_delay(attempts: u32) -> Duration {
    match attempts {
        0 | 1 => Duration::ZERO,
        n => FIRST_RETRY_DELAY
            .saturating_mul(1 << (n - 2).min(16))
            .min(MAX_RETRY_DELAY),
    }
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(super) fn local_fields(meta: &ReleaseMeta) -> ReleaseFields {
    ReleaseFields {
        title: meta.title.clone(),
        notes: meta.notes.clone(),
        draft: meta.is_draft,
        prerelease: meta.is_prerelease,
    }
}

struct Local {
    meta: ReleaseMeta,
    etag: String,
}

/// The forge's side of one tag. After a 304 the list is the one the links
/// were written from, so a linked release is what its link remembers.
enum Remote<'a> {
    Listed(&'a RemoteRelease),
    Unchanged(&'a ExternalReleaseLink),
}

impl Remote<'_> {
    fn digest(&self) -> String {
        match self {
            Remote::Listed(r) => r.fields.digest(),
            Remote::Unchanged(link) => link.remote_digest.clone(),
        }
    }

    fn draft(&self) -> Option<bool> {
        match self {
            Remote::Listed(r) => Some(r.fields.draft),
            Remote::Unchanged(link) => link.remote_draft,
        }
    }

    /// The forge's assets of this release: listed, or after a 304 what the
    /// link's entries recorded.
    fn assets(&self) -> Vec<RemoteAsset> {
        match self {
            Remote::Listed(r) => r.assets.clone(),
            Remote::Unchanged(link) => assets::remembered_assets(&link.assets),
        }
    }

    fn id(&self) -> Result<u64> {
        match self {
            Remote::Listed(r) => Ok(r.id),
            Remote::Unchanged(link) => link
                .remote_id
                .parse()
                .map_err(|_| anyhow::anyhow!("release link holds no forge id ({:?})", link.remote_id)),
        }
    }
}

fn synced(link: &ExternalReleaseLink) -> bool {
    !link.local_digest.is_empty() && !link.remote_digest.is_empty()
}

/// The fewest linked releases whose vanishing from one listing, when it is
/// also more than half of them, holds back every release deletion.
const MASS_VANISH_MIN: usize = 3;

/// Why a fresh listing can't be trusted to delete from: most of the
/// releases the mirror linked, and still held here, are missing from it at
/// once. A token that lost push access (GitHub then hides drafts) or a
/// forge answering an empty list looks like this, and every sweep would
/// otherwise trash up to the cap here until nothing linked is left.
fn mass_vanish(
    links: &BTreeMap<String, ExternalReleaseLink>,
    locals: &BTreeMap<String, Local>,
    remotes: &BTreeMap<&str, Remote<'_>>,
) -> Option<String> {
    let linked = links.values().filter(|l| synced(l)).count();
    let vanished = links
        .values()
        .filter(|l| synced(l) && locals.contains_key(&l.tag) && !remotes.contains_key(l.tag.as_str()))
        .count();
    (vanished >= MASS_VANISH_MIN && vanished * 2 > linked).then(|| {
        format!(
            "release deletions blocked: {vanished} of the {linked} releases this mirror linked are missing from \
             the forge's listing at once, which a token that lost access or a forge answering an empty list \
             also looks like; nothing was deleted. Check the mirror's token, or delete them by hand if they are \
             really gone."
        )
    })
}

/// Whether the forge's copy of a linked release may be a draft, for a tag
/// whose local release still digests as the link recorded (otherwise the
/// deletion is a conflict and this goes unread). A link from before
/// `remote_draft` was recorded knows it only when both sides digested the
/// same, draft flag included. Unknown counts as a draft: taking a hidden
/// draft for a deleted release would trash the local one, while the other
/// mistake only leaves a release to delete by hand.
fn remote_maybe_draft(link: &ExternalReleaseLink, local: Option<&Local>) -> bool {
    match (link.remote_draft, local) {
        (Some(draft), _) => draft,
        (None, Some(local)) if link.local_digest == link.remote_digest => local.meta.is_draft,
        (None, _) => true,
    }
}

/// The tag itself has to be in sync on both sides: the ref phase recorded
/// it in `last_synced` and nothing has made it diverge or fail since.
fn tag_synced(mirror: &ExternalMirror, tag: &str) -> bool {
    let name = format!("refs/tags/{tag}");
    mirror.last_synced.contains_key(&name) && mirror.ref_status.get(&name) == Some(&RefSyncStatus::InSync)
}

/// The forge's rate limit outlasting what one request may wait, anywhere in
/// the chain.
pub(super) fn rate_limited(e: &anyhow::Error) -> Option<String> {
    e.chain()
        .filter_map(|cause| cause.downcast_ref::<ForgeError>())
        .find(|fe| matches!(fe, ForgeError::RateLimited { .. }))
        .map(|fe| format!("release sync postponed: {fe}"))
}

/// `e`'s chain without the mirror's token, capped for a stored status.
pub(super) fn redact(mirror: &ExternalMirror, e: &anyhow::Error) -> String {
    access::cap_error(&crate::git_remote::redact_secrets(
        &format!("{e:#}"),
        &[mirror.token.expose()],
    ))
}

fn skip_text(skip: ReleaseSkip) -> &'static str {
    match skip {
        ReleaseSkip::TagNotSynced => "tag not synced on both sides",
        ReleaseSkip::Direction(ReleaseSide::Remote) => "the mirror's direction does not push",
        ReleaseSkip::Direction(ReleaseSide::Local) => "the mirror's direction does not pull",
        ReleaseSkip::DeletedOn(ReleaseSide::Remote) => "deleted on the forge; this mirror does not delete it here",
        ReleaseSkip::DeletedOn(ReleaseSide::Local) => "deleted here; this mirror does not delete it on the forge",
        ReleaseSkip::DeletionNeedsConfirm => "deleted on one side; release deletions are not queued for confirmation",
        ReleaseSkip::DeletionBlocked => delete::BLOCKED_TEXT,
        ReleaseSkip::HiddenDraft => {
            "missing from the forge's listing but last seen there as a draft (or not known not to be one); \
             a token without push access does not see drafts, so it is not deleted here"
        }
        ReleaseSkip::Immutable => delete::IMMUTABLE_TEXT,
        ReleaseSkip::TooLarge => "the forge's title or notes are over the size limit; not imported",
    }
}

const CONFLICT_TEXT: &str = "changed on both sides since the last sync";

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

    let mut locals = BTreeMap::new();
    for tag in resolved.remote.list_release_tags().await? {
        let (meta, etag) = resolved.remote.get_release(&tag).await?;
        if let Some(etag) = etag {
            locals.insert(tag, Local { meta, etag });
        }
    }
    let links: BTreeMap<String, ExternalReleaseLink> =
        release_link::list_release_links(backend.as_ref(), &ctx.cipher, uid, &mirror.id)
            .await?
            .into_iter()
            .map(|link| (link.tag.clone(), link))
            .collect();

    // A forge deletion acts only on a fresh listing: after a 304 the forge's
    // side is what the links remember, not what the forge holds now.
    let may_delete_remote = mirror.deletions == RefDeletionMode::Auto
        && mirror.direction.allows_push()
        && links.values().any(|l| synced(l) && !locals.contains_key(&l.tag));
    let offered_etag = match may_delete_remote {
        true => None,
        false => mirror.release_list_etag.as_deref(),
    };
    let listing = match api.list_releases(offered_etag).await {
        Ok(listing) => listing,
        Err(e) => {
            return match rate_limited(&e) {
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

    let mut remotes = BTreeMap::new();
    let mut duplicated = BTreeSet::new();
    match &remote_list {
        Some(list) => {
            for release in list {
                if remotes.insert(release.tag.as_str(), Remote::Listed(release)).is_some() {
                    duplicated.insert(release.tag.as_str());
                }
            }
        }
        None => {
            for link in links.values().filter(|l| synced(l)) {
                remotes.insert(link.tag.as_str(), Remote::Unchanged(link));
            }
        }
    }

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
    let mut status = mirror.release_status.clone();
    status.retain(|tag, _| tags.contains(tag));
    let mut asset_status = mirror.release_asset_status.clone();
    asset_status.retain(|tag, _| tags.contains(tag));
    let mut asset_pass: Option<AssetPass> = None;
    let mut clean = ignored == 0;
    let now = now_unix();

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
        let local = locals.remove(tag);
        let remote = remotes.get(tag);
        let local_digest = local.as_ref().map(|l| local_fields(&l.meta).digest());
        let remote_digest = remote.map(Remote::digest);
        let plan = plan_release(
            local_digest.as_deref(),
            remote_digest.as_deref(),
            link,
            tag_synced(mirror, tag),
            mirror.direction,
        );
        let plan = match (plan, link) {
            (ReleasePlan::Skip(ReleaseSkip::DeletedOn(deleted_on)), Some(link)) => {
                let survivor = match deleted_on {
                    ReleaseSide::Local => Survivor {
                        digest: remote_digest.as_deref().unwrap_or_default(),
                        same_remote_id: Some(match remote {
                            Some(Remote::Listed(r)) => link.remote_id == r.id.to_string(),
                            _ => true,
                        }),
                        maybe_hidden_draft: false,
                    },
                    ReleaseSide::Remote => Survivor {
                        digest: local_digest.as_deref().unwrap_or_default(),
                        same_remote_id: None,
                        maybe_hidden_draft: remote_maybe_draft(link, local.as_ref()),
                    },
                };
                match delete::judge(
                    mirror,
                    tag,
                    deleted_on,
                    &survivor,
                    link,
                    mirror.release_status.get(tag),
                    trigger,
                ) {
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
                    Verdict::Delete => {
                        clean = false;
                        let doomed = match (local, remote) {
                            (Some(local), None) => Doomed::Local { etag: local.etag },
                            (None, Some(Remote::Listed(r))) => Doomed::Remote { id: r.id },
                            _ => {
                                let error =
                                    format!("release {tag} to delete without a fresh view of the side keeping it");
                                status.insert(tag.to_string(), ReleaseSyncState::Error(error.clone()));
                                report.errors.push((tag.to_string(), error));
                                continue;
                            }
                        };
                        candidates.push(Candidate {
                            tag: tag.to_string(),
                            asset: None,
                            doomed,
                        });
                        continue;
                    }
                }
            }
            (plan, _) => plan,
        };
        let plan = match (plan, remote) {
            (
                ReleasePlan::Create(ReleaseSide::Local) | ReleasePlan::Update(ReleaseSide::Local),
                Some(Remote::Listed(r)),
            ) if release::check_text(&r.fields.title, &r.fields.notes, gitquarry_i18n::Locale::DEFAULT).is_err() => {
                ReleasePlan::Skip(ReleaseSkip::TooLarge)
            }
            (plan, _) => plan,
        };
        let resolution = match (plan, &local, remote) {
            (ReleasePlan::Conflict, Some(local), Some(Remote::Listed(r))) => {
                resolve::written_side(mirror, &local.meta, r, link, now).map(|side| (side, *r))
            }
            _ => None,
        };
        let (plan, resolution) = match resolution {
            Some((ReleaseSide::Local, r))
                if release::check_text(&r.fields.title, &r.fields.notes, gitquarry_i18n::Locale::DEFAULT).is_err() =>
            {
                (ReleasePlan::Skip(ReleaseSkip::TooLarge), None)
            }
            resolution => (plan, resolution),
        };
        let target = Target {
            ctx,
            resolved,
            mirror,
            api,
            tag,
        };
        // Assets sync for a release on both sides once its metadata did.
        let both_sides = resolution.is_some()
            || matches!(
                plan,
                ReleasePlan::InSync | ReleasePlan::Link | ReleasePlan::Create(_) | ReleasePlan::Update(_)
            );
        let asset_inputs = match both_sides {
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
                if let Some(postponed) = rate_limited(&e) {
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
    if !asset_status.is_empty() || !report.assets_backing_off.is_empty() {
        clean = false;
    }

    if report.postponed.is_none() && !candidates.is_empty() {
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
        delete::apply(run, candidates, &mut report, &mut status, &mut asset_status).await;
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

/// The name a repo's audit entries are recorded under: its full name, or
/// its uid when it has none.
pub(super) async fn repo_name(resolved: &ResolvedRepo) -> Result<String> {
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    Ok(match config.full_name.as_str() {
        "" => resolved.uid.to_string(),
        name => name.to_string(),
    })
}

/// One tag's writes, with what every one of them needs.
pub(super) struct Target<'a> {
    pub(super) ctx: &'a AppContext,
    pub(super) resolved: &'a ResolvedRepo,
    pub(super) mirror: &'a ExternalMirror,
    pub(super) api: &'a dyn ReleaseApi,
    pub(super) tag: &'a str,
}

impl Target<'_> {
    async fn apply(
        &self,
        plan: ReleasePlan,
        local: Option<Local>,
        remote: Option<&Remote<'_>>,
        link: Option<&ExternalReleaseLink>,
    ) -> Result<Option<u64>> {
        let tag = self.tag;
        let mut created_id = None;
        match plan {
            ReleasePlan::InSync => {
                // A link from before `remote_draft` was recorded gets it the
                // first time the forge lists the release.
                let backfill =
                    link.is_some_and(|l| l.remote_draft.is_none()) && matches!(remote, Some(Remote::Listed(_)));
                if backfill || link.is_some_and(|l| l.attempts > 0 || l.last_error.is_some() || l.retry_after > 0) {
                    let (Some(local), Some(remote)) = (local, remote) else {
                        bail!("release {tag} in sync without both sides");
                    };
                    self.write_link(
                        remote.id()?,
                        local_fields(&local.meta).digest(),
                        remote.digest(),
                        remote.draft(),
                        false,
                    )
                    .await?;
                }
            }
            ReleasePlan::Link => {
                let (Some(local), Some(remote)) = (local, remote) else {
                    bail!("release {tag} to link without both sides");
                };
                self.write_link(
                    remote.id()?,
                    local_fields(&local.meta).digest(),
                    remote.digest(),
                    remote.draft(),
                    false,
                )
                .await?;
            }
            ReleasePlan::Create(ReleaseSide::Remote) => {
                let Some(local) = local else {
                    bail!("release {tag} to push without a local one");
                };
                let fields = local_fields(&local.meta);
                let created = self.api.create_release(tag, &fields).await?;
                created_id = Some(created.id);
                self.write_link(
                    created.id,
                    fields.digest(),
                    created.fields.digest(),
                    Some(created.fields.draft),
                    true,
                )
                .await?;
            }
            ReleasePlan::Update(ReleaseSide::Remote) => {
                let (Some(local), Some(remote)) = (local, remote) else {
                    bail!("release {tag} to push without both sides");
                };
                let fields = local_fields(&local.meta);
                let id = remote.id()?;
                self.reread_remote(id, &remote.digest()).await?;
                let updated = self.api.update_release(id, &fields).await?;
                self.write_link(
                    updated.id,
                    fields.digest(),
                    updated.fields.digest(),
                    Some(updated.fields.draft),
                    false,
                )
                .await?;
            }
            ReleasePlan::Create(ReleaseSide::Local) => {
                let Some(Remote::Listed(remote)) = remote else {
                    bail!("release {tag} to pull without a listed remote one");
                };
                let fields = &remote.fields;
                let cas = release::create(
                    self.ctx,
                    self.resolved,
                    tag,
                    &fields.title,
                    &fields.notes,
                    fields.prerelease,
                    fields.draft,
                    &format!("mirror:{}", self.mirror.id),
                    gitquarry_i18n::Locale::DEFAULT,
                )
                .await?;
                if cas == Cas::Conflict {
                    bail!("a release for {tag} was created here during the sync; retried on the next pass");
                }
                self.write_link(remote.id, fields.digest(), fields.digest(), Some(fields.draft), false)
                    .await?;
            }
            ReleasePlan::Update(ReleaseSide::Local) => {
                let (Some(Local { mut meta, etag }), Some(Remote::Listed(remote))) = (local, remote) else {
                    bail!("release {tag} to pull without both sides listed");
                };
                let fields = &remote.fields;
                meta.title.clone_from(&fields.title);
                meta.notes.clone_from(&fields.notes);
                meta.is_draft = fields.draft;
                meta.is_prerelease = fields.prerelease;
                // Against the etag the digest was taken from, not a fresh
                // read: a local edit since then must fail here rather than
                // be overwritten by the forge's older copy.
                if self.resolved.remote.put_release(&meta, Some(&etag)).await? == Cas::Conflict {
                    bail!("the release {tag} was edited here during the sync; retried on the next pass");
                }
                self.write_link(remote.id, fields.digest(), fields.digest(), Some(fields.draft), false)
                    .await?;
            }
            ReleasePlan::Conflict | ReleasePlan::Skip(_) => {}
            ReleasePlan::Forget => {
                release_link::delete_release_link(
                    self.ctx.backend().as_ref(),
                    &self.ctx.cipher,
                    &self.resolved.uid,
                    &self.mirror.id,
                    tag,
                )
                .await?;
            }
        }
        Ok(created_id)
    }

    /// The forge's release `id`, read again right before an edit and refused
    /// unless it still digests to `planned`. GitHub's edit takes no
    /// precondition, so without this a forge-side edit since the listing
    /// would be overwritten unseen; what is left is the window between this
    /// read and the edit.
    pub(super) async fn reread_remote(&self, id: u64, planned: &str) -> Result<RemoteRelease> {
        let tag = self.tag;
        match self.api.get_release(id).await? {
            Some(current) if current.fields.digest() == planned => Ok(current),
            Some(_) => bail!("the release {tag} was edited on the forge during the sync; retried on the next pass"),
            None => bail!("the release {tag} was deleted on the forge during the sync; retried on the next pass"),
        }
    }

    /// Both digests as of this write: the link is the base the next pass
    /// compares against, and a clean slate for the back-off.
    /// `remote_draft` is the forge release's draft flag as this write saw
    /// it, `None` only where the pass never saw the forge's copy itself.
    /// `pushed`: this write follows this mirror creating the forge release,
    /// so the link marks it [`ExternalReleaseLink::remote_is_copy`]. The mark
    /// is only ever set or cleared with a change of forge id.
    pub(super) async fn write_link(
        &self,
        remote_id: u64,
        local_digest: String,
        remote_digest: String,
        remote_draft: Option<bool>,
        pushed: bool,
    ) -> Result<()> {
        let remote_id = remote_id.to_string();
        release_link::merge_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.resolved.uid,
            &self.mirror.id,
            self.tag,
            |link| {
                if link.remote_id != remote_id {
                    link.remote_is_copy = pushed;
                }
                link.remote_id.clone_from(&remote_id);
                link.local_digest.clone_from(&local_digest);
                link.remote_digest.clone_from(&remote_digest);
                link.remote_draft = remote_draft;
                link.attempts = 0;
                link.last_error = None;
                link.retry_after = 0;
            },
        )
        .await
    }

    /// Logged, not returned: the failure being recorded is already the
    /// tag's outcome, and losing its bookkeeping only means the next sweep
    /// retries without waiting.
    pub(super) async fn record_failure(&self, error: &str, now: u64) {
        let written = release_link::merge_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.resolved.uid,
            &self.mirror.id,
            self.tag,
            |link| {
                link.attempts = link.attempts.saturating_add(1);
                link.last_error = Some(error.to_string());
                link.retry_after = now.saturating_add(retry_delay(link.attempts).as_secs());
            },
        )
        .await;
        if let Err(e) = written {
            warn!(
                repo = %self.resolved.uid,
                mirror = %self.mirror.id,
                tag = self.tag,
                error = %format!("{e:#}"),
                "couldn't record a release failure"
            );
        }
    }
}
