//! Every mutation of a package/version goes through here — transport-
//! agnostic, `anyhow::Result`, no protocol-format (npm/raw) concerns; those
//! are later phases' adapters on top of this (`docs/artifacts-concept.md`
//! Phase 1).

use crate::config::Limits;
use crate::domain::removal::Target;
use crate::error::Refused;
use crate::storage::blob::{self, HashedSource};
use crate::storage::package::{self, PackageFile, PackageMeta, PackageVersionMeta};
use crate::storage::reclaim::{self, Removals};
use crate::storage::{quota, record};
use crate::validate::validate_filename;
use anyhow::Result;
use futures::future::BoxFuture;
use gitquarry_wire::artifacts::NamespaceOwner;
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::{Backend, Cas, Cipher, MAX_OBJECT_BYTES};
use std::path::Path;

pub struct NewPackageFile<'a> {
    pub filename: &'a str,
    pub source: &'a Path,
    /// The client's own hex sha256 for `source`, checked by
    /// `blob::upload_blob` before anything is stored.
    pub sha256: Option<&'a str>,
}

pub struct NewPackageVersion<'a> {
    /// The namespace the package is published under, whose quota pays for
    /// the new bytes.
    pub owner: &'a NamespaceOwner,
    pub version: &'a str,
    pub files: Vec<NewPackageFile<'a>>,
    pub format_metadata: serde_json::Value,
    pub uploaded_by: &'a str,
    /// Whether the publisher still may, asked when every blob is stored and
    /// right before the version is: its error stops the publish.
    pub guard: Option<BoxFuture<'a, Result<()>>>,
}

/// Unix seconds, hand-rolled rather than reusing `gitquarry-core`'s own
/// `storage::audit::format_unix_secs` — this crate never depends on that
/// crate. A real calendar-date format is later-phase polish, not a
/// foundation concern.
fn now_stamp() -> String {
    unix_secs().to_string()
}

/// Publishes a new version. Versions are immutable: the version entry is
/// written create-only, so of two publishes of one version racing each
/// other exactly one succeeds and the other gets
/// [`Refused::VersionExists`], whatever they uploaded. Each file's blob is
/// uploaded content-addressed and deduplicated automatically
/// (`blob::upload_blob`'s own existence check) — republishing identical
/// bytes under a new version costs no extra storage.
///
/// Every file is hashed, and checked against `limits.max_blob_bytes`, before
/// any of them is stored, so an oversized file leaves nothing behind. The
/// package entry is created before any blob is stored, so a version that
/// exists is always listed by `storage::package::list_packages`; a publish
/// that fails after it leaves a package with no new version, which a retry
/// completes.
///
/// The package belongs to the namespace that first published it
/// (`PackageMeta::owner`); a publish under any other owner, including the
/// one that loses a race to create the package, is refused before any blob
/// is stored.
///
/// A package holds at most `limits.max_versions_per_package` versions. Each
/// publish takes a slot before it stores any blob and gives it back if its
/// version isn't written, so concurrent publishes can't pass the limit
/// together (see `PackageMeta::version_count`).
///
/// A delete can remove a blob, or the whole package, between this finding it
/// and storing the version. So once the version is stored its blobs are
/// checked again and put back if needed, and a version stored in a package
/// that is being deleted is withdrawn (see [`reclaim`]). That check is why
/// this must run to its end: a caller whose own future can be dropped, as an
/// HTTP handler's is when its client hangs up, runs it in a task of its own.
///
/// The owner's quota is charged for the version record as stored and for
/// the blobs it hasn't paid for already (see [`quota`]), so republishing
/// identical bytes under a new version costs only its record. A publish
/// that loses the race for its version gets the record's bytes back but
/// keeps its blob charges: its blobs are stored all the same, and the next
/// publish of them is free.
///
/// # Errors
///
/// [`Refused::BlobTooLarge`] for a file over `limits.max_blob_bytes`;
/// [`Refused::ManifestTooLarge`] for a version record (`format_metadata`
/// and the file list) over what s3db stores in one object, before any blob
/// is stored or charged;
/// [`Refused::QuotaExceeded`] if the record and the owner's new blob bytes
/// don't fit in `limits.quota_bytes`, before any blob is stored;
/// [`Refused::VersionExists`] if the version is already published, found
/// before any upload or by losing the create-only write;
/// [`Refused::TooManyVersions`] if the package's slots are all taken,
/// before any blob is stored;
/// [`Refused::PackageOwnedElsewhere`] if another namespace owns the name;
/// [`Refused::PackageBeingDeleted`] once a delete of it has started; an
/// invalid identifier or owner uid; what `new.guard` answers; or a storage
/// failure.
pub async fn publish_version(
    backend: &dyn Backend,
    cipher: &Cipher,
    removals: &Removals,
    limits: &Limits,
    format: &str,
    name: &str,
    new: NewPackageVersion<'_>,
) -> Result<PackageVersionMeta> {
    // Like the version check below, these only spare the uploads; the entry
    // `reserve_version` returns is what decides.
    let (stored, _) = package::get_package(backend, cipher, format, name).await?;
    let uncounted = match &stored {
        Some(stored) if stored.owner.as_ref() != Some(new.owner) => {
            return Err(Refused::PackageOwnedElsewhere.into());
        }
        Some(PackageMeta { deleting: true, .. }) => return Err(Refused::PackageBeingDeleted.into()),
        Some(PackageMeta {
            version_count: Some(taken),
            ..
        }) if *taken >= limits.max_versions_per_package => {
            return Err(Refused::TooManyVersions {
                max_versions: limits.max_versions_per_package,
            }
            .into());
        }
        Some(PackageMeta {
            version_count: None, ..
        }) => package::count_package_versions(backend, format, name).await?,
        _ => 0,
    };
    // Only spares the uploads for a version that is plainly taken; the
    // create-only write below is what decides.
    if package::get_package_version(backend, cipher, format, name, new.version)
        .await?
        .0
        .is_some()
    {
        return Err(Refused::VersionExists.into());
    }
    // `put_package_version` checks these too, but only after every blob is
    // uploaded; a bad filename is refused here before any bytes are stored.
    for f in &new.files {
        validate_filename(f.filename)?;
    }
    let mut hashed = Vec::with_capacity(new.files.len());
    for f in &new.files {
        hashed.push(blob::hash_source(f.source, f.sha256, limits.max_blob_bytes).await?);
    }
    let stamp = now_stamp();
    let version_meta = PackageVersionMeta {
        version: new.version.to_string(),
        files: new
            .files
            .iter()
            .zip(&hashed)
            .map(|(f, source)| PackageFile {
                filename: f.filename.to_string(),
                sha256: source.sha256().to_string(),
                size: source.size(),
            })
            .collect(),
        format_metadata: new.format_metadata,
        uploaded_by: new.uploaded_by.to_string(),
        uploaded_at: stamp.clone(),
    };
    let record_len = record::encoded_len(&version_meta)?;
    let max_bytes = MAX_OBJECT_BYTES as u64;
    if record_len > max_bytes {
        return Err(Refused::ManifestTooLarge {
            size_bytes: record_len,
            max_bytes,
        }
        .into());
    }
    let mut blobs: Vec<(&HashedSource, bool)> = Vec::with_capacity(hashed.len());
    let mut needed = 0u64;
    for source in &hashed {
        if blobs.iter().any(|(stored, _)| stored.sha256() == source.sha256()) {
            continue;
        }
        let owed = !quota::is_charged(backend, cipher, new.owner, source.sha256()).await?;
        if owed {
            needed += source.size();
        }
        blobs.push((source, owed));
    }
    // The record is charged as the bucket stores it, sealed; the blobs as
    // their plaintext size, which is what `quota_bytes` has always counted.
    let record_cost = record::stored_len(&version_meta)?;
    let reserved = needed.saturating_add(record_cost);
    quota::reserve(backend, cipher, new.owner, reserved, limits.quota_bytes).await?;
    let meta = PackageMeta {
        name: name.to_string(),
        created_at: stamp,
        owner: Some(new.owner.clone()),
        version_count: None,
        deleting: false,
    };
    let mut charged = 0;
    let mut slot = false;
    // Whether the record is stored, which is when its reservation and its
    // version slot are used.
    let mut stored_record = false;
    let written = async {
        let stored = package::reserve_version(
            backend,
            cipher,
            format,
            name,
            &meta,
            limits.max_versions_per_package,
            uncounted,
        )
        .await?;
        if stored.owner != meta.owner {
            return Err(Refused::PackageOwnedElsewhere.into());
        }
        slot = true;
        store_blobs(backend, cipher, new.owner, &blobs, &mut charged).await?;
        if let Some(guard) = new.guard {
            guard.await?;
        }
        let put = package::put_package_version(backend, cipher, format, name, &version_meta, None).await;
        removals.published(format, name, new.version)?;
        match put? {
            Cas::Ok => stored_record = true,
            Cas::Conflict => return Err(Refused::VersionExists.into()),
        }
        let target = Target {
            owner: new.owner,
            format,
            name,
        };
        let settled = settle(backend, cipher, removals, &target, new.version, &blobs).await;
        if settled.is_err() {
            stored_record = !withdraw(backend, cipher, format, name, &version_meta).await;
            // `settle` may have put blobs back after the delete that removed
            // the version had reclaimed them.
            let blobs = version_meta.files.iter().map(|file| file.sha256.clone()).collect();
            reclaim::reclaim(backend, cipher, removals, new.owner, &blobs).await;
        }
        settled
    }
    .await;
    if stored_record {
        charged += record_cost;
    }
    let unused = reserved.saturating_sub(charged);
    let quota_released = quota::release(backend, cipher, new.owner, unused).await;
    let slot_released = if slot && !stored_record {
        package::release_version(backend, cipher, format, name, new.owner).await
    } else {
        Ok(())
    };
    // Giving back is bookkeeping that may only err high, like a publish that
    // dies before it: a failure here leaves usage or the version count above
    // the truth, so it is logged and the publish answers with its own
    // outcome. Failing a written version, or turning a clean refusal into a
    // storage error, would tell the client something false.
    if let Err(release_err) = quota_released.and(slot_released) {
        tracing::warn!(
            target: "gitquarry_artifacts::domain",
            format,
            name,
            unused_bytes = unused,
            error = %without_contents(&release_err),
            "couldn't give back what a publish reserved; usage stays counted"
        );
    }
    written.map(|()| version_meta)
}

/// Makes the version just stored whole again if a delete got in between: see
/// the module doc of [`reclaim`] for why it is enough to look now. What it
/// charges anew was within the quota when this publish reserved it or an
/// earlier one paid it, so it isn't held against the quota a second time.
///
/// # Errors
///
/// [`Refused::PackageBeingDeleted`] if the package is being deleted, or it or
/// the version is gone; a blob still being reclaimed after a long wait; or a storage
/// failure. The version must then be withdrawn.
async fn settle(
    backend: &dyn Backend,
    cipher: &Cipher,
    removals: &Removals,
    target: &Target<'_>,
    version: &str,
    blobs: &[(&HashedSource<'_>, bool)],
) -> Result<()> {
    let owner = target.owner;
    removals.claim(backend, cipher).await?;
    if !takes_versions(backend, cipher, target).await? {
        return Err(Refused::PackageBeingDeleted.into());
    }
    for (source, _) in blobs {
        let sha256 = source.sha256();
        reclaim::wait_unmarked(backend, cipher, sha256).await?;
        if !blob::blob_exists(backend, sha256).await? {
            blob::upload_blob(backend, cipher, source).await?;
        }
        if !quota::is_charged(backend, cipher, owner, sha256).await? {
            quota::reserve(backend, cipher, owner, source.size(), u64::MAX).await?;
            if !quota::charge(backend, cipher, owner, sha256, source.size()).await? {
                quota::release(backend, cipher, owner, source.size()).await?;
            }
        }
    }
    // The wait for a mark is a wait for a delete, which may have been of this
    // version or of the whole package.
    let (stored, _) = package::get_package_version(backend, cipher, target.format, target.name, version).await?;
    if stored.is_none() || !takes_versions(backend, cipher, target).await? {
        return Err(Refused::PackageBeingDeleted.into());
    }
    Ok(())
}

/// Whether the package is there, `target`'s, and no delete of it has started.
async fn takes_versions(backend: &dyn Backend, cipher: &Cipher, target: &Target<'_>) -> Result<bool> {
    let (meta, _) = package::get_package(backend, cipher, target.format, target.name).await?;
    Ok(meta.is_some_and(|meta| !meta.deleting && meta.owner.as_ref() == Some(target.owner)))
}

/// Takes back the version record this publish stored. `false` if this call
/// didn't remove it: a delete did, and gave its bytes and slot back, or the
/// removal failed and they are still in use.
async fn withdraw(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    published: &PackageVersionMeta,
) -> bool {
    let version = &published.version;
    let removed = async {
        let read = package::get_package_version(backend, cipher, format, name, version).await?;
        let (Some(stored), Some(etag)) = read else {
            return Ok(false);
        };
        // A delete may have freed the name and another publish taken it.
        if !same_publish(&stored, published) {
            return Ok(false);
        }
        package::remove_version_at(backend, format, name, version, &etag).await
    };
    removed.await.unwrap_or_else(|err: anyhow::Error| {
        tracing::error!(
            target: "gitquarry_artifacts::domain",
            format,
            name,
            version,
            error = %without_contents(&err),
            "couldn't withdraw a version whose publish failed"
        );
        false
    })
}

/// Whether both are the record of one publish. Leaves `format_metadata` out:
/// a manifest that didn't read back equal to what was written would keep a
/// failed publish's version in place.
fn same_publish(a: &PackageVersionMeta, b: &PackageVersionMeta) -> bool {
    let same_files = a.files.len() == b.files.len()
        && a.files
            .iter()
            .zip(&b.files)
            .all(|(a, b)| a.filename == b.filename && a.sha256 == b.sha256);
    same_files && a.uploaded_at == b.uploaded_at && a.uploaded_by == b.uploaded_by
}

/// Uploads each distinct blob and charges the ones marked owed, adding to
/// `charged` as it goes so the caller knows how much of its reservation was
/// used even when this stops part-way.
async fn store_blobs(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &NamespaceOwner,
    blobs: &[(&HashedSource<'_>, bool)],
    charged: &mut u64,
) -> Result<()> {
    for (source, owed) in blobs {
        blob::upload_blob(backend, cipher, source).await?;
        if *owed && quota::charge(backend, cipher, owner, source.sha256(), source.size()).await? {
            *charged += source.size();
        }
    }
    Ok(())
}

pub async fn fetch_version(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    version: &str,
) -> Result<Option<PackageVersionMeta>> {
    Ok(package::get_package_version(backend, cipher, format, name, version)
        .await?
        .0)
}
