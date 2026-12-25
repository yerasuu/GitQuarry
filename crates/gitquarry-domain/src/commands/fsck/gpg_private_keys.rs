//! Accounts that hold a private GPG key. Up to 0.7 the key form stored
//! whatever `gpg` could import, and it imports a private key too, so one
//! pasted by mistake is still in the user's record.
//!
//! Never prints a key. Removing one stops its signatures from showing as
//! verified, so it is only done with `--apply`.

use crate::commands::operator;
use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::migrations;
use gitquarry_core::storage::{Backend, audit};
use gitquarry_wire::without_contents;
use tracing::{info, warn};

const READS_AT_ONCE: usize = 16;

struct Holder {
    username: String,
    fingerprints: Vec<String>,
}

#[derive(Default)]
pub(super) struct GpgPrivateKeys {
    holders: Vec<Holder>,
    unreadable: Vec<String>,
    /// `None` in a bucket with no users, which may have no key yet.
    cipher: Option<Cipher>,
}

impl GpgPrivateKeys {
    /// # Errors
    ///
    /// The bucket couldn't be opened or listed. A user that can't be read is
    /// reported instead.
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        let usernames = access::list_usernames(backend).await?;
        let mut found = GpgPrivateKeys::default();
        if usernames.is_empty() {
            return Ok(found);
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        migrations::ensure_readable(backend, &cipher).await?;
        let opened = &cipher;
        let mut reads = stream::iter(usernames)
            .map(|name| async move {
                let read = access::get_user(backend, opened, &name).await;
                (name, read)
            })
            .buffered(READS_AT_ONCE);
        while let Some((username, read)) = reads.next().await {
            match read {
                Ok((user, _etag)) => {
                    let fingerprints: Vec<String> = user
                        .into_iter()
                        .flat_map(|user| user.gpg_keys)
                        .filter(|key| gitquarry_gpg::holds_private_key(&key.armored))
                        .map(|key| key.fingerprint)
                        .collect();
                    if !fingerprints.is_empty() {
                        found.holders.push(Holder { username, fingerprints });
                    }
                }
                Err(e) => found
                    .unreadable
                    .push(format!("user {username}: {}", without_contents(&e))),
            }
        }
        drop(reads);
        found.cipher = Some(cipher);
        Ok(found)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.holders.is_empty() && self.unreadable.is_empty()
    }

    pub(super) fn report(&self) {
        if !self.holders.is_empty() {
            warn!(
                "accounts whose stored GPG key is a private one (its owner should take it as exposed and revoke it; \
                 --apply removes it, but snapshots and replicas made before keep it):"
            );
            for Holder { username, fingerprints } in &self.holders {
                for fingerprint in fingerprints {
                    warn!("  - {username}: {fingerprint}");
                }
            }
        }
        if !self.unreadable.is_empty() {
            warn!("couldn't be read, so the check of private GPG keys may lack some:");
            for record in &self.unreadable {
                warn!("  - {record}");
            }
        }
    }

    /// Removes them, and returns how many accounts may still hold one: those it
    /// failed on, those that couldn't be read, and all of them on a backup's
    /// replica.
    ///
    /// # Errors
    ///
    /// It couldn't be told whether the bucket is a replica; nothing is removed.
    pub(super) async fn remove(&self, backend: &dyn Backend) -> Result<usize> {
        let unread = self.unreadable.len();
        let Some(cipher) = self.cipher.as_ref().filter(|_| !self.holders.is_empty()) else {
            return Ok(unread);
        };
        if replica_mark::is_replica(backend).await? {
            warn!(
                "this bucket is a backup's replica ({} is there): no private GPG key is removed from it",
                replica_mark::KEY
            );
            return Ok(unread + self.holders.len());
        }
        let actor = operator::actor();
        let mut removed = 0;
        let mut failed = 0;
        for Holder { username, .. } in &self.holders {
            match user::remove_private_gpg_keys(backend, cipher, username).await {
                Ok(fingerprints) => {
                    removed += fingerprints.len();
                    for fingerprint in fingerprints {
                        let action = "user.remove_gpg_key";
                        audit::record(backend, cipher, &actor, action, username, Some(fingerprint)).await;
                    }
                }
                Err(e) => {
                    warn!(
                        "the private GPG key of {username} couldn't be removed: {}",
                        without_contents(&e)
                    );
                    failed += 1;
                }
            }
        }
        if removed > 0 {
            info!(
                "gitquarry: {removed} private GPG key(s) removed. Snapshots and replicas made before keep them: their \
                 owners should revoke them."
            );
        }
        Ok(unread + failed)
    }
}
