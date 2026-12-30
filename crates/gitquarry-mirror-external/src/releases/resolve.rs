//! A release changed on both sides, settled by the mirror's
//! `on_diverge.releases` level (§6.2). [`super::plan_release`] only ever
//! says `Conflict`; this module picks the side and overwrites the other.
//!
//! The losing version is kept in the link's
//! [`ExternalReleaseLink::overwritten`] before anything is written, and every
//! overwrite is audited as [`AUDIT_RELEASE_FORCE`]. A forge release is only
//! overwritten from a fresh listing (the pass never resolves after a 304) and
//! after reading it again by id, so a forge edit since the listing makes the
//! tag fail for this pass instead of being lost.

use super::ReleaseSide;
use super::pass::{Target, local_fields};
use crate::access::{ExternalMirror, OnDiverge};
use crate::conflict::MAX_FUTURE_SKEW;
use crate::divergence::Side;
use crate::release_link::{self, ExternalReleaseLink, MAX_OVERWRITTEN, OverwrittenRelease};
use anyhow::{Result, bail};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::ReleaseMeta;
use gitquarry_forge_clients::{ReleaseFields, RemoteRelease, stamp};
use gitquarry_wire::time::unix_secs;
use std::time::Duration;
use tracing::info;

/// Audit action for a release a conflict level overwrote, on either side,
/// with actor `mirror:<id>`.
pub const AUDIT_RELEASE_FORCE: &str = "mirror.release.force";

/// How far apart the two dates [`OnDiverge::NewestWins`] compares must be
/// for either to win. The forge's date comes from the forge's clock and this
/// repo's from this server's, and two clocks a few minutes apart would
/// otherwise decide a release created on both sides at about the same time.
pub const RELEASE_DATE_TOLERANCE: Duration = Duration::from_secs(10 * 60);

/// The side the mirror's level writes for a release changed on both sides,
/// or `None` to leave it a conflict: `Manual`, a direction that may not
/// write the losing side, or [`OnDiverge::NewestWins`] without a date it
/// trusts on each side.
///
/// [`OnDiverge::NewestWins`] compares the last edit on each side when both
/// record one: `ReleaseMeta::updated_at` here against the forge's
/// `updated_at` (only GitHub has it). Both sides changed since the link was
/// written, so each edit time is that of a change the other side has not
/// seen, whoever made the release. Otherwise it falls back to creation
/// dates: `ReleaseMeta::created_at` against the forge's `published_at`
/// (`created_at` for a draft), which says nothing when either side is a copy
/// a mirror made, as its date is when the copy was made, not when the
/// release was. A copy here is one whose `created_by` is a mirror; on the
/// forge, one this mirror pushed ([`ExternalReleaseLink::remote_is_copy`]).
///
/// Either pair is compared to the second, and decides nothing when the two
/// are [`RELEASE_DATE_TOLERANCE`] or less apart, or when either is unreadable
/// or more than [`MAX_FUTURE_SKEW`] ahead of `now`.
pub(super) fn written_side(
    mirror: &ExternalMirror,
    local: &ReleaseMeta,
    remote: &RemoteRelease,
    link: Option<&ExternalReleaseLink>,
    now: u64,
) -> Option<ReleaseSide> {
    let side = match mirror.on_diverge.releases {
        OnDiverge::Manual => return None,
        OnDiverge::LocalWins => ReleaseSide::Remote,
        OnDiverge::RemoteWins => ReleaseSide::Local,
        OnDiverge::NewestWins => {
            let latest = now.saturating_add(MAX_FUTURE_SKEW.as_secs());
            let trusted = |secs: u64| (secs > 0 && secs <= latest).then_some(secs);
            let parsed = |stamp: &str| {
                stamp::to_unix(stamp)
                    .and_then(|d| u64::try_from(d).ok())
                    .and_then(trusted)
            };
            let edited = (
                local.updated_at.and_then(trusted),
                remote.updated_at.as_deref().and_then(parsed),
            );
            let (l, r) = match edited {
                (Some(l), Some(r)) => (l, r),
                _ => {
                    let local_date = match local.created_by.starts_with("mirror:") {
                        true => None,
                        false => parsed(&local.created_at),
                    };
                    let pushed_here = link.is_some_and(|l| l.remote_is_copy && l.remote_id == remote.id.to_string());
                    let remote_date = match pushed_here {
                        true => None,
                        false => parsed(remote.published_at.as_deref().unwrap_or(&remote.created_at)),
                    };
                    (local_date?, remote_date?)
                }
            };
            if l.abs_diff(r) <= RELEASE_DATE_TOLERANCE.as_secs() {
                return None;
            }
            match l > r {
                true => ReleaseSide::Remote,
                false => ReleaseSide::Local,
            }
        }
    };
    let writable = match side {
        ReleaseSide::Remote => mirror.direction.allows_push(),
        ReleaseSide::Local => mirror.direction.allows_pull(),
    };
    writable.then_some(side)
}

impl Target<'_> {
    /// Overwrites the `written` side with the other one's fields, after
    /// keeping the version it replaces in the link. `meta` is the local
    /// release as read at `etag`, `remote` the forge's from a fresh listing.
    ///
    /// # Errors
    ///
    /// The side to overwrite changed since it was read (the forge's, read
    /// again by id; this repo's, by its etag), or any read or write fails.
    /// Nothing is overwritten then, though the link may already hold the
    /// version that was about to be: it is still current on its side.
    pub(super) async fn overwrite(
        &self,
        written: ReleaseSide,
        mut meta: ReleaseMeta,
        etag: &str,
        remote: &RemoteRelease,
    ) -> Result<()> {
        let tag = self.tag;
        let policy = self.mirror.on_diverge.releases;
        let overwritten_at = gitquarry_core::storage::audit::format_unix_secs(unix_secs());
        match written {
            ReleaseSide::Remote => {
                let current = self.reread_remote(remote.id, &remote.fields.digest()).await?;
                self.keep_overwritten(OverwrittenRelease {
                    side: Side::Remote,
                    remote_id: current.id.to_string(),
                    ..snapshot(&current.fields, overwritten_at, policy)
                })
                .await?;
                let fields = local_fields(&meta);
                let updated = self.api.update_release(current.id, &fields).await?;
                self.write_link(
                    updated.id,
                    fields.digest(),
                    updated.fields.digest(),
                    Some(updated.fields.draft),
                    false,
                )
                .await?;
            }
            ReleaseSide::Local => {
                self.allow_local_write().await?;
                self.keep_overwritten(snapshot(&local_fields(&meta), overwritten_at, policy))
                    .await?;
                let fields = &remote.fields;
                meta.title.clone_from(&fields.title);
                meta.notes.clone_from(&fields.notes);
                meta.is_draft = fields.draft;
                meta.is_prerelease = fields.prerelease;
                meta.mark_edited();
                if self.resolved.remote.put_release(&meta, Some(etag)).await? == Cas::Conflict {
                    bail!("the release {tag} was edited here during the sync; retried on the next pass");
                }
                self.write_link(remote.id, fields.digest(), fields.digest(), Some(fields.draft), false)
                    .await?;
            }
        }
        let (side, winner) = match written {
            ReleaseSide::Remote => ("remote", "local"),
            ReleaseSide::Local => ("local", "remote"),
        };
        let repo = super::pass::repo_name(self.resolved).await?;
        gitquarry_core::storage::audit::record(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &format!("mirror:{}", self.mirror.id),
            AUDIT_RELEASE_FORCE,
            &repo,
            Some(format!(
                "{}: release {tag} on {side} overwritten with the {winner} version (automatic: on divergence {}); \
                 the previous version is kept in the release link",
                self.mirror.id,
                policy.as_str()
            )),
        )
        .await;
        info!(repo = %self.resolved.uid, mirror = %self.mirror.id, tag, side, level = policy.as_str(), "resolved a release changed on both sides by its conflict level");
        Ok(())
    }

    /// Appends `version` to the link's history unless the newest entry is
    /// already it: a pass that failed after keeping it, retried, must not
    /// push the older versions out with copies of one.
    async fn keep_overwritten(&self, version: OverwrittenRelease) -> Result<()> {
        release_link::merge_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.resolved.uid,
            &self.mirror.remote_key(),
            self.tag,
            |link| {
                let same = |kept: &OverwrittenRelease| {
                    kept.side == version.side
                        && kept.title == version.title
                        && kept.notes == version.notes
                        && kept.draft == version.draft
                        && kept.prerelease == version.prerelease
                        && kept.remote_id == version.remote_id
                };
                if link.overwritten.last().is_some_and(same) {
                    return;
                }
                link.overwritten.push(version.clone());
                let excess = link.overwritten.len().saturating_sub(MAX_OVERWRITTEN);
                link.overwritten.drain(..excess);
            },
        )
        .await
    }
}

fn snapshot(fields: &ReleaseFields, overwritten_at: String, policy: OnDiverge) -> OverwrittenRelease {
    OverwrittenRelease {
        side: Side::Local,
        title: fields.title.clone(),
        notes: fields.notes.clone(),
        draft: fields.draft,
        prerelease: fields.prerelease,
        remote_id: String::new(),
        overwritten_at,
        policy,
    }
}
