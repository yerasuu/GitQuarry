//! Package/version metadata — content-addressed blob *references* live
//! here (see [`PackageFile`]); the blobs themselves are
//! [`super::blob`]'s own concern. Two `Collection` granularities, on
//! purpose: [`package_meta_collection`]/[`package_tags_collection`] scoped
//! per-*format* (so paging that collection lists every package name in that
//! format, for [`list_packages`]), [`package_versions_collection`] scoped
//! per-*package* (so paging it lists just that package's versions, for
//! [`list_package_versions`]) — a deliberate reordering of
//! `docs/artifacts-concept.md`'s original `pkg/<format>/<name>/meta.json`
//! sketch (this crate uses `pkg/<format>/meta/<name>` instead) so a
//! collection's prefix scan never reaches another collection's entries and
//! needs no second filter pass.
//!
//! The scopes are runtime values, so these are `Collection::new_owned`
//! rather than `#[derive(Entity)]`, whose collection name must be a literal.

use crate::error::Refused;
use crate::storage::cas;
use crate::validate::{validate_filename, validate_format, validate_package_name, validate_sha256, validate_version};
use anyhow::{Result, bail};
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{Backend, Cas, Cipher, Collection, Update, count_prefix, delete_prefix};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PackageMeta {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub created_at: String,
    /// The namespace that first published the package. Package names are
    /// unique per format across every namespace (the keys carry no owner),
    /// so this is what keeps one namespace from publishing into, or reading
    /// through its own URL, another namespace's package. `None` only on an
    /// entry written before owners were recorded, which belongs to no
    /// namespace.
    #[serde(default)]
    pub owner: Option<NamespaceOwner>,
    /// Versions published, or being published, under this entry, held
    /// against `max_versions_per_package`. A publish takes its slot before it
    /// uploads anything and gives it back if its version isn't written, so
    /// after a crash this can be above the versions stored, never below.
    /// `None` on an entry written before versions were counted, whose next
    /// publish counts them (see [`reserve_version`]).
    #[serde(default)]
    pub version_count: Option<u64>,
}

/// One content-addressed file belonging to a [`PackageVersionMeta`] — a
/// version can have more than one (npm's tarball, Maven's jar+pom+sources,
/// ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageFile {
    pub filename: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PackageVersionMeta {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub files: Vec<PackageFile>,
    /// Round-tripped verbatim — format-specific manifest fields (npm's
    /// `package.json`, ...) never leak into this generic layer. `Phase 2/3`
    /// adapters are the only readers/writers of this field's shape.
    #[serde(default)]
    pub format_metadata: serde_json::Value,
    #[serde(default)]
    pub uploaded_by: String,
    #[serde(default)]
    pub uploaded_at: String,
}

/// npm-style `dist-tags` (`"latest"` -> version) — generic enough for any
/// format that wants a mutable pointer to "the current version", not
/// npm-specific despite the name origin.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PackageTags(pub BTreeMap<String, String>);

fn package_meta_collection(format: &str) -> Result<Collection> {
    validate_format(format)?;
    Ok(Collection::new_owned(format!("artifacts/pkg/{format}/meta")))
}

fn package_tags_collection(format: &str) -> Result<Collection> {
    validate_format(format)?;
    Ok(Collection::new_owned(format!("artifacts/pkg/{format}/tags")))
}

fn package_versions_collection(format: &str, name: &str) -> Result<Collection> {
    validate_package_name(format, name)?;
    Ok(Collection::new_owned(format!("artifacts/pkg/{format}/{name}/versions")))
}

pub async fn get_package(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
) -> Result<(Option<PackageMeta>, Option<String>)> {
    validate_package_name(format, name)?;
    package_meta_collection(format)?.get(backend, cipher, name).await
}

pub async fn put_package(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    meta: &PackageMeta,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    validate_package_name(format, name)?;
    package_meta_collection(format)?
        .put(backend, cipher, name, meta, expected_etag)
        .await
}

/// Takes a version slot of `name`, writing `meta` first if the package
/// doesn't exist yet, and returns the entry as stored. An entry another
/// owner holds is returned untouched and takes no slot: the caller refuses
/// the publish. Concurrent publishes go through compare-and-swap, so
/// together they never take more than `max_versions` slots.
///
/// `uncounted` stands in for [`PackageMeta::version_count`] on an entry that
/// predates it: the versions stored, from [`count_package_versions`].
///
/// # Errors
///
/// [`Refused::TooManyVersions`] when every slot is taken, with nothing
/// written; an invalid `format` or `name`, a stored entry that doesn't
/// decrypt, or a write that keeps losing the compare-and-swap.
pub(crate) async fn reserve_version(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    meta: &PackageMeta,
    max_versions: u64,
    uncounted: u64,
) -> Result<PackageMeta> {
    validate_package_name(format, name)?;
    cas::update(
        &package_meta_collection(format)?,
        backend,
        cipher,
        name,
        |stored: &mut PackageMeta| {
            // A missing entry reads back as `PackageMeta::default()`, and a
            // stored one always carries its name.
            if stored.name.is_empty() {
                stored.clone_from(meta);
                stored.version_count = Some(0);
            } else if stored.owner != meta.owner {
                return Ok(Update::Keep);
            }
            let taken = stored.version_count.unwrap_or(uncounted);
            if taken >= max_versions {
                return Err(Refused::TooManyVersions { max_versions }.into());
            }
            stored.version_count = Some(taken + 1);
            Ok(Update::Write)
        },
    )
    .await
}

/// Gives back the slot [`reserve_version`] took for a version that wasn't
/// written. Leaves an entry alone once `owner` no longer holds it, or once
/// it is deleted.
pub(crate) async fn release_version(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    owner: &NamespaceOwner,
) -> Result<()> {
    validate_package_name(format, name)?;
    cas::update(
        &package_meta_collection(format)?,
        backend,
        cipher,
        name,
        |stored: &mut PackageMeta| match stored.version_count {
            Some(taken) if !stored.name.is_empty() && stored.owner.as_ref() == Some(owner) => {
                stored.version_count = Some(taken.saturating_sub(1));
                Ok(Update::Write)
            }
            _ => Ok(Update::Keep),
        },
    )
    .await?;
    Ok(())
}

/// The versions of `name` stored, by listing their keys a page at a time.
pub(crate) async fn count_package_versions(backend: &dyn Backend, format: &str, name: &str) -> Result<u64> {
    let prefix = format!("{}/", package_versions_collection(format, name)?.prefix);
    Ok(count_prefix(backend, &prefix).await?.0)
}

/// One page of [`list_packages`]/[`list_package_versions`]. `next_after` is
/// the cursor for the next call, `None` once the listing is exhausted; a
/// page can hold fewer than the requested items while more remain (an entry
/// deleted between the listing and its read is skipped), so only
/// `next_after` decides whether to continue.
#[derive(Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_after: Option<String>,
}

/// Ceiling on one page's length, whatever the caller asks for: every item
/// costs one read, so an unbounded `limit` would be a whole-collection load
/// under another name.
pub const MAX_PAGE_LEN: usize = 100;

/// Packages published under `format`, in ascending name order, starting
/// after the package named `after`. `limit` is clamped to
/// `1..=`[`MAX_PAGE_LEN`].
///
/// # Errors
///
/// An invalid `format` or `after`, a failed listing or read, or an entry
/// that doesn't decrypt.
pub async fn list_packages(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Page<PackageMeta>> {
    if let Some(after) = after {
        validate_package_name(format, after)?;
    }
    read_page(backend, cipher, &package_meta_collection(format)?, after, limit).await
}

pub async fn get_package_version(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    version: &str,
) -> Result<(Option<PackageVersionMeta>, Option<String>)> {
    validate_version(version)?;
    package_versions_collection(format, name)?
        .get(backend, cipher, version)
        .await
}

pub async fn put_package_version(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    version_meta: &PackageVersionMeta,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    validate_version(&version_meta.version)?;
    for file in &version_meta.files {
        validate_filename(&file.filename)?;
        validate_sha256(&file.sha256)?;
    }
    package_versions_collection(format, name)?
        .put(backend, cipher, &version_meta.version, version_meta, expected_etag)
        .await
}

/// Versions of `name` under `format`, in ascending lexical order of the
/// version string, starting after `after`; callers that need semver or
/// another format-specific order sort the page themselves. `limit` is
/// clamped to `1..=`[`MAX_PAGE_LEN`].
///
/// # Errors
///
/// Same as [`list_packages`].
pub async fn list_package_versions(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Page<PackageVersionMeta>> {
    if let Some(after) = after {
        validate_version(after)?;
    }
    read_page(
        backend,
        cipher,
        &package_versions_collection(format, name)?,
        after,
        limit,
    )
    .await
}

/// The version strings of `name` under `format`, in the order and with the
/// cursor of [`list_package_versions`], without reading any record: for a
/// caller that reads them one at a time so it never holds a page of records.
/// `limit` is clamped to `1..=`[`MAX_PAGE_LEN`].
///
/// # Errors
///
/// An invalid `format`, `name` or `after`, or a failed listing.
pub(crate) async fn list_package_version_names(
    backend: &dyn Backend,
    format: &str,
    name: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Page<String>> {
    if let Some(after) = after {
        validate_version(after)?;
    }
    let (items, next_after) = package_versions_collection(format, name)?
        .list_names_page(backend, after, limit.clamp(1, MAX_PAGE_LEN))
        .await?;
    Ok(Page { items, next_after })
}

async fn read_page<T: DeserializeOwned + Default>(
    backend: &dyn Backend,
    cipher: &Cipher,
    collection: &Collection,
    after: Option<&str>,
    limit: usize,
) -> Result<Page<T>> {
    // `list_names_page` indexes `limit - 1`, so 0 must never reach it.
    let (names, next_after) = collection
        .list_names_page(backend, after, limit.clamp(1, MAX_PAGE_LEN))
        .await?;
    let mut items = Vec::with_capacity(names.len());
    for name in &names {
        if let (Some(item), _etag) = collection.get(backend, cipher, name).await? {
            items.push(item);
        }
    }
    Ok(Page { items, next_after })
}

pub async fn get_tags(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
) -> Result<(PackageTags, Option<String>)> {
    validate_package_name(format, name)?;
    package_tags_collection(format)?
        .get_or_default(backend, cipher, name)
        .await
}

pub async fn put_tags(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    tags: &PackageTags,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    validate_package_name(format, name)?;
    package_tags_collection(format)?
        .put(backend, cipher, name, tags, expected_etag)
        .await
}

/// Removes this package's metadata for good: every object under its
/// versions collection, then its tags, then its `meta` entry. Not
/// `Collection::delete`, which keeps a re-encrypted copy under `.history/`
/// and a tombstone under `.deleted/` with nothing that ever sweeps them, so
/// a deleted package would stay readable in the bucket forever.
///
/// `meta` goes last so a delete that stops part-way leaves the package
/// listed by [`list_packages`] and a retry finishes it; already-missing
/// objects count as removed, so calling this again is harmless.
///
/// Blobs are left alone: they are content-addressed and shared by every
/// version (of any package) that uploaded the same bytes, and nothing
/// counts those references yet, so removing one here could break another
/// package. Reclaiming unreferenced blobs is a garbage collector's job.
/// For the same reason the owner's quota usage is left as it is: the bytes
/// are still stored (see `storage::quota`).
///
/// # Errors
///
/// An invalid `format` or `name`, or a backend that didn't confirm every
/// removal; nothing after the failing step has been touched.
pub async fn delete_package(backend: &dyn Backend, format: &str, name: &str) -> Result<()> {
    let versions_prefix = format!("{}/", package_versions_collection(format, name)?.prefix);
    let sweep = delete_prefix(backend, &versions_prefix).await?;
    if !sweep.is_complete() {
        bail!(
            "deleting the versions of {name}: {} objects remain, retry the delete",
            sweep.remaining
        );
    }
    purge(backend, &package_tags_collection(format)?, name).await?;
    purge(backend, &package_meta_collection(format)?, name).await
}

async fn purge(backend: &dyn Backend, collection: &Collection, name: &str) -> Result<()> {
    let key = collection.key(name)?;
    let outcome = backend.delete(&key).await?;
    if outcome.confirmed != outcome.attempted {
        bail!("deleting {key}: the backend didn't confirm it, retry the delete");
    }
    Ok(())
}
