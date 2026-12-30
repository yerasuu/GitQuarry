//! Moving one asset's bytes, and the link entry that records it.

use super::{AssetPass, AssetSkip, LocalAsset, LocalSource, Outcome, retry_delay, synced_entry};
use crate::release_link::{self, ExternalReleaseAsset};
use crate::releases::ReleaseSide;
use crate::releases::pass::Target;
use anyhow::{Context, Result, bail};
use gitquarry_core::domain::release::{self, Rejection, RejectionKind};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::TrashCause;
use gitquarry_forge_clients::{AssetError, DeleteOutcome, MAX_ASSET_BYTES, RemoteAsset, check_asset_name};
use gitquarry_wire::without_contents;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::{AsyncRead, AsyncReadExt};
use tracing::warn;

/// What [`upload`] needs to know about the forge's release.
pub(super) struct Upload {
    pub(super) release_id: u64,
    /// The forge asset the upload supersedes, deleted first: both forges
    /// refuse a second asset of one name.
    pub(super) replace: Option<u64>,
    /// Half-created assets of this name a failed upload left behind.
    pub(super) starters: Vec<u64>,
    /// The release already holds [`super::MAX_ASSETS_PER_RELEASE`] assets.
    pub(super) full: bool,
}

/// Pushes `local` to the forge's release, sent once: a streamed body can't
/// be replayed, and a failure is retried by a later pass after its back-off.
/// The bytes are checked against the recorded sha256 before anything is
/// sent, so a corrupt or swapped object never reaches the forge.
pub(super) async fn upload(
    target: &Target<'_>,
    pass: &mut AssetPass,
    local: &LocalAsset,
    upload: Upload,
) -> Result<Outcome> {
    let name = local.name.as_str();
    if local.size > MAX_ASSET_BYTES {
        return Ok(Outcome::Skipped(AssetSkip::TooLarge));
    }
    if check_asset_name(name).is_err() {
        return Ok(Outcome::Skipped(AssetSkip::InvalidName));
    }
    if upload.full {
        return Ok(Outcome::Skipped(AssetSkip::TooMany));
    }
    if !pass.take(local.size) {
        return Ok(Outcome::Skipped(AssetSkip::Deferred));
    }
    // Plaintext of a sealed asset, in a directory only this process reads,
    // gone when `_scratch` drops.
    let (source, _scratch): (Box<dyn AsyncRead + Send + Unpin>, _) = match &local.source {
        LocalSource::Stored { object } => {
            let dir = tempfile::tempdir().context("creating a scratch directory for a release asset")?;
            let path = dir.path().join("asset");
            target
                .resolved
                .remote
                .download_asset(target.tag, object, &path)
                .await
                .with_context(|| format!("reading the local asset {name}"))?;
            let (sha256, size) = hash_file(&path).await?;
            if sha256 != local.sha256 || size != local.size {
                bail!("the local asset {name} does not match the sha256 and size recorded for it; not uploaded");
            }
            let file = tokio::fs::File::open(&path)
                .await
                .with_context(|| format!("opening the local asset {name}"))?;
            (Box::new(file), Some(dir))
        }
        LocalSource::Signature { text } => (Box::new(std::io::Cursor::new(text.clone().into_bytes())), None),
    };

    for id in upload.replace.iter().chain(&upload.starters) {
        pass.wrote_forge = true;
        let deleted = match target.api.delete_asset(*id).await {
            Ok(deleted) => deleted,
            Err(e) => {
                if upload.replace.is_some_and(|replaced| replaced != *id) {
                    forget_after_failed_replace(target, name).await;
                }
                return Err(e);
            }
        };
        if deleted == DeleteOutcome::Immutable {
            return Ok(Outcome::Skipped(AssetSkip::Immutable));
        }
    }
    pass.wrote_forge = true;
    let sent = target
        .api
        .upload_asset(upload.release_id, name, source, local.size)
        .await;
    let sent = match sent {
        Ok(sent) => sent,
        // Nothing was stored, so there is nothing to clean up. The entry of a
        // replaced asset still goes, as after any failed replacement.
        Err(e) if matches!(e.downcast_ref::<AssetError>(), Some(AssetError::Immutable)) => {
            if upload.replace.is_some() {
                forget_after_failed_replace(target, name).await;
            }
            return Ok(Outcome::Skipped(AssetSkip::Immutable));
        }
        Err(e) => {
            clean_failed_upload(target, upload.release_id, name, local.size, &e).await;
            if upload.replace.is_some() {
                forget_after_failed_replace(target, name).await;
            }
            return Err(e.context(format!("uploading the asset {name}")));
        }
    };
    target
        .put_asset_entry(name, Some(synced_entry(sent.id, &local.sha256, local.size)))
        .await?;
    Ok(Outcome::Synced(Some(ReleaseSide::Remote)))
}

/// Deletes what a failed upload of `name` may have left on the forge: an
/// asset not in the `uploaded` state, the one whose digest did not match
/// what was sent, or one of the wrong size. Another asset of that name,
/// whole and of the right size, is someone else's upload and stays.
/// Logged, not returned: the upload's own error is the outcome, and a
/// leftover is deleted before the next attempt anyway.
async fn clean_failed_upload(target: &Target<'_>, release_id: u64, name: &str, size: u64, error: &anyhow::Error) {
    let mismatched = error
        .chain()
        .find_map(|cause| match cause.downcast_ref::<AssetError>() {
            Some(AssetError::DigestMismatch { asset_id, .. }) => Some(*asset_id),
            _ => None,
        });
    let leftovers: Vec<u64> = match target.api.get_release(release_id).await {
        Ok(Some(release)) => release
            .assets
            .iter()
            .filter(|a| a.name == name)
            .filter(|a| a.state != super::UPLOADED || Some(a.id) == mismatched || a.size != size)
            .map(|a| a.id)
            .collect(),
        Ok(None) => return,
        Err(e) => {
            warn!(repo = %target.resolved.uid, mirror = %target.mirror.id, tag = target.tag, asset = name, error = %super::redact(target.mirror, &e), "couldn't list the release to clean a failed upload");
            return;
        }
    };
    for id in leftovers {
        if let Err(e) = target.api.delete_asset(id).await {
            warn!(repo = %target.resolved.uid, mirror = %target.mirror.id, tag = target.tag, asset = name, error = %super::redact(target.mirror, &e), "couldn't delete what a failed upload left");
        }
    }
}

/// Drops `name`'s entry once a replacement removed one side's copy and
/// then failed to write the other: left in place, the next pass would read
/// the missing copy as a deletion and delete the side that still has it,
/// where without the entry it copies that side over again.
async fn forget_after_failed_replace(target: &Target<'_>, name: &str) {
    if let Err(e) = target.put_asset_entry(name, None).await {
        warn!(repo = %target.resolved.uid, mirror = %target.mirror.id, tag = target.tag, asset = name, error = %without_contents(&e), "couldn't drop the entry of a failed asset replacement");
    }
}

/// Pulls the forge's `remote` into the local release, replacing `replaced`
/// when it is given. The bytes land in a private scratch file first, where
/// the forge's digest and size are checked and the owner's quota is
/// weighed against the real size; only then is anything stored.
pub(super) async fn download(
    target: &Target<'_>,
    pass: &mut AssetPass,
    remote: &RemoteAsset,
    replaced: Option<&LocalAsset>,
) -> Result<Outcome> {
    let name = remote.name.as_str();
    if remote.size > MAX_ASSET_BYTES {
        return Ok(Outcome::Skipped(AssetSkip::TooLarge));
    }
    if !pass.quota_allows(target, remote.size).await? {
        return Ok(Outcome::Skipped(AssetSkip::OverQuota));
    }
    if !pass.take(remote.size) {
        return Ok(Outcome::Skipped(AssetSkip::Deferred));
    }
    let fetched = target
        .api
        .download_asset(remote, &pass.scratch)
        .await
        .with_context(|| format!("downloading the asset {name}"))?;
    // The pass's own count misses what else is being stored for the owner.
    let held = release::hold_asset_room(
        target.ctx,
        target.resolved,
        fetched.size,
        gitquarry_i18n::Locale::DEFAULT,
    )
    .await;
    let _room = match held {
        Ok(room) => room,
        Err(e) if release::Rejection::of(&e).is_some_and(|r| r.kind() == release::RejectionKind::OverQuota) => {
            return Ok(Outcome::Skipped(AssetSkip::OverQuota));
        }
        Err(e) => return Err(e),
    };
    // Once for both writes: cut between them, a replacement would leave neither.
    target.allow_local_write().await?;
    let actor = format!("mirror:{}", target.mirror.id);
    if let Some(replaced) = replaced {
        let current = release::find_asset(target.resolved, target.tag, name, gitquarry_i18n::Locale::DEFAULT).await?;
        if current.sha256.to_ascii_lowercase() != replaced.sha256 {
            bail!("the asset {name} was replaced here during the sync; retried on the next pass");
        }
        let reason = format!("replaced by the forge's version on mirror {}", target.mirror.id);
        let cause = TrashCause {
            deleted_by: &actor,
            reason: &reason,
            origin: &actor,
        };
        target
            .resolved
            .remote
            .trash_asset_at(target.tag, name, &replaced.sha256, cause)
            .await
            .with_context(|| format!("moving the replaced asset {name} to the release trash"))?;
    }
    // Never with a signature: `add_asset` reads a signed file whole to
    // verify it, and an imported `.asc` is an ordinary asset (§9.3).
    let added = release::add_asset(
        target.ctx,
        target.resolved,
        release::NewAsset {
            tag: target.tag,
            filename: name,
            source: fetched.path(),
            size: fetched.size,
            sha256: &fetched.sha256,
            uploaded_by: &actor,
            signature: None,
            locale: gitquarry_i18n::Locale::DEFAULT,
        },
    )
    .await;
    let failed = match added {
        Ok(Cas::Ok) => None,
        Ok(Cas::Conflict) => Some(anyhow::anyhow!(
            "the release {} kept changing here during the sync",
            target.tag
        )),
        Err(e) if Rejection::of(&e).is_some_and(|r| r.kind() == RejectionKind::AlreadyExists) => Some(anyhow::anyhow!(
            "an asset named {name} was added here during the sync; retried on the next pass"
        )),
        Err(e) => Some(e),
    };
    if let Some(e) = failed {
        if replaced.is_some() {
            forget_after_failed_replace(target, name).await;
        }
        return Err(e);
    }
    pass.charge(fetched.size);
    target
        .put_asset_entry(name, Some(synced_entry(remote.id, &fetched.sha256, fetched.size)))
        .await?;
    Ok(Outcome::Synced(Some(ReleaseSide::Local)))
}

/// Both sides hold `name` with no entry and no forge digest: the forge's
/// bytes are fetched and hashed, never stored, to tell a match from a
/// conflict.
pub(super) async fn compare(
    target: &Target<'_>,
    pass: &mut AssetPass,
    local: &LocalAsset,
    remote: &RemoteAsset,
) -> Result<Outcome> {
    if remote.size != local.size {
        return Ok(Outcome::Conflict);
    }
    if remote.size > MAX_ASSET_BYTES {
        return Ok(Outcome::Skipped(AssetSkip::TooLarge));
    }
    if !pass.take(remote.size) {
        return Ok(Outcome::Skipped(AssetSkip::Deferred));
    }
    let fetched = target
        .api
        .download_asset(remote, &pass.scratch)
        .await
        .with_context(|| format!("downloading the asset {} to compare it", remote.name))?;
    if fetched.sha256 != local.sha256 {
        return Ok(Outcome::Conflict);
    }
    target
        .put_asset_entry(&local.name, Some(synced_entry(remote.id, &local.sha256, local.size)))
        .await?;
    Ok(Outcome::Synced(None))
}

/// Lower-case sha256 hex and length of a file, read in chunks.
async fn hash_file(path: &Path) -> Result<(String, u64)> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((hasher.finalize().iter().map(|b| format!("{b:02x}")).collect(), size))
}

impl Target<'_> {
    /// Writes `name`'s entry in this tag's link, or removes it for `None`.
    pub(in crate::releases) async fn put_asset_entry(
        &self,
        name: &str,
        entry: Option<ExternalReleaseAsset>,
    ) -> Result<()> {
        release_link::merge_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.resolved.uid,
            &self.mirror.remote_key(),
            self.tag,
            |link| match &entry {
                Some(entry) => {
                    link.assets.insert(name.to_string(), entry.clone());
                }
                None => {
                    link.assets.remove(name);
                }
            },
        )
        .await
    }

    /// Logged, not returned, like [`Target::record_failure`]: losing the
    /// bookkeeping only means the next sweep retries without waiting.
    pub(in crate::releases) async fn record_asset_failure(&self, name: &str, error: &str, now: u64) {
        let written = release_link::merge_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.resolved.uid,
            &self.mirror.remote_key(),
            self.tag,
            |link| {
                let entry = link.assets.entry(name.to_string()).or_default();
                entry.attempts = entry.attempts.saturating_add(1);
                entry.last_error = Some(error.to_string());
                entry.retry_after = now.saturating_add(retry_delay(entry.attempts).as_secs());
            },
        )
        .await;
        if let Err(e) = written {
            warn!(
                repo = %self.resolved.uid,
                mirror = %self.mirror.id,
                tag = self.tag,
                asset = name,
                error = %without_contents(&e),
                "couldn't record a release asset failure"
            );
        }
    }
}
