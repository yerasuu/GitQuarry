//! One tag's writes: the plan applied to the two sides, and the link it
//! leaves behind.

use super::super::ReleasePlan;
use super::super::ReleaseSide;
use super::local_fields;
use super::state::{Local, Remote};
use crate::access::ExternalMirror;
use crate::archived::MirrorWrites;
use crate::release_link::{self, ExternalReleaseLink};
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_core::storage::Cas;
use gitquarry_forge_clients::{ReleaseApi, RemoteRelease};
use gitquarry_wire::without_contents;
use std::time::Duration;
use tracing::warn;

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

pub(in crate::releases) struct Target<'a> {
    pub(in crate::releases) ctx: &'a AppContext,
    pub(in crate::releases) resolved: &'a ResolvedRepo,
    pub(in crate::releases) mirror: &'a ExternalMirror,
    pub(in crate::releases) api: &'a dyn ReleaseApi,
    pub(in crate::releases) tag: &'a str,
}

impl Target<'_> {
    /// Asked right before each write to this repo, as `api` does before each one
    /// to the forge ([`crate::archived::WhileWritable`]).
    ///
    /// # Errors
    ///
    /// [`crate::archived::WritesRefused`], which ends the pass.
    pub(in crate::releases) async fn allow_local_write(&self) -> Result<()> {
        let writes = MirrorWrites {
            ctx: self.ctx,
            resolved: self.resolved,
            mirror: self.mirror,
        };
        Ok(writes.allowed().await?)
    }

    pub(super) async fn apply(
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
                self.allow_local_write().await?;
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
                meta.mark_edited();
                self.allow_local_write().await?;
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
                    &self.mirror.remote_key(),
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
    pub(in crate::releases) async fn reread_remote(&self, id: u64, planned: &str) -> Result<RemoteRelease> {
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
    pub(in crate::releases) async fn write_link(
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
            &self.mirror.remote_key(),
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
    pub(in crate::releases) async fn record_failure(&self, error: &str, now: u64) {
        let written = release_link::merge_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.resolved.uid,
            &self.mirror.remote_key(),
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
                error = %without_contents(&e),
                "couldn't record a release failure"
            );
        }
    }
}
