//! Accounts that hold a private GPG key. Up to 0.7 the key form stored
//! whatever `gpg` could import, and it imports a private key too, so one
//! pasted by mistake is still in the user's record.
//!
//! Never changes anything, and never prints a key: removing one stops its
//! signatures from showing as verified, which is for its owner or an
//! administrator to decide.

use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_core::auth::access;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::migrations;
use gitquarry_core::storage::Backend;
use tracing::warn;

const READS_AT_ONCE: usize = 16;

#[derive(Default)]
pub(super) struct GpgPrivateKeys {
    held: Vec<String>,
    unreadable: Vec<String>,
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
        let cipher = &cipher;
        let mut reads = stream::iter(&usernames)
            .map(|name| async move { (name, access::get_user(backend, cipher, name).await) })
            .buffered(READS_AT_ONCE);
        while let Some((name, read)) = reads.next().await {
            match read {
                Ok((user, _etag)) => found.held.extend(
                    user.into_iter()
                        .flat_map(|user| user.gpg_keys)
                        .filter(|key| gitquarry_gpg::holds_private_key(&key.armored))
                        .map(|key| format!("{name}: {}", key.fingerprint)),
                ),
                Err(e) => found.unreadable.push(format!("user {name}: {e:#}")),
            }
        }
        Ok(found)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.held.is_empty() && self.unreadable.is_empty()
    }

    pub(super) fn report(&self) {
        if !self.held.is_empty() {
            warn!(
                "accounts whose stored GPG key is a private one (its owner should take it as exposed; remove it on \
                 /_account/keys or with 'gitquarry user gpg-key remove NAME FINGERPRINT' and add the public one):"
            );
            for key in &self.held {
                warn!("  - {key}");
            }
        }
        if !self.unreadable.is_empty() {
            warn!("couldn't be read, so the check of private GPG keys may lack some:");
            for record in &self.unreadable {
                warn!("  - {record}");
            }
        }
    }
}
