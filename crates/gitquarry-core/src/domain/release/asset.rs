use super::rejection::{RejectionKind, reject};
use super::{WRITE_ATTEMPTS, msg, release_not_found, require_unarchived};
use crate::app::{AppContext, ResolvedRepo};
use crate::git;
use crate::owner_quota::{self, HeldRoom, OverQuota};
use crate::storage::remote::{AccessLost, AssetMeta, ReleaseMeta, Remote, unique_asset_object};
use crate::storage::{Cas, cas_retry_backoff};
use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use futures::stream;
use gitquarry_wire::hex;
use gitquarry_wire::time::now_stamp;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use tempfile::{TempDir, TempPath};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::warn;

/// Most bytes one asset holds, whoever uploads it. A disk-fill guard on the
/// scratch file an upload streams into before it reaches the bucket, not a
/// policy knob: no setting raises it.
pub const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// An upload on its way to a scratch file: hashed and counted as it
/// arrives, refused past [`MAX_ASSET_BYTES`], never held in memory whole.
/// The file is deleted when this, or the [`SpooledAsset`] it becomes, is
/// dropped.
pub struct Spool {
    file: tokio::fs::File,
    path: TempPath,
    hasher: Sha256,
    size: u64,
    locale: gitquarry_i18n::Locale,
}

/// A whole upload on disk, ready for [`add_asset`].
pub struct SpooledAsset {
    pub path: TempPath,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: String,
}

impl Spool {
    /// # Errors
    ///
    /// Creating the scratch file failed.
    pub fn new(locale: gitquarry_i18n::Locale) -> Result<Spool> {
        let (file, path) = tempfile::Builder::new()
            .prefix(".gitquarry-asset-")
            .tempfile()
            .map_err(|e| anyhow::anyhow!("{}", msg::creating_temp_file(locale, e)))?
            .into_parts();
        Ok(Spool {
            file: tokio::fs::File::from_std(file),
            path,
            hasher: Sha256::new(),
            size: 0,
            locale,
        })
    }

    /// Appends `chunk`.
    ///
    /// # Errors
    ///
    /// [`RejectionKind::TooLarge`] once the upload passes
    /// [`MAX_ASSET_BYTES`], with nothing of `chunk` written; a write
    /// failure otherwise.
    pub async fn push(&mut self, chunk: &[u8]) -> Result<()> {
        self.size += chunk.len() as u64;
        if self.size > MAX_ASSET_BYTES {
            return Err(reject(
                RejectionKind::TooLarge,
                msg::asset_too_large(self.locale, MAX_ASSET_BYTES),
            ));
        }
        self.hasher.update(chunk);
        self.file.write_all(chunk).await?;
        Ok(())
    }

    /// # Errors
    ///
    /// Flushing the scratch file failed.
    pub async fn finish(mut self) -> Result<SpooledAsset> {
        self.file.flush().await?;
        Ok(SpooledAsset {
            path: self.path,
            size: self.size,
            sha256: hex::encode(&self.hasher.finalize()),
        })
    }
}

/// What [`add_asset`] attaches. Bundled so it doesn't cross clippy's
/// `too_many_arguments`.
pub struct NewAsset<'a> {
    pub tag: &'a str,
    pub filename: &'a str,
    pub source: &'a Path,
    pub size: u64,
    pub sha256: &'a str,
    pub uploaded_by: &'a str,
    /// Ascii-armored detached OpenPGP signature over `source`'s bytes, if
    /// the uploader attached one — see [`AssetMeta::signature`]'s own doc
    /// comment for why this is checked once, here, rather than at render
    /// time.
    pub signature: Option<&'a str>,
    pub locale: gitquarry_i18n::Locale,
}

/// The release of `tag` and its etag, if an asset named `filename` could
/// be attached to it now, writing nothing.
///
/// # Errors
///
/// [`RejectionKind::Archived`] if the repo is archived,
/// [`RejectionKind::NotFound`] if `tag` has no release,
/// [`RejectionKind::AlreadyExists`] if it already has an asset by that
/// name.
pub async fn check_new_asset(
    resolved: &ResolvedRepo,
    tag: &str,
    filename: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(ReleaseMeta, String)> {
    require_unarchived(resolved, locale).await?;
    release_without(resolved, tag, filename, locale).await
}

/// Asked past the cache: whoever deleted the repo may be another process.
async fn require_undeleted(resolved: &ResolvedRepo, repo_name: &str, locale: gitquarry_i18n::Locale) -> Result<()> {
    if resolved.remote.get_repo_config_uncached().await?.deleted_at.is_some() {
        return Err(reject(
            RejectionKind::NotFound,
            gitquarry_i18n::shared::repo::repo_is_deleted(locale, repo_name),
        ));
    }
    Ok(())
}

/// [`check_new_asset`] on a repo that may be archived.
async fn release_without(
    resolved: &ResolvedRepo,
    tag: &str,
    filename: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(ReleaseMeta, String)> {
    let (release, etag) = resolved.remote.get_release(tag).await?;
    let Some(etag) = etag else {
        return Err(release_not_found(tag, locale));
    };
    if release.assets.iter().any(|a| a.filename == filename) {
        return Err(reject(
            RejectionKind::AlreadyExists,
            msg::asset_already_exists(locale, filename),
        ));
    }
    Ok((release, etag))
}

/// Refuses an asset of `size` bytes when the repo's owner has a storage
/// quota and the asset would not fit in what is left of it. Unlike the
/// "already over" gate pushes get (`auth::access::check_quota`), the size is
/// known before anything is stored, so it is weighed as the mirror's asset
/// sync weighs it. An empty asset, a repo with no owner, or an owner with no
/// limit always passes.
///
/// Holds nothing, so only for refusing early or previewing: what stores the
/// asset takes [`hold_asset_room`] first.
///
/// # Errors
///
/// [`RejectionKind::OverQuota`]; a storage failure reading the config, the
/// limit or the usage otherwise.
pub async fn check_asset_quota(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    size: u64,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    if size == 0 {
        return Ok(());
    }
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let Some(owner) = config.owner else {
        return Ok(());
    };
    let backend = ctx.backend();
    let Some(limit) = crate::auth::access::quota_limit(backend.as_ref(), &ctx.cipher, &owner).await? else {
        return Ok(());
    };
    let used = crate::storage::settings::sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, &owner).await?;
    if used.saturating_add(size) > limit {
        return Err(reject(
            RejectionKind::OverQuota,
            msg::asset_over_quota(locale, size, used, limit),
        ));
    }
    Ok(())
}

/// Room for `size` bytes of new assets in the quota of the repo's owner,
/// `None` if nothing limits it. Weighed as [`check_asset_quota`] does, plus
/// what other uploads and copies to that owner are storing, so that several at
/// once can't each take the same room. Keep it until [`add_asset`] returned.
///
/// # Errors
///
/// As [`check_asset_quota`].
pub async fn hold_asset_room<'a>(
    ctx: &'a AppContext,
    resolved: &ResolvedRepo,
    size: u64,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<HeldRoom<'a>>> {
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let Some(owner) = config.owner else {
        return Ok(None);
    };
    owner_quota::hold_room(ctx, &owner, std::future::ready(Ok(size)))
        .await
        .map_err(|e| match e.downcast_ref::<OverQuota>() {
            Some(over) => reject(
                RejectionKind::OverQuota,
                msg::asset_over_quota(locale, size, over.used, over.limit),
            ),
            None => e,
        })
}

/// Uploads `source`'s bytes (streaming, via
/// [`crate::storage::remote::Remote::upload_asset`]) then registers the
/// metadata via CAS. Refused as [`check_new_asset`] refuses: replacing an
/// asset takes an explicit [`remove_asset`] then a re-upload, so there's
/// never an ambiguous "did this overwrite or orphan the old bytes" question.
/// The quota is the caller's to check: [`hold_asset_room`].
///
/// The bytes go to a fresh [`unique_asset_object`] name recorded in the
/// metadata, never to a key derived from `filename`, since the
/// duplicate-filename guard runs before the CAS: two concurrent uploads of
/// one filename both pass it, and with a shared key the CAS loser's bytes
/// would land under the winner's sha256/signature. If the CAS conflicts,
/// the just-uploaded object is deleted — safe because nothing else can
/// reference that name.
///
/// A lost CAS re-reads the release and appends to it again, up to
/// [`WRITE_ATTEMPTS`] times, reusing the bytes already uploaded: adding an
/// asset only touches its own entry, so another writer's change (the
/// source-archive task a create spawns, or a concurrent upload) is no
/// reason to refuse it. `Cas::Conflict` only once every attempt lost; the
/// caller surfaces that as "reload and retry".
pub async fn add_asset(ctx: &AppContext, resolved: &ResolvedRepo, asset: NewAsset<'_>) -> Result<Cas> {
    let (tag, filename, locale) = (asset.tag, asset.filename, asset.locale);
    attach(ctx, resolved, asset, || {
        check_new_asset(resolved, tag, filename, locale)
    })
    .await
}

/// [`add_asset`], with `current` to read the release that takes the asset, or
/// refuse it, before each attempt.
async fn attach<F>(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    asset: NewAsset<'_>,
    current: impl Fn() -> F,
) -> Result<Cas>
where
    F: Future<Output = Result<(ReleaseMeta, String)>>,
{
    let NewAsset {
        tag,
        filename,
        source,
        size,
        sha256,
        uploaded_by,
        signature,
        locale: _,
    } = asset;
    let (mut release, mut etag) = current().await?;
    let signature_verified = match signature {
        Some(sig) => {
            let (uploader, _etag) =
                crate::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, uploaded_by).await?;
            let keys: Vec<String> = uploader
                .map(|u| u.gpg_keys.into_iter().map(|k| k.armored).collect())
                .unwrap_or_default();
            let data = tokio::fs::read(source)
                .await
                .context("reading asset bytes to verify its signature")?;
            gitquarry_gpg::verify_detached_signature(&data, sig, &keys).await?
        }
        None => false,
    };
    let object = unique_asset_object(filename);
    resolved.remote.upload_asset(tag, &object, source).await?;
    release.assets.push(AssetMeta {
        filename: filename.to_string(),
        size,
        sha256: sha256.to_string(),
        uploaded_at: now_stamp(),
        uploaded_by: uploaded_by.to_string(),
        signature: signature.map(str::to_string),
        signature_verified,
        object: Some(object.clone()),
    });
    for attempt in 1..=WRITE_ATTEMPTS {
        // Only a definite conflict or a refusal proves the metadata never names
        // `object`; any other `Err` may have landed anyway (e.g. a timeout after
        // the write), so deleting then could strip bytes from a listed asset.
        match resolved.remote.put_release(&release, Some(&etag)).await {
            Ok(Cas::Ok) => return Ok(Cas::Ok),
            Ok(Cas::Conflict) => {}
            Err(e) => {
                if AccessLost::of(&e).is_some() {
                    let _ = resolved.remote.delete_asset(tag, &object).await;
                }
                return Err(e);
            }
        }
        if attempt == WRITE_ATTEMPTS {
            break;
        }
        cas_retry_backoff(attempt).await;
        let (mut fresh, fresh_etag) = match current().await {
            Ok(fresh) => fresh,
            Err(e) => {
                // Refused already, and `delete_asset` logs what stays.
                let _ = resolved.remote.delete_asset(tag, &object).await;
                return Err(e);
            }
        };
        fresh.assets.extend(release.assets.pop());
        (release, etag) = (fresh, fresh_etag);
    }
    let _ = resolved.remote.delete_asset(tag, &object).await;
    Ok(Cas::Conflict)
}

/// The asset `filename` of the release of `tag`, writing nothing.
///
/// # Errors
///
/// [`RejectionKind::NotFound`] if `tag` has no release or the release no
/// such asset.
pub async fn find_asset(
    resolved: &ResolvedRepo,
    tag: &str,
    filename: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<AssetMeta> {
    let (release, etag) = resolved.remote.get_release(tag).await?;
    if etag.is_none() {
        return Err(release_not_found(tag, locale));
    }
    release
        .assets
        .into_iter()
        .find(|a| a.filename == filename)
        .ok_or_else(|| reject(RejectionKind::NotFound, msg::asset_not_found(locale, filename)))
}

/// In the chain of an error of [`remove_asset`] that did take the asset out of
/// its release: only its bytes are still in the bucket. Look for it with
/// `anyhow::Error::is`, to tell it from an asset that wasn't removed.
#[derive(Debug)]
pub struct AssetBytesKept;

impl std::fmt::Display for AssetBytesKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the asset was removed, but its bytes are still in the bucket")
    }
}

/// Removes the asset from the release's metadata first (CAS); only once
/// that's confirmed does it delete the underlying blob — so a lost CAS race
/// never deletes bytes a concurrently-still-live release version still
/// references (same ordering
/// [`crate::storage::remote::Remote::delete_pack`]'s doc comment
/// describes). A blob the release's trash also lists stays, for its restore.
/// Refused on an archived repo and as [`find_asset`] refuses, checked again on each of
/// up to [`WRITE_ATTEMPTS`] re-reads after a lost CAS, as [`add_asset`]
/// retries.
///
/// # Errors
///
/// The refusals above, or the release couldn't be read or written, with
/// nothing removed; or [`AssetBytesKept`], with the asset out of the release.
pub async fn remove_asset(
    resolved: &ResolvedRepo,
    tag: &str,
    filename: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    require_unarchived(resolved, locale).await?;
    for attempt in 1..=WRITE_ATTEMPTS {
        let (mut release, etag) = resolved.remote.get_release(tag).await?;
        if etag.is_none() {
            return Err(release_not_found(tag, locale));
        }
        let Some(index) = release.assets.iter().position(|a| a.filename == filename) else {
            return Err(reject(RejectionKind::NotFound, msg::asset_not_found(locale, filename)));
        };
        let removed = release.assets.remove(index);
        if resolved.remote.put_release(&release, etag.as_deref()).await? == Cas::Ok {
            resolved
                .remote
                .delete_untrashed_asset(tag, removed.object_name())
                .await
                .context(AssetBytesKept)?;
            return Ok(Cas::Ok);
        }
        if attempt < WRITE_ATTEMPTS {
            cas_retry_backoff(attempt).await;
        }
    }
    Ok(Cas::Conflict)
}

/// One asset's plaintext on a scratch file, ready to stream back. The
/// scratch directory goes once [`Self::into_body`]'s stream is read to the
/// end or dropped.
pub struct AssetDownload {
    /// Of the plaintext; the backend only knows the sealed object's, which
    /// includes the envelope.
    pub len: u64,
    pub content_type: &'static str,
    file: tokio::fs::File,
    dir: TempDir,
}

impl AssetDownload {
    pub fn into_body(self) -> Body {
        const CHUNK_LEN: usize = 64 * 1024;
        let chunks = stream::try_unfold(
            (self.file, self.dir, vec![0u8; CHUNK_LEN]),
            |(mut file, dir, mut buf)| async move {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    drop(dir);
                    return Ok::<_, std::io::Error>(None);
                }
                Ok(Some((Bytes::copy_from_slice(&buf[..n]), (file, dir, buf))))
            },
        );
        Body::from_stream(chunks)
    }
}

/// Downloads (decrypts) the asset `filename` of the release of `tag` to a
/// scratch file. A draft's assets exist only `with_drafts`, as the draft
/// itself does for [`super::get`]; `filename` must have passed
/// `validate::validate_asset_filename`.
///
/// # Errors
///
/// [`RejectionKind::NotFound`] for a missing or hidden release or asset;
/// a storage failure otherwise.
pub async fn download_asset(
    remote: &Remote,
    tag: &str,
    filename: &str,
    with_drafts: bool,
    locale: gitquarry_i18n::Locale,
) -> Result<AssetDownload> {
    let (release, etag) = remote.get_release(tag).await?;
    let asset = release.assets.iter().find(|a| a.filename == filename);
    let Some(asset) = asset.filter(|_| etag.is_some() && (with_drafts || !release.is_draft)) else {
        return Err(reject(
            RejectionKind::NotFound,
            msg::no_asset_on_release(locale, filename, tag),
        ));
    };

    let dir = tempfile::tempdir().context(msg::creating_temp_dir_for_asset(locale))?;
    let path = dir.path().join(filename);
    remote.download_asset(tag, asset.object_name(), &path).await?;
    let len = tokio::fs::metadata(&path).await?.len();
    let file = tokio::fs::File::open(&path).await?;
    Ok(AssetDownload {
        len,
        content_type: crate::validate::guess_content_type(filename),
        file,
        dir,
    })
}

/// The two source archives, generated and uploaded once — every future
/// download serves these exact stored bytes ([`add_asset`] uploads them to
/// S3 like any other asset), never a fresh `git archive` run per request.
/// Meant to run detached from the request that created the release (see
/// [`spawn_source_archives`]), so failures here have no requester left to
/// report to; the release itself already exists either way, just without
/// these two assets, same as if nobody had ever uploaded them.
///
/// An archived repo gets them too: it was live when the release was published,
/// and they are part of it.
///
/// `tar.gz` and `zip` come from one `git archive` decode via
/// [`git::browse::archive_pair`], not two — `git` only ever walks this tree
/// and decompresses its blobs once, with the zip re-derived in-process from
/// what that single decode already produced, instead of paying for a second
/// full tree walk just to get the other format.
///
/// A repo deleted meanwhile gets none: that is asked again before each upload.
///
/// The mirror's lock is held shared until both are made: a sync deletes the
/// packs a repack took out of the bucket, and git can't read a pack that goes
/// while it runs. A push to the repo waits for that long, as it does behind a
/// clone; the uploads come after.
pub async fn generate_source_archives(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    repo_name: &str,
    tag: &str,
    uploaded_by: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    require_undeleted(resolved, repo_name, locale).await?;
    let mirror = ctx.open_mirror_read(resolved).await?;
    let (tar_gz, zip) = git::browse::archive_pair(&mirror.path, tag).await?;
    drop(mirror);
    let _room = hold_asset_room(ctx, resolved, (tar_gz.len() + zip.len()) as u64, locale).await?;

    for (fmt, bytes) in [("tar.gz", tar_gz), ("zip", zip)] {
        let sha256 = hex::encode(&Sha256::digest(&bytes));
        let size = bytes.len() as u64;
        let filename = git::browse::archive_filename(repo_name, tag, fmt);
        let tmp = tempfile::Builder::new()
            .prefix(".gitquarry-release-src-")
            .tempfile()?
            .into_temp_path();
        tokio::fs::write(&tmp, &bytes).await?;
        let asset = NewAsset {
            tag,
            filename: &filename,
            source: &tmp,
            size,
            sha256: &sha256,
            uploaded_by,
            signature: None,
            locale,
        };
        let added = attach(ctx, resolved, asset, async || {
            require_undeleted(resolved, repo_name, locale).await?;
            release_without(resolved, tag, &filename, locale).await
        })
        .await?;
        if added == Cas::Conflict {
            anyhow::bail!("{filename} wasn't added to the release, which kept changing");
        }
    }
    Ok(())
}

/// Runs [`generate_source_archives`] detached, logging a failure. Opening
/// the mirror, the archive decode and two uploads are the slow part of
/// creating a release and nothing the requester needs to wait on, so the
/// create answers right away; the two assets appear once this finishes.
pub fn spawn_source_archives(
    ctx: &Arc<AppContext>,
    resolved: &ResolvedRepo,
    repo_name: &str,
    tag: &str,
    uploaded_by: &str,
    locale: gitquarry_i18n::Locale,
) {
    let resolved = ResolvedRepo {
        uid: resolved.uid.clone(),
        // Whoever made the release may go: these files are the server's own.
        remote: resolved.remote.unguarded(),
    };
    let (repo_name, tag, uploaded_by) = (repo_name.to_string(), tag.to_string(), uploaded_by.to_string());
    let owned = Arc::clone(ctx);
    ctx.shutdown.spawn(async move {
        if let Err(e) = generate_source_archives(&owned, &resolved, &repo_name, &tag, &uploaded_by, locale).await {
            warn!(repo = %repo_name, tag = %tag, error = %e, "release source archives failed");
        }
    });
}
