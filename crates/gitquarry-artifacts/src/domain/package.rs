//! Every mutation of a package/version goes through here — transport-
//! agnostic, `anyhow::Result`, no protocol-format (npm/raw) concerns; those
//! are later phases' adapters on top of this (`docs/artifacts-concept.md`
//! Phase 1).

use crate::config::Limits;
use crate::error::Refused;
use crate::storage::blob::{self, HashedSource};
use crate::storage::package::{self, PackageFile, PackageMeta, PackageVersionMeta};
use crate::storage::{quota, record};
use crate::validate::validate_filename;
use anyhow::Result;
use gitquarry_wire::artifacts::NamespaceOwner;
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
}

/// Unix seconds, hand-rolled rather than reusing `gitquarry-core`'s own
/// `storage::audit::format_unix_secs` — this crate never depends on that
/// crate. A real calendar-date format is later-phase polish, not a
/// foundation concern.
fn now_stamp() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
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
/// an invalid identifier or owner uid; or a storage failure.
pub async fn publish_version(
    backend: &dyn Backend,
    cipher: &Cipher,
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
    let record_cost = record_len + record::SEAL_OVERHEAD_BYTES;
    let reserved = needed.saturating_add(record_cost);
    quota::reserve(backend, cipher, new.owner, reserved, limits.quota_bytes).await?;
    let meta = PackageMeta {
        name: name.to_string(),
        created_at: stamp,
        owner: Some(new.owner.clone()),
        version_count: None,
    };
    let mut charged = 0;
    let mut slot = false;
    // `Ok` only once the record is stored, which is when its reservation and
    // its version slot are used.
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
        match package::put_package_version(backend, cipher, format, name, &version_meta, None).await? {
            Cas::Ok => Ok(()),
            Cas::Conflict => Err(Refused::VersionExists.into()),
        }
    }
    .await;
    if written.is_ok() {
        charged += record_cost;
    }
    let unused = reserved.saturating_sub(charged);
    let quota_released = quota::release(backend, cipher, new.owner, unused).await;
    let slot_released = match written {
        Err(_) if slot => package::release_version(backend, cipher, format, name, new.owner).await,
        _ => Ok(()),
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
            error = %format!("{release_err:#}"),
            "couldn't give back what a publish reserved; usage stays counted"
        );
    }
    written.map(|()| version_meta)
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

/// Namespace-`Owner`-only in a real deployment (the HTTP adapter checks
/// this via `core_client::CoreClient::namespace_permission` before calling
/// here — this domain layer itself has no permission concept, same
/// transport-agnostic split every other `domain::*` module in this
/// codebase already follows).
pub async fn delete_package(backend: &dyn Backend, format: &str, name: &str) -> Result<()> {
    package::delete_package(backend, format, name).await
}
