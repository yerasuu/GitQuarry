//! Index entries of access tokens that no longer exist. A revocation that
//! couldn't delete the entry purged the token's archived copy all the same up
//! to 0.7, and nothing else names the entry. It opens nothing, but it holds the
//! hash of the token's secret in its key.

use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::migrations;
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_wire::without_contents;
use s3db::{Collection, get_json_uncached};
use serde_json::Value;
use tracing::{info, warn};

/// `gitquarry_federation::entities::AccessToken` can't be named here: this
/// crate doesn't depend on that one.
static TOKENS: [(&str, Collection); 2] = [
    ("access token", Collection::new(".conf/pat").without_history()),
    ("federation token", Collection::new(".conf/tokens").without_history()),
];
/// Where `s3db::txn::run` keeps the record of each batch it hasn't finished.
const UNFINISHED_BATCHES: &str = ".conf/txn/";
const READS_AT_ONCE: usize = 16;

struct Entry {
    kind: &'static str,
    tokens: &'static Collection,
    key: String,
    hash: String,
}

struct Orphan {
    entry: Entry,
    uid: String,
    etag: String,
}

#[derive(Default)]
pub(super) struct TokenEntries {
    orphans: Vec<Orphan>,
    unreadable: Vec<String>,
    /// `None` in a bucket with no tokens, which may have no key yet.
    cipher: Option<Cipher>,
}

impl TokenEntries {
    /// # Errors
    ///
    /// The bucket couldn't be opened or listed. An entry that can't be checked
    /// is reported instead and never deleted.
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        let mut entries = Vec::new();
        for (kind, tokens) in &TOKENS {
            let index = format!("{}.index/token_hash/", tokens.prefix);
            let keys = list_all_keys(backend, &index)
                .await
                .with_context(|| format!("listing {index}"))?;
            entries.extend(keys.into_iter().filter_map(|key| {
                let hash = key.strip_prefix(&index)?.strip_suffix(".json")?.to_string();
                Some(Entry {
                    kind,
                    tokens,
                    key,
                    hash,
                })
            }));
        }
        let mut found = TokenEntries::default();
        if entries.is_empty() {
            return Ok(found);
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        // A bucket of a later version may keep its tokens where this one doesn't look.
        migrations::ensure_readable(backend, &cipher).await?;
        let opened = &cipher;
        let mut checks = stream::iter(entries)
            .map(|entry| async move {
                let orphan = orphan_of(backend, opened, &entry).await;
                (entry, orphan)
            })
            .buffered(READS_AT_ONCE);
        while let Some((entry, orphan)) = checks.next().await {
            match orphan {
                Ok(Some((uid, etag))) => found.orphans.push(Orphan { entry, uid, etag }),
                Ok(None) => {}
                Err(e) => found
                    .unreadable
                    .push(format!("{}: {}", entry.key, without_contents(&e))),
            }
        }
        drop(checks);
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
        if !self.orphans.is_empty() {
            warn!("index entries of access tokens that no longer exist:");
            for Orphan { entry, uid, .. } in &self.orphans {
                warn!("  - {} {uid}", entry.kind);
            }
        }
        if !self.unreadable.is_empty() {
            warn!("index entries of access tokens that couldn't be checked, never deleted:");
            for entry in &self.unreadable {
                warn!("  - {entry}");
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
                "this bucket is a backup's replica ({} is there): no index entry is deleted from it",
                replica_mark::KEY
            );
            return Ok(self.orphans.len());
        }
        let mut deleted = 0;
        let mut failed = 0;
        for orphan in &self.orphans {
            let Orphan { entry, uid, .. } = orphan;
            match delete_orphan(backend, cipher, orphan).await {
                Ok(Cas::Ok) => deleted += 1,
                Ok(Cas::Conflict) => {
                    info!(
                        "the index entry of {} {uid} changed just now, so it was left as it is; run fsck again to see it",
                        entry.kind
                    );
                }
                Err(e) => {
                    warn!(
                        "the index entry of {} {uid} couldn't be deleted: {}",
                        entry.kind,
                        without_contents(&e)
                    );
                    failed += 1;
                }
            }
        }
        if deleted > 0 {
            info!("gitquarry: {deleted} index entr(y/ies) of revoked tokens deleted.");
        }
        Ok(failed)
    }
}

/// Looked at once more: a restore may have brought the token back since.
async fn delete_orphan(backend: &dyn Backend, cipher: &Cipher, orphan: &Orphan) -> Result<Cas> {
    match orphan_of(backend, cipher, &orphan.entry).await? {
        Some((_, etag)) if etag == orphan.etag => backend.delete_cas(&orphan.entry.key, &etag).await,
        _ => Ok(Cas::Conflict),
    }
}

/// The uid that `entry` leads to and the etag of the entry, if no token there
/// has its hash nor is going to.
///
/// Where the store has no transactions, a token being created has its entry
/// before its record, since `s3db::txn::run` writes in key order. The record of
/// that batch is there from before the first write until after the last, so it
/// has to be looked for between reading the entry and reading the token: with
/// none by then, the token is either stored already or never will be.
///
/// # Errors
///
/// The entry, the token or an unfinished batch couldn't be read, so nothing
/// says that the entry isn't in use.
async fn orphan_of(backend: &dyn Backend, cipher: &Cipher, entry: &Entry) -> Result<Option<(String, String)>> {
    let (pointer, Some(etag)) = get_json_uncached::<Value>(backend, &entry.key, cipher).await? else {
        return Ok(None);
    };
    let uid = pointer["key"].as_str().context("it doesn't say which token it is of")?;
    // First without the batches, which nearly every entry can be told without.
    if is_live(backend, cipher, entry, uid).await?
        || is_being_created(backend, cipher, &entry.key).await?
        || is_live(backend, cipher, entry, uid).await?
    {
        return Ok(None);
    }
    Ok(Some((uid.to_string(), etag)))
}

async fn is_live(backend: &dyn Backend, cipher: &Cipher, entry: &Entry, uid: &str) -> Result<bool> {
    let (token, etag) = get_json_uncached::<Value>(backend, &entry.tokens.key(uid)?, cipher)
        .await
        .with_context(|| format!("reading the {} {uid}", entry.kind))?;
    Ok(etag.is_some() && token["token_hash"].as_str() == Some(&entry.hash))
}

/// Whether an unfinished batch writes `key`. One left by a crash does too, until
/// the server's own sweep has undone it, entry included.
async fn is_being_created(backend: &dyn Backend, cipher: &Cipher, key: &str) -> Result<bool> {
    for record in list_all_keys(backend, UNFINISHED_BATCHES).await? {
        let (batch, etag) = get_json_uncached::<Value>(backend, &record, cipher)
            .await
            .with_context(|| format!("reading the unfinished batch {record}"))?;
        if etag.is_none() {
            continue;
        }
        let writes = batch["ops"]
            .as_array()
            .with_context(|| format!("the unfinished batch {record} doesn't say what it writes"))?;
        if writes.iter().any(|write| write["key"].as_str() == Some(key)) {
            return Ok(true);
        }
    }
    Ok(false)
}
