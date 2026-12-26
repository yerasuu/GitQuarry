//! Avatar images that no user has in use. Versions up to 0.7 deleted a user
//! without their image, and one that was replaced or removed stays if the bucket
//! refuses the delete or the server is killed before it. No page shows them, but
//! they are still somebody's data.

use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::migrations;
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_wire::without_contents;
use s3db::Entity;
use std::collections::BTreeMap;
use tracing::{info, warn};

const AVATARS: &str = "avatars/";
const READS_AT_ONCE: usize = 16;

struct Orphan {
    key: String,
    username: String,
    etag: String,
    user_exists: bool,
}

#[derive(Default)]
pub(super) struct OrphanAvatars {
    orphans: Vec<Orphan>,
    unreadable: Vec<String>,
    /// `None` in a bucket with no avatars, which may have no key yet.
    cipher: Option<Cipher>,
}

impl OrphanAvatars {
    /// # Errors
    ///
    /// The bucket couldn't be opened or listed. An image that can't be checked,
    /// as all those of a user whose record can't be read, is reported instead
    /// and never deleted.
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        let images = list_all_keys(backend, AVATARS)
            .await
            .context("listing the avatar images")?;
        let mut found = OrphanAvatars::default();
        let mut by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for key in images {
            if let Some(owner) = owner_of(&key) {
                by_owner.entry(owner.to_string()).or_default().push(key);
            }
        }
        if by_owner.is_empty() {
            return Ok(found);
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        // A bucket of a later version may keep its users where this one doesn't look.
        migrations::ensure_readable(backend, &cipher).await?;
        let opened = &cipher;
        let mut reads = stream::iter(by_owner)
            .map(|(username, keys)| async move {
                let read = read_user(backend, opened, &username).await;
                (username, keys, read)
            })
            .buffered(READS_AT_ONCE);
        while let Some((username, keys, read)) = reads.next().await {
            let user = match read {
                Ok(user) => user.map(|(user, _etag)| user),
                Err(e) => {
                    let why = without_contents(&e).to_string();
                    found
                        .unreadable
                        .extend(keys.into_iter().map(|key| format!("{key}: {why}")));
                    continue;
                }
            };
            for key in keys {
                if user.as_ref().is_some_and(|user| uses(user, &key)) {
                    continue;
                }
                match backend.get_uncached(&key).await {
                    Ok((_image, Some(etag))) => found.orphans.push(Orphan {
                        key,
                        username: username.clone(),
                        etag,
                        user_exists: user.is_some(),
                    }),
                    Ok((_, None)) => {}
                    Err(e) => found.unreadable.push(format!("{key}: {}", without_contents(&e))),
                }
            }
        }
        drop(reads);
        found.cipher = Some(cipher);
        Ok(found)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.orphans.is_empty() && self.unreadable.is_empty()
    }

    pub(super) fn none_orphan(&self) -> bool {
        self.orphans.is_empty()
    }

    pub(super) fn report(&self) {
        for (user_exists, what) in [
            (false, "avatar images of users that don't exist:"),
            (
                true,
                "avatar images that their user replaced or removed, or never got to use:",
            ),
        ] {
            let mut keys = self
                .orphans
                .iter()
                .filter(|orphan| orphan.user_exists == user_exists)
                .map(|orphan| &orphan.key)
                .peekable();
            if keys.peek().is_some() {
                warn!("{what}");
            }
            for key in keys {
                warn!("  - {key}");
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
        let Some(cipher) = self.cipher.as_ref().filter(|_| !self.orphans.is_empty()) else {
            return Ok(0);
        };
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
            match delete_orphan(backend, cipher, orphan).await {
                Ok(Cas::Ok) => deleted += 1,
                Ok(Cas::Conflict) => {
                    info!("{key} or its user changed just now, so it was left as it is; run fsck again to see it");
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

/// Whose image is at `key`: `avatars/<32 hex digits>/<username>`, or
/// `avatars/<username>` as versions up to 0.7 stored it. `None` for anything
/// else, which isn't known to be an avatar.
fn owner_of(key: &str) -> Option<&str> {
    let object = key.strip_prefix(AVATARS)?;
    let username = match object.split_once('/') {
        None => object,
        Some((id, username)) if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) => username,
        Some(_) => return None,
    };
    (!username.is_empty() && !username.contains('/')).then_some(username)
}

fn uses(user: &User, key: &str) -> bool {
    user.avatar_content_type.is_some() && key.strip_prefix(AVATARS) == Some(user.avatar_object_name())
}

/// The record as it is stored now, and its etag. `None` if there is no such user.
async fn read_user(backend: &dyn Backend, cipher: &Cipher, username: &str) -> Result<Option<(User, String)>> {
    backend.evict(&User::COLLECTION.key(username)?);
    let (user, etag) = access::get_user(backend, cipher, username).await?;
    Ok(user.zip(etag))
}

/// Of a user who exists, the record is written again first, as it was. An upload
/// stores its image before the record that names it, so one under way looks
/// unused; it read the record before storing the image, and with another etag
/// there its own write is refused instead of naming a deleted image.
async fn delete_orphan(backend: &dyn Backend, cipher: &Cipher, orphan: &Orphan) -> Result<Cas> {
    let Orphan {
        key, username, etag, ..
    } = orphan;
    if let Some((user, user_etag)) = read_user(backend, cipher, username).await?
        && (uses(&user, key) || access::put_user(backend, cipher, &user, Some(&user_etag)).await? == Cas::Conflict)
    {
        return Ok(Cas::Conflict);
    }
    backend.delete_cas(key, etag).await
}
