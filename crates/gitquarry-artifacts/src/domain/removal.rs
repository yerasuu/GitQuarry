//! Deleting versions and packages for good. Each version goes record first,
//! so it stops being served at once, and what it held is given back after:
//! its record's bytes, its slot, the dist-tags that point at it, and the
//! blobs nothing else uses (`storage::reclaim`). A failure after the record
//! is gone leaves usage above the truth and is logged, not returned: the
//! version is deleted, and sending the delete again would find nothing.
//!
//! No permission is checked here; `web::removal` does.

use crate::error::Refused;
use crate::storage::package::{self, PackageVersionMeta};
use crate::storage::reclaim::{self, Removals};
use crate::storage::{quota, record};
use anyhow::Result;
use gitquarry_wire::artifacts::NamespaceOwner;
use gitquarry_wire::without_contents;
use s3db::{Backend, Cas, Cipher, Update};
use std::collections::BTreeSet;

/// The package a delete is about, as `owner` sees it: one of another
/// namespace doesn't exist.
pub struct Target<'a> {
    pub owner: &'a NamespaceOwner,
    pub format: &'a str,
    pub name: &'a str,
}

/// What a delete has removed so far. Filled in as it goes, so that it holds
/// what is gone even when the delete then fails.
#[derive(Debug, Default)]
pub struct Removed {
    pub versions: Vec<String>,
    /// The package's own entry is gone, and its name free to take.
    pub package: bool,
    /// What the owner's quota usage went down by.
    pub freed_bytes: u64,
}

/// Deletes one version. The package stays, even without versions, so its
/// name stays the owner's.
///
/// # Errors
///
/// [`Refused::NoSuchPackage`] if `target` has no such version; an invalid
/// identifier; or a storage failure before the version was removed.
pub async fn delete_version(
    backend: &dyn Backend,
    cipher: &Cipher,
    removals: &Removals,
    target: &Target<'_>,
    version: &str,
    removed: &mut Removed,
) -> Result<()> {
    let read = package::get_package_version(backend, cipher, target.format, target.name, version).await?;
    // Whose the package is, only after its version is read: the other way
    // round, the version could be of another namespace that took the name in
    // between.
    let (meta, _) = package::get_package(backend, cipher, target.format, target.name).await?;
    if meta.is_none_or(|meta| meta.owner.as_ref() != Some(target.owner)) {
        return Err(Refused::NoSuchPackage.into());
    }
    let (Some(gone), Some(etag)) = read else {
        return Err(Refused::NoSuchPackage.into());
    };
    if !package::remove_version_at(backend, target.format, target.name, version, &etag).await? {
        return Err(Refused::NoSuchPackage.into());
    }
    let mut blobs = BTreeSet::new();
    version_removed(backend, cipher, target, gone, version, removed, &mut blobs).await;
    let slot = package::release_version(backend, cipher, target.format, target.name, target.owner).await;
    logged(target, "couldn't give back the version's slot", slot);
    let tags = drop_version_tags(backend, cipher, target.format, target.name, version).await;
    logged(target, "couldn't drop the version's dist-tags", tags);
    removed.freed_bytes += reclaim::reclaim(backend, cipher, removals, target.owner, &blobs).await;
    Ok(())
}

/// Deletes a package and all its versions, which frees its name for any
/// namespace to take. Publishes to it are refused from the start; if this
/// stops part-way they stay refused, and calling it again finishes.
///
/// # Errors
///
/// [`Refused::NoSuchPackage`] if `target` doesn't exist, or another delete of
/// it finished first; an invalid identifier; or a storage failure, a version record that doesn't decrypt
/// included, with `removed` holding what was deleted before it.
pub async fn delete_package(
    backend: &dyn Backend,
    cipher: &Cipher,
    removals: &Removals,
    target: &Target<'_>,
    removed: &mut Removed,
) -> Result<()> {
    if !package::mark_deleting(backend, cipher, target.format, target.name, target.owner).await? {
        return Err(Refused::NoSuchPackage.into());
    }
    // Another process may be running the same delete (a client that gave up
    // waiting and sent it again). Whichever ends first frees the name, and
    // what is published under it from then on isn't this delete's to touch.
    loop {
        // Before the listing, so that a package found empty stays empty for as
        // long as its entry is at this etag.
        let entry = package::deleting_entry(backend, cipher, target.format, target.name, target.owner).await?;
        let Some(entry) = entry else {
            return Err(Refused::NoSuchPackage.into());
        };
        // Always the first page: what it held last time is gone.
        let page =
            package::list_package_version_names(backend, target.format, target.name, None, package::MAX_PAGE_LEN)
                .await?;
        if page.items.is_empty() {
            if package::delete_package(backend, target.format, target.name, &entry).await? == Cas::Ok {
                removed.package = true;
                return Ok(());
            }
            continue;
        }
        let mut blobs = BTreeSet::new();
        let mut outcome = Ok(());
        for version in &page.items {
            outcome = remove_version(backend, cipher, target, version, removed, &mut blobs).await;
            if outcome.is_err() {
                break;
            }
        }
        // Before the error, if any: nothing else would reclaim these.
        removed.freed_bytes += reclaim::reclaim(backend, cipher, removals, target.owner, &blobs).await;
        outcome?;
    }
}

/// Removes one version of a package being deleted, unless it is already gone.
///
/// # Errors
///
/// [`Refused::NoSuchPackage`] once the package is no longer the one being
/// deleted, with the version left alone; or as [`delete_package`].
async fn remove_version(
    backend: &dyn Backend,
    cipher: &Cipher,
    target: &Target<'_>,
    version: &str,
    removed: &mut Removed,
    blobs: &mut BTreeSet<String>,
) -> Result<()> {
    let read = package::get_package_version(backend, cipher, target.format, target.name, version).await?;
    let (Some(gone), Some(etag)) = read else {
        return Ok(());
    };
    // See `deleting_entry` for why this comes after the read.
    let entry = package::deleting_entry(backend, cipher, target.format, target.name, target.owner).await?;
    if entry.is_none() {
        return Err(Refused::NoSuchPackage.into());
    }
    if package::remove_version_at(backend, target.format, target.name, version, &etag).await? {
        version_removed(backend, cipher, target, gone, version, removed, blobs).await;
    }
    Ok(())
}

/// Notes a version whose record this call removed, gives back the record's
/// bytes, and adds its blobs to `blobs` for the caller to reclaim.
async fn version_removed(
    backend: &dyn Backend,
    cipher: &Cipher,
    target: &Target<'_>,
    gone: PackageVersionMeta,
    version: &str,
    removed: &mut Removed,
    blobs: &mut BTreeSet<String>,
) {
    removed.versions.push(version.to_string());
    match refund_record(backend, cipher, target.owner, &gone).await {
        Ok(bytes) => removed.freed_bytes += bytes,
        Err(err) => logged(target, "couldn't give back the version record's bytes", Err(err)),
    }
    blobs.extend(gone.files.into_iter().map(|file| file.sha256));
}

async fn refund_record(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &NamespaceOwner,
    gone: &PackageVersionMeta,
) -> Result<u64> {
    let bytes = record::stored_len(gone)?;
    quota::release(backend, cipher, owner, bytes).await?;
    Ok(bytes)
}

fn logged(target: &Target<'_>, what: &'static str, outcome: Result<()>) {
    if let Err(err) = outcome {
        tracing::warn!(
            target: "gitquarry_artifacts::domain",
            format = target.format,
            name = target.name,
            error = %without_contents(&err),
            "{what}"
        );
    }
}

/// Drops the dist-tags that point at `version`, which is no longer stored.
/// `latest`, which npm can't install without, moves to the highest version
/// left, a pre-release only when there is nothing else.
///
/// # Errors
///
/// An invalid `format` or `name`, or a storage failure.
pub(crate) async fn drop_version_tags(
    backend: &dyn Backend,
    cipher: &Cipher,
    format: &str,
    name: &str,
    version: &str,
) -> Result<()> {
    let (tags, _) = package::get_tags(backend, cipher, format, name).await?;
    if !tags.0.values().any(|tagged| tagged == version) {
        return Ok(());
    }
    let mut highest: Option<String> = None;
    let mut after = None;
    loop {
        let page =
            package::list_package_version_names(backend, format, name, after.as_deref(), package::MAX_PAGE_LEN).await?;
        highest = highest
            .into_iter()
            .chain(page.items)
            .filter(|left| left != version)
            .max_by(|a, b| precedence(a).cmp(&precedence(b)));
        after = page.next_after;
        if after.is_none() {
            break;
        }
    }
    package::update_tags(backend, cipher, format, name, |tags| {
        let latest = tags.0.get("latest").is_some_and(|tagged| tagged == version);
        let before = tags.0.len();
        tags.0.retain(|_, tagged| tagged != version);
        if tags.0.len() == before {
            return Ok(Update::Keep);
        }
        if let (true, Some(highest)) = (latest, &highest) {
            tags.0.insert("latest".to_string(), highest.clone());
        }
        Ok(Update::Write)
    })
    .await
}

/// Numeric identifiers sort below the others
/// ([SemVer 2.0.0 section 11](https://semver.org/#spec-item-11)).
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Identifier<'a> {
    Number(u64),
    Text(&'a str),
}

fn identifiers(dotted: &str) -> Vec<Identifier<'_>> {
    dotted
        .split('.')
        .map(|part| part.parse().map_or(Identifier::Text(part), Identifier::Number))
        .collect()
}

/// Sorts versions as SemVer does, except that every release sorts above
/// every pre-release.
fn precedence(version: &str) -> (bool, Vec<Identifier<'_>>, Vec<Identifier<'_>>) {
    let version = version.split_once('+').map_or(version, |(version, _)| version);
    match version.split_once('-') {
        Some((core, pre)) => (false, identifiers(core), identifiers(pre)),
        None => (true, identifiers(version), Vec::new()),
    }
}
