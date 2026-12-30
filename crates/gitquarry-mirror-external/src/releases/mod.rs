//! The release phase (`docs/external-mirror-concept.md` §9, plan M6 of
//! #510): release metadata (title, notes, draft, prerelease) synced both
//! ways between a repo and a mirror with `sync_releases` on, three-way
//! against the mirror's [`crate::release_link`] records, and its assets
//! per asset (`assets`, §9.3). A release deleted on one side is deleted on the other only
//! under the mirror's `Auto` deletions, or once approved in the deletion
//! queue under `Confirm` (`confirm`), within its cap, audited, and into
//! the release trash when the deletion is local (`delete`, §9.5). A release
//! changed on both sides is a conflict unless the mirror's
//! `on_diverge.releases` level settles it (`resolve`, §6.2).
//!
//! Runs after the ref phase so a release is only ever created for a tag
//! already in sync on both sides, and only under a trigger that
//! [`crate::engine::SyncTrigger::may_change_history_or_delete`]: the release
//! API is far too slow for the pre-serve bound.

mod assets;
mod confirm;
mod delete;
mod pass;
mod plan;
mod reason;
mod resolve;

pub use assets::{
    AssetSkip, MAX_ASSET_BYTES_PER_PASS, MAX_ASSET_STATUS_PER_RELEASE, MAX_ASSET_STATUS_TOTAL,
    MAX_ASSET_TRANSFERS_PER_PASS, MAX_ASSETS_PER_RELEASE, OMITTED_KEY,
};
pub use delete::{AUDIT_RELEASE_ASSET_DELETED, AUDIT_RELEASE_DELETED, ReleaseDeletionBlock};
pub use plan::{ReleasePlan, ReleaseSide, ReleaseSkip, plan_release};
pub use reason::{AssetReason, ReleaseReason};
pub use resolve::{AUDIT_RELEASE_FORCE, RELEASE_DATE_TOLERANCE};

use crate::access::{self, ExternalMirror, ExternalMirrorProvider, RefDeletionMode};
use crate::archived::{MirrorWrites, WhileWritable, WritesRefused};
use crate::deletion::{PendingDeletion, ReleaseDeletion};
use crate::engine::SyncTrigger;
use crate::notice::SyncNotice;
use crate::rate_limit;
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::config::AssetTrust;
use gitquarry_forge_clients::{self as forge, ReleaseApi};
use std::time::SystemTime;

/// What one release pass did, per tag.
#[derive(Debug, Default, PartialEq)]
pub struct ReleaseReport {
    /// `(tag, side written)` for each release created.
    pub created: Vec<(String, ReleaseSide)>,
    /// `(tag, side written)` for each release whose fields were copied over.
    pub updated: Vec<(String, ReleaseSide)>,
    /// `(tag, side deleted on)` for each release deleted because the other
    /// side deleted it. A local one went to the release trash.
    pub deleted: Vec<(String, ReleaseSide)>,
    /// Why every release deletion of this pass was held back, naming them.
    pub deletions_blocked: Option<String>,
    /// [`Self::deletions_blocked`] for a reader's language.
    pub deletions_notice: Option<SyncNotice>,
    /// `(tag, side overwritten)` for each release changed on both sides
    /// that the mirror's `on_diverge.releases` level settled. The version
    /// overwritten is kept in its link (`ExternalReleaseLink::overwritten`).
    pub resolved: Vec<(String, ReleaseSide)>,
    /// Releases changed on both sides and left alone: `Manual`, or a level
    /// that could not decide.
    pub conflicts: Vec<String>,
    /// Releases left alone for a reason that is not a failure.
    pub skipped: Vec<(String, ReleaseSkip)>,
    /// `(tag, error)`, already redacted of the mirror's token.
    pub errors: Vec<(String, String)>,
    /// Releases not tried this pass because an earlier failure is still
    /// backing off.
    pub backing_off: Vec<String>,
    /// The forge's rate limit stopped the pass; the rest waits for the next
    /// one after it ends, at this time.
    pub postponed: Option<SystemTime>,
    /// The repo was archived while the pass ran, which stopped it before its
    /// next write to the forge; the rest waits until it is unarchived.
    pub archived: bool,
    /// The same for a repo deleted meanwhile, until it is restored.
    pub repo_deleted: bool,
    /// The same for a mirror changed, disabled or deleted meanwhile, until the
    /// next pass, which goes by what is stored then.
    pub mirror_changed: bool,
    /// The mirror's provider has no release sync, so nothing was tried.
    pub unsupported: Option<String>,
    /// `(tag, asset, side written)` for each asset uploaded or downloaded,
    /// a replacement included.
    pub assets_written: Vec<(String, String, ReleaseSide)>,
    /// `(tag, asset, side deleted on)`; a local one went to the release trash.
    pub assets_deleted: Vec<(String, String, ReleaseSide)>,
    /// `(tag, asset)` changed on both sides, or present on both with
    /// different content and nothing linking them; nothing was written.
    pub asset_conflicts: Vec<(String, String)>,
    /// Assets left alone for a reason that is not a failure.
    pub assets_skipped: Vec<(String, String, AssetSkip)>,
    /// `(tag, asset)` not tried because an earlier failure is backing off.
    pub assets_backing_off: Vec<(String, String)>,
}

impl ReleaseReport {
    /// Records why `e` stops the pass, if it does: neither the forge's rate
    /// limit, an archived or deleted repo nor a changed mirror is a failure of the
    /// release it happened to.
    fn stopped_by(&mut self, e: &anyhow::Error) -> bool {
        if let Some(until) = rate_limit::limited_until(e) {
            self.postponed = Some(until);
        } else {
            match WritesRefused::of(e) {
                Some(WritesRefused::Archived) => self.archived = true,
                Some(WritesRefused::Deleted) => self.repo_deleted = true,
                Some(WritesRefused::MirrorChanged) => self.mirror_changed = true,
                Some(WritesRefused::Unread(_)) | None => {}
            }
        }
        self.stopped()
    }

    fn stopped(&self) -> bool {
        self.postponed.is_some() || self.archived || self.repo_deleted || self.mirror_changed
    }

    /// One line naming what did not sync, or `None`. Conflicts count, like
    /// a diverged ref does for the ref phase; skips and back-offs don't.
    pub fn failure_summary(&self) -> Option<String> {
        self.outcome().map(|(text, _)| text)
    }

    /// [`Self::failure_summary`] with the notice of one that is no failure.
    pub(crate) fn outcome(&self) -> Option<(String, Option<SyncNotice>)> {
        if let Some(unsupported) = &self.unsupported {
            return Some((unsupported.clone(), None));
        }
        if self.repo_deleted {
            return Some(WritesRefused::Deleted.outcome());
        }
        if self.archived {
            return Some(WritesRefused::Archived.outcome());
        }
        if self.mirror_changed {
            return Some(WritesRefused::MirrorChanged.outcome());
        }
        if let Some((tag, error)) = self.errors.first() {
            let more = match self.errors.len() {
                1 => String::new(),
                n => format!(" (and {} more release(s) failed)", n - 1),
            };
            return Some((format!("release {tag}: {error}{more}"), None));
        }
        if let Some(until) = self.postponed {
            let text = format!("release sync postponed: {}", forge::ForgeError::RateLimited { until });
            return Some((text, Some(SyncNotice::rate_limited(until))));
        }
        if let Some(blocked) = &self.deletions_blocked {
            return Some((blocked.clone(), self.deletions_notice.clone()));
        }
        if !self.conflicts.is_empty() {
            let text = format!(
                "release(s) changed on both sides since the last sync: {}",
                self.conflicts.join(", ")
            );
            let releases = self.conflicts.iter().cloned().collect();
            return Some((text, Some(SyncNotice::ReleaseConflicts { releases })));
        }
        if !self.asset_conflicts.is_empty() {
            let named: Vec<String> = self
                .asset_conflicts
                .iter()
                .map(|(tag, name)| format!("{tag} {name}"))
                .collect();
            let text = format!(
                "release asset(s) changed on both sides since the last sync: {}",
                named.join(", ")
            );
            let assets = named.into_iter().collect();
            return Some((text, Some(SyncNotice::AssetConflicts { assets })));
        }
        None
    }
}

/// Where this mirror's asset downloads may be redirected: the public
/// internet, plus the forge's own address when the operator allowed the
/// mirror's host as an IP literal (`mirror_extra_hosts`, checked before
/// this runs), plus the ranges `[mirrors.forges.<host>]` declares for this
/// very host, never another forge's. Such a forge, a GitHub
/// Enterprise Server on a private network say, serves its asset bytes from
/// that same machine, which the server already reaches with the mirror's
/// token; a redirect there carries none. Any other private address stays
/// refused unless the operator listed its range.
fn asset_redirects(remote_url: &str, trust: &AssetTrust) -> forge::RedirectPolicy {
    let host = crate::validate::mirror_host(remote_url).unwrap_or_default();
    let own = host
        .parse::<std::net::IpAddr>()
        .ok()
        .and_then(|ip| ip.to_string().parse::<forge::Cidr>().ok());
    let cidrs = own.into_iter().chain(trust.for_host(&host).iter().copied()).collect();
    forge::RedirectPolicy::new(std::sync::Arc::new(forge::SystemResolver), cidrs)
}

/// One release pass for `mirror`. It goes by the stored record, read again
/// here because the ref phase that ran just before updated which tags are in
/// sync, and does nothing if releases or the mirror were turned off since.
///
/// A provider without a release client (`Other`) is [`ReleaseReport::unsupported`], not an `Err`, so the
/// phases around it still run. A release that fails is recorded on its
/// link and retried with a growing back-off by later sweeps; a
/// [`SyncTrigger::Manual`] run retries it at once. A rate limit an earlier run
/// hit postpones every run but a manual one until it ends, with no request sent.
///
/// Release deletions share the mirror's per-run deletion cap with the ref
/// phase: `deletions_spent` is how many deletions that phase applied in the
/// same run, `u32::MAX` when it is unknown (the ref phase failed), which
/// leaves none for releases.
///
/// # Errors
///
/// `trigger` is [`SyncTrigger::PreServe`]; the host allowlist no longer
/// allows the mirror's host; the mirror is gone; the bucket or the forge's
/// release list fails (a rate limit on the list is
/// [`ReleaseReport::postponed`] instead).
pub async fn sync_releases_once(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    trigger: SyncTrigger,
    deletions_spent: u32,
) -> Result<ReleaseReport> {
    if !trigger.may_change_history_or_delete() {
        bail!("releases are never synced before serving a request");
    }
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.latest_backend().as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(&mirror.remote_url, &crate::validate::effective_allowed_hosts(&settings))?;
    let (fresh, _etag) =
        access::get_external_mirror(ctx.latest_backend().as_ref(), &ctx.cipher, &resolved.uid, &mirror.id).await?;
    let Some(stored) = fresh else {
        bail!("no such external mirror: {}", mirror.id);
    };
    if (mirror.sync_releases && !stored.sync_releases) || (mirror.enabled && !stored.enabled) {
        return Ok(ReleaseReport {
            mirror_changed: true,
            ..ReleaseReport::default()
        });
    }
    if let Some(until) = rate_limit::standing(&stored, trigger) {
        return Ok(ReleaseReport {
            postponed: Some(until),
            ..ReleaseReport::default()
        });
    }
    let writes = MirrorWrites {
        ctx,
        resolved,
        mirror: &stored,
    };
    let Some(api) = release_api(ctx, &stored)?.map(|api| WhileWritable { writes, api }) else {
        return Ok(ReleaseReport {
            unsupported: Some("releases are not supported by this provider".to_string()),
            ..ReleaseReport::default()
        });
    };
    let report = pass::run(ctx, resolved, &stored, &api, trigger, deletions_spent).await?;
    rate_limit::remember(ctx, &resolved.uid, mirror, report.postponed).await;
    Ok(report)
}

/// The client for `mirror`'s forge, `None` for a provider with no release API.
fn release_api(ctx: &AppContext, mirror: &ExternalMirror) -> Result<Option<Box<dyn ReleaseApi>>> {
    let (url, token) = (mirror.remote_url.as_str(), mirror.token.expose());
    let redirects = || asset_redirects(url, &ctx.mirror_asset_trust);
    Ok(Some(match mirror.provider {
        ExternalMirrorProvider::GitHub => {
            Box::new(forge::github::GitHubForge::new(url, token)?.with_asset_redirects(redirects()))
        }
        ExternalMirrorProvider::Codeberg => {
            Box::new(forge::codeberg::CodebergForge::new(url, token)?.with_asset_redirects(redirects()))
        }
        ExternalMirrorProvider::GitLab => Box::new(forge::gitlab::GitLabForge::new(url, token)?),
        ExternalMirrorProvider::Other => return Ok(None),
    }))
}

/// What a mirror's next sweep would do with the releases and assets deleted
/// on one side, as both sides are now. With `blocked` set it does neither.
#[derive(Debug, Default, PartialEq)]
pub struct ReleaseDeletionPreview {
    /// Deleted: found under `Auto`, or already approved.
    pub delete: Vec<ReleaseDeletion>,
    /// Waiting in the queue for a user.
    pub queue: Vec<ReleaseDeletion>,
    pub blocked: Option<ReleaseDeletionBlock>,
}

/// [`ReleaseDeletionPreview`] of `mirror`, whose host the caller checked
/// against the allowlist. Empty when it doesn't sync releases or has its
/// deletions off, without asking the forge anything; otherwise one release
/// listing. Writes nothing.
///
/// # Errors
///
/// The bucket or the forge's release list fails; the text carries no token.
pub(crate) async fn preview_deletions(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    spent: u32,
    queue: &[PendingDeletion],
) -> Result<ReleaseDeletionPreview> {
    if !mirror.sync_releases || mirror.deletions == RefDeletionMode::Off {
        return Ok(ReleaseDeletionPreview::default());
    }
    let Some(api) = release_api(ctx, mirror)? else {
        return Ok(ReleaseDeletionPreview::default());
    };
    pass::preview(ctx, resolved, mirror, api.as_ref(), spent, queue)
        .await
        .map_err(|e| anyhow::anyhow!(pass::redact(mirror, &e)))
}
