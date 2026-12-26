//! Avatar images of users that don't exist: versions up to 0.7 deleted a user
//! without their image, and a delete the bucket refuses leaves it too. No page
//! shows them, but they are still somebody's data.

use anyhow::{Context, Result};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::migrations;
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_wire::without_contents;
use s3db::Entity;
use std::collections::HashSet;
use tracing::{info, warn};

const AVATARS: &str = "avatars/";

struct Orphan {
    key: String,
    username: String,
    etag: String,
}

#[derive(Default)]
pub(super) struct OrphanAvatars {
    orphans: Vec<Orphan>,
    unreadable: Vec<String>,
}

impl OrphanAvatars {
    /// A user exists as long as their record is there, whether or not it can be
    /// read, and all the images under their name are left alone.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be opened or listed. An image that can't be checked is
    /// reported instead and never deleted.
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        let images = list_all_keys(backend, AVATARS)
            .await
            .context("listing the avatar images")?;
        let mut found = OrphanAvatars::default();
        if images.is_empty() {
            return Ok(found);
        }
        let users: HashSet<String> = access::list_usernames(backend).await?.into_iter().collect();
        let suspects: Vec<(String, String)> = images
            .into_iter()
            .filter_map(|key| Some((owner_of(&key)?.to_string(), key)))
            .filter(|(username, _)| !users.contains(username))
            .collect();
        if suspects.is_empty() {
            return Ok(found);
        }
        // Nothing is decrypted, but a bucket of a later version may keep its users
        // where this one doesn't look.
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        migrations::ensure_readable(backend, &cipher).await?;
        for (username, key) in suspects {
            match orphan_etag(backend, &username, &key).await {
                Ok(Some(etag)) => found.orphans.push(Orphan { key, username, etag }),
                Ok(None) => {}
                Err(e) => found.unreadable.push(format!("{key}: {}", without_contents(&e))),
            }
        }
        Ok(found)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.orphans.is_empty() && self.unreadable.is_empty()
    }

    pub(super) fn none_orphan(&self) -> bool {
        self.orphans.is_empty()
    }

    pub(super) fn report(&self) {
        if !self.orphans.is_empty() {
            warn!("avatar images of users that don't exist:");
            for orphan in &self.orphans {
                warn!("  - {}", orphan.key);
            }
        }
        if !self.unreadable.is_empty() {
            warn!("avatar images that couldn't be checked, never deleted:");
            for image in &self.unreadable {
                warn!("  - {image}");
            }
        }
    }

    /// Deletes the orphans, and returns how many are still there because they
    /// couldn't be deleted or because the bucket is a backup's replica.
    ///
    /// # Errors
    ///
    /// It couldn't be told whether the bucket is a replica; nothing is deleted.
    pub(super) async fn delete(&self, backend: &dyn Backend) -> Result<usize> {
        if self.orphans.is_empty() {
            return Ok(0);
        }
        if replica_mark::is_replica(backend).await? {
            warn!(
                "this bucket is a backup's replica ({} is there): no avatar image is deleted from it",
                replica_mark::KEY
            );
            return Ok(self.orphans.len());
        }
        let mut deleted = 0;
        let mut failed = 0;
        for orphan in &self.orphans {
            let key = &orphan.key;
            match delete_orphan(backend, orphan).await {
                Ok(Cas::Ok) => deleted += 1,
                Ok(Cas::Conflict) => {
                    info!("{key} is in use since just now, so it was left as it is; run fsck again to see it");
                }
                Err(e) => {
                    warn!("{key} couldn't be deleted: {}", without_contents(&e));
                    failed += 1;
                }
            }
        }
        if deleted > 0 {
            info!("gitquarry: {deleted} avatar image(s) deleted.");
        }
        Ok(failed)
    }
}

/// Whose image is at `key`: `avatars/<username>`, or
/// `avatars/<32 hex digits>/<username>` in a bucket that a later version has
/// written to. `None` for anything else, which isn't known to be an avatar.
fn owner_of(key: &str) -> Option<&str> {
    let object = key.strip_prefix(AVATARS)?;
    let username = match object.split_once('/') {
        None => object,
        Some((id, username)) if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) => username,
        Some(_) => return None,
    };
    (!username.is_empty() && !username.contains('/')).then_some(username)
}

/// The etag of the image at `key` if `username` doesn't exist. The image is read
/// first: an account created after the check stores its own under another etag.
async fn orphan_etag(backend: &dyn Backend, username: &str, key: &str) -> Result<Option<String>> {
    let (_image, etag) = backend.get_uncached(key).await?;
    let exists = exists(backend, username).await?;
    Ok(etag.filter(|_| !exists))
}

async fn delete_orphan(backend: &dyn Backend, orphan: &Orphan) -> Result<Cas> {
    if exists(backend, &orphan.username).await? {
        return Ok(Cas::Conflict);
    }
    backend.delete_cas(&orphan.key, &orphan.etag).await
}

async fn exists(backend: &dyn Backend, username: &str) -> Result<bool> {
    let (_record, etag) = backend.get_uncached(&User::COLLECTION.key(username)?).await?;
    Ok(etag.is_some())
}
