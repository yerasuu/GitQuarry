//! Which of the objects the source no longer has something there still needs.
//!
//! To retention ([`super::prune`]) an object missing at the source is one deleted
//! there. When it was lost instead, the backup's copy is the last good one, and
//! what tells the two apart is what stayed behind: every writer removes an object
//! only together with whatever needs it.
//!
//! Whatever can't be established counts as needed: a copy kept for nothing costs
//! space until the next run, one deleted by mistake can't be brought back.

use crate::auth::access;
use crate::backup::inventory;
use crate::backup::replica::DEFAULT_CONCURRENCY;
use crate::backup::replica_remains::blobs_named;
use crate::backup::restore_blobs::{is_blob, stored};
use crate::backup::source_gaps::package_versions;
use crate::crypto::Cipher;
use crate::maintenance::repack::ReadKeptObjects;
use crate::storage::Backend;
use crate::storage::remote::{MANIFEST_SUFFIX, Remote, TrashStatus};
use crate::storage::uid::Uid;
use crate::storage::uncached::Uncached;
use crate::{git, mirror, validate};
use anyhow::{Context, Result};
use futures::stream::TryStreamExt;
use gitquarry_wire::without_contents;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// How long git may take to walk one rebuilt repo; the objects are kept past it.
const CONNECTIVITY_LIMIT: Duration = Duration::from_secs(60 * 60);

const REPO_CONFIG: &str = ".conf/config.json";

/// What at the source says whether an object is still needed.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Witness<'a> {
    /// The package version records.
    Versions,
    /// The record of this user, for their avatar.
    User(&'a str),
    /// This repo standing at all. No record names its LFS objects, only its
    /// history does, but nothing deletes one of them, or its `refs.json` or
    /// config, without purging the repo.
    Repo(&'a str),
    /// The releases of this repo and its release trash.
    Releases(&'a str),
    /// The history of this repo's refs, and of those that can still be restored. No
    /// record names the packs either, and a repack does delete them one by one.
    Refs(&'a str),
    /// Anything left of this publish epoch, which is only deleted whole.
    Epoch(&'a str),
}

const AVATARS: &str = "avatars/";

/// `None` when nothing but its own absence says anything about `key`.
fn witness(key: &str) -> Option<Witness<'_>> {
    if is_blob(key) {
        return Some(Witness::Versions);
    }
    if let Some(object) = key.strip_prefix(AVATARS) {
        let username = object.rsplit_once('/').map_or(object, |(_id, username)| username);
        return Some(Witness::User(username));
    }
    let (uid, tail) = key.strip_prefix("repos/")?.split_once('/')?;
    let repo = &key[..key.len() - tail.len() - 1];
    if tail.starts_with("objects/pack/") {
        return Some(Witness::Refs(repo));
    }
    if tail.starts_with("lfs/") || tail == MANIFEST_SUFFIX || tail == REPO_CONFIG {
        return Some(Witness::Repo(repo));
    }
    if tail.starts_with("releases/") {
        return inventory::release_dir(key).is_none().then_some(Witness::Releases(repo));
    }
    let (epoch, _pack) = tail.strip_prefix("publish/")?.split_once("/objects/pack/")?;
    Some(Witness::Epoch(
        &key[.."repos/".len() + uid.len() + "/publish/".len() + epoch.len()],
    ))
}

/// Whether telling if `key` is needed takes rebuilding its whole repo.
pub(super) fn is_costly(key: &str) -> bool {
    matches!(witness(key), Some(Witness::Refs(_)))
}

/// Of `gone`, keys that `src` doesn't have, those something at `src` still needs,
/// each with the reason. Never fails: what can't be told is in the answer, with
/// the error as its reason.
///
/// For a key that [`is_costly`] it downloads every pack of the repo into the
/// temporary directory. `kept_objects` names what is needed there although no ref
/// reaches it.
///
/// Reads past `src`'s cache, `kept_objects` included: another process may have
/// written a moment ago what makes one of them needed.
pub(super) async fn still_needed(
    src: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    gone: &[String],
    kept_objects: ReadKeptObjects,
) -> BTreeMap<String, String> {
    let src: Arc<dyn Backend> = Arc::new(Uncached(Arc::clone(src)));
    let mut by_witness = BTreeMap::<_, Vec<_>>::new();
    for key in gone {
        if let Some(witness) = witness(key) {
            by_witness.entry(witness).or_default().push(key.as_str());
        }
    }
    let mut needed = BTreeMap::new();
    for (witness, keys) in by_witness {
        match ask(&src, cipher, &witness, &keys, kept_objects).await {
            Ok(found) => needed.extend(found),
            Err(e) => {
                let why = format!("can't tell whether it is still needed: {}", without_contents(&e));
                needed.extend(keys.into_iter().map(|key| (key.to_string(), why.clone())));
            }
        }
    }
    needed
}

async fn ask(
    src: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    witness: &Witness<'_>,
    keys: &[&str],
    kept_objects: ReadKeptObjects,
) -> Result<BTreeMap<String, String>> {
    let why = match witness {
        Witness::Versions => return named_by_versions(src, cipher, keys).await,
        Witness::Releases(repo) => return named_by_releases(&remote(src, cipher, repo), repo, keys).await,
        Witness::User(username) => {
            let (user, _etag) = access::get_user(src.as_ref(), cipher, username)
                .await
                .with_context(|| format!("reading user {username}"))?;
            // Only the image in use: an upload deletes the one it replaces.
            let in_use = user
                .filter(|user| user.avatar_content_type.is_some())
                .map(|user| format!("{AVATARS}{}", user.avatar_object_name()))
                .filter(|key| keys.contains(&key.as_str()))
                .map(|key| (key, format!("user {username} still has an avatar")));
            return Ok(in_use.into_iter().collect());
        }
        Witness::Repo(repo) => stands(src.as_ref(), repo)
            .await?
            .then(|| format!("{repo} still exists")),
        Witness::Refs(repo) => lacking_history(src, cipher, repo, kept_objects).await?,
        Witness::Epoch(epoch) => {
            let left = src
                .list_page(&format!("{epoch}/"), None, 1)
                .await
                .with_context(|| format!("listing {epoch}"))?;
            (!left.entries.is_empty()).then(|| format!("the rest of {epoch} is still there"))
        }
    };
    Ok(why
        .into_iter()
        .flat_map(|why| keys.iter().map(move |key| (key.to_string(), why.clone())))
        .collect())
}

fn remote(src: &Arc<dyn Backend>, cipher: &Arc<Cipher>, repo: &str) -> Remote {
    Remote::new(Arc::clone(src), repo.to_string(), Arc::clone(cipher))
}

/// One of the two is enough: a purge deletes both, so a repo with only one is
/// damaged, and the backup is what it is recovered from.
async fn stands(src: &dyn Backend, repo: &str) -> Result<bool> {
    Ok(stored(src, &format!("{repo}/{REPO_CONFIG}")).await?
        || stored(src, &format!("{repo}/{MANIFEST_SUFFIX}")).await?)
}

async fn named_by_versions(src: &Arc<dyn Backend>, cipher: &Cipher, keys: &[&str]) -> Result<BTreeMap<String, String>> {
    let gone: HashSet<&str> = keys.iter().copied().collect();
    let mut records = std::pin::pin!(
        package_versions(src)
            .map_ok(|version| async move {
                let blobs = blobs_named(src.as_ref(), cipher, &version)
                    .await
                    .with_context(|| version.clone())?;
                Ok((version, blobs))
            })
            .try_buffered(DEFAULT_CONCURRENCY)
    );
    let mut named = BTreeMap::new();
    while let Some((version, blobs)) = records.try_next().await? {
        for blob in blobs {
            if gone.contains(blob.as_str()) {
                named.insert(blob, format!("{version} still names it"));
            }
        }
    }
    Ok(named)
}

async fn named_by_releases(remote: &Remote, repo: &str, keys: &[&str]) -> Result<BTreeMap<String, String>> {
    let gone: HashSet<&str> = keys.iter().copied().collect();
    let mut named = BTreeMap::new();
    let mut note = |tag: &str, object: &str, holder: &str| {
        let key = format!("{repo}/releases/{tag}/assets/{object}");
        if gone.contains(key.as_str()) {
            named.insert(key, format!("{holder} {tag} still lists it"));
        }
    };
    // Around the releases: one restored meanwhile is in the first read of the
    // trash, one trashed meanwhile in the second.
    let mut trash = remote
        .list_release_trash(None)
        .await
        .context("reading the release trash")?;
    for tag in remote.list_release_tags().await.context("listing the releases")? {
        let (release, _etag) = remote
            .get_release(&tag)
            .await
            .with_context(|| format!("reading release {tag}"))?;
        for asset in &release.assets {
            note(&tag, asset.object_name(), "release");
        }
    }
    trash.extend(
        remote
            .list_release_trash(None)
            .await
            .context("reading the release trash")?,
    );
    for entry in &trash {
        // A purge has already decided to delete what its record lists.
        if matches!(entry.record.status, TrashStatus::Restored | TrashStatus::Purging) {
            continue;
        }
        let meta = &entry.record.meta;
        for asset in &meta.assets {
            note(&meta.tag, asset.object_name(), "trashed release");
        }
    }
    Ok(named)
}

/// Why the packs gone from `repo` are needed: the ones left don't hold all that
/// its refs and `kept_objects` reach. After a repack they do, and `None` is the
/// answer.
async fn lacking_history(
    src: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    repo: &str,
    kept_objects: ReadKeptObjects,
) -> Result<Option<String>> {
    if !stored(src.as_ref(), &format!("{repo}/{MANIFEST_SUFFIX}")).await? {
        let why = || format!("{repo} still exists, without its {MANIFEST_SUFFIX}");
        return Ok(stands(src.as_ref(), repo).await?.then(why));
    }
    let uid = Uid::from(repo.strip_prefix("repos/").unwrap_or(repo).to_string());
    let read_kept = async || {
        kept_objects(src.as_ref(), cipher, &uid)
            .await
            .context("reading which deleted or overwritten refs can be restored")
    };
    // Around the refs: one restored meanwhile is in the first read, one deleted
    // meanwhile, which is recorded before it goes, in the second.
    let mut kept = read_kept().await?;
    let remote = remote(src, cipher, repo);
    let (manifest, _etag) = remote.get_manifest().await?;
    if manifest.refs.is_empty() && kept.is_empty() {
        kept = read_kept().await?;
        if kept.is_empty() {
            return Ok(None);
        }
    }
    let tmp = tempfile::tempdir().context("creating a temporary directory for the repo")?;
    git::init_bare(tmp.path(), mirror::stored_object_format(&remote).await?).await?;
    let refused = mirror::sync_bare_repo_from_s3(&remote, tmp.path())
        .await
        .context("rebuilding the repo from the packs left")?;
    let problems = git::fsck_connectivity(tmp.path(), CONNECTIVITY_LIMIT).await?;
    if let Some(first) = problems.first() {
        return Ok(Some(format!("the packs left lack objects its refs need: {first}")));
    }
    // The rebuilt copy has no such ref, so the walk above didn't start from it.
    for ref_ in &refused {
        if !git::objects_complete(tmp.path(), &ref_.sha).await? {
            return Ok(Some(format!("the packs left lack objects that {} needs", ref_.name)));
        }
    }
    kept.extend(read_kept().await?);
    for object in &kept {
        if validate::validate_sha(&object.sha).is_err() || !git::objects_complete(tmp.path(), &object.sha).await? {
            return Ok(Some(format!(
                "the packs left lack objects that restoring a ref needs: {}",
                object.reason
            )));
        }
    }
    Ok(None)
}
