//! Secrets shared with sister instances that no sister is left for: unlinking a
//! peer missed them on the `files` engine, which lists them under another key
//! than the one they are sealed for. What another instance took for a proof of
//! identity stays in the bucket, and nothing would ever delete it.

use anyhow::{Context, Result};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::migrations;
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_wire::without_contents;
use s3db::Collection;
use serde_json::Value;
use tracing::{info, warn};

/// `gitquarry_federation::access::peer_tokens`, which this crate can't depend
/// on: one collection per uid, and the instance's own uid is empty.
const PEER_TOKENS: &str = ".conf/peer-tokens/";
/// `gitquarry_federation::entities::Peer`'s collection.
const PEERS: Collection = Collection::new(".conf/peers").without_history();

struct Orphan {
    peer: String,
    /// As listed: with one slash on `files`, or in a bucket copied from it.
    key: String,
    etag: String,
}

#[derive(Default)]
pub(super) struct SisterSecrets {
    orphans: Vec<Orphan>,
    unreadable: Vec<String>,
}

impl SisterSecrets {
    /// # Errors
    ///
    /// The bucket couldn't be opened or listed. A secret that doesn't open, or
    /// whose peer doesn't, is reported instead and never deleted.
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        let keys = list_all_keys(backend, PEER_TOKENS)
            .await
            .context("listing the secrets shared with sister instances")?;
        let own: Vec<(String, String)> = keys
            .into_iter()
            .filter_map(|key| Some((peer_of(&key)?.to_string(), key)))
            .collect();
        let mut found = SisterSecrets::default();
        if own.is_empty() {
            return Ok(found);
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        migrations::ensure_readable(backend, &cipher).await?;
        for (peer, key) in own {
            match orphan_etag(backend, &cipher, &peer, &key).await {
                Ok(Some(etag)) => found.orphans.push(Orphan { peer, key, etag }),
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
            warn!("secrets shared with a sister instance that is unlinked, or no sister any more:");
            for orphan in &self.orphans {
                warn!("  - {}", orphan.peer);
            }
        }
        if !self.unreadable.is_empty() {
            warn!("secrets of sister instances that couldn't be checked, never deleted:");
            for secret in &self.unreadable {
                warn!("  - {secret}");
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
                "this bucket is a backup's replica ({} is there): no sister secret is deleted from it",
                replica_mark::KEY
            );
            return Ok(self.orphans.len());
        }
        let mut deleted = 0;
        let mut failed = 0;
        for Orphan { peer, key, etag } in &self.orphans {
            // A handshake started since stored its own secret over this one.
            match backend.delete_cas(key, etag).await {
                Ok(Cas::Ok) => deleted += 1,
                Ok(Cas::Conflict) => {
                    info!("the secret of {peer} changed just now, so it was left as it is; run fsck again to see it");
                }
                Err(e) => {
                    warn!("the secret of {peer} couldn't be deleted: {}", without_contents(&e));
                    failed += 1;
                }
            }
        }
        if deleted > 0 {
            info!("gitquarry: {deleted} sister secret(s) deleted.");
        }
        Ok(failed)
    }
}

/// The peer whose sister secret is at `key`, `None` for a user's credential or
/// an archived copy.
fn peer_of(key: &str) -> Option<&str> {
    let rest = key.strip_prefix(PEER_TOKENS)?;
    let name = rest.strip_prefix('/').unwrap_or(rest).strip_suffix(".json")?;
    (!name.contains('/')).then_some(name)
}

/// The etag of the secret at `key` if nothing uses it: `peer` isn't linked, is
/// no sister nor being made one, or was linked anew since, which binds a secret
/// to the new link.
///
/// # Errors
///
/// The secret or the peer's record doesn't open or parse, so nothing says that
/// it isn't in use.
async fn orphan_etag(backend: &dyn Backend, cipher: &Cipher, peer: &str, key: &str) -> Result<Option<String>> {
    let (sealed, Some(etag)) = backend.get(key).await? else {
        return Ok(None);
    };
    // Only that it opens is needed of one under the listed key alone.
    cipher.open(&format!("{PEER_TOKENS}/{peer}.json"), &sealed)?;
    let (linked, _) = PEERS
        .get::<Value>(backend, cipher, peer)
        .await
        .with_context(|| format!("reading the peer {peer}"))?;
    let is_sister = |linked: &Value| {
        ["sister_requested", "sister_confirmed"]
            .iter()
            .any(|flag| linked[flag].as_bool().unwrap_or(false))
    };
    let Some(linked) = linked.filter(is_sister) else {
        return Ok(Some(etag));
    };
    let (secret, _) = Collection::new(PEER_TOKENS)
        .without_history()
        .get::<Value>(backend, cipher, peer)
        .await
        .with_context(|| format!("reading the secret of {peer}"))?;
    let of_this_link = secret.is_none_or(|secret| {
        secret["peer_link_id"].as_str().unwrap_or_default() == linked["link_id"].as_str().unwrap_or_default()
    });
    Ok((!of_this_link).then_some(etag))
}
