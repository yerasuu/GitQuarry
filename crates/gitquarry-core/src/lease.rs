//! Work that only one server on a bucket may be doing at a time.
//!
//! During a blue-green deploy two processes serve the same bucket for a while
//! (#294), and each runs its own periodic tasks. [`crate::app::Locks`] only
//! excludes within one process, so what must not run twice (the scheduled
//! backup, the sync of a repo's external mirrors) takes a [`Lease`] first: an
//! object under [`PREFIX`], written with a compare-and-swap, that names its
//! holder and expires unless the holder keeps renewing it.
//!
//! The stored record and its compare-and-swap are `s3db`'s
//! [`WriterLease`]; what this adds is the renewal while the work runs, giving
//! it back when the work ends, and telling "somebody else has it" from "the
//! bucket didn't answer".
//!
//! It is not a fence: a holder that stalls past [`TTL`] can still be writing
//! when another instance takes over, and it only learns at its next renewal.
//! Expiry is judged by each instance's own clock against the time the holder
//! wrote, so the instances sharing a bucket must agree on the time to well
//! within [`TTL`].

use crate::crypto::Cipher;
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, REPOS_PREFIX, get_json, list_all_keys};
use anyhow::{Context, Result};
use s3db::lsm::{LeaseRecord, WriterLease};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Every lease is `<PREFIX>/<name>/WRITER-LEASE.json`. Never backed up
/// (`crate::backup::inventory`): it says what this bucket's servers are doing
/// right now.
pub const PREFIX: &str = ".conf/leases";

/// What a lease on a repo's mirror work is called, before `/` and the repo's uid.
pub const MIRROR_SYNC: &str = "mirror-sync";

/// How long a lease outlives its holder's last renewal: the wait before the
/// work of an instance that was killed can be taken over. A holder renews
/// three times within it, so two renewals in a row may fail before it is lost.
pub const TTL: Duration = Duration::from_secs(120);

/// A lease this process holds, renewed in the background until it is released
/// or dropped. Dropping it gives it back too, without waiting for that write.
#[must_use = "the lease is given back as soon as this is dropped"]
pub struct Lease {
    stop: CancellationToken,
    lost: CancellationToken,
    renewal: Option<JoinHandle<()>>,
}

impl Lease {
    /// Takes the lease `name`, or `None` while another holder's is alive: the
    /// same process counts as another holder, each call is its own. One whose
    /// holder stopped renewing for `ttl` is taken over.
    ///
    /// `name` ends up in a storage key, so it is the caller's own constant or
    /// an identifier already validated. Must be called from within the tokio
    /// runtime that will run the work, which is where the renewal runs.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be read or written. The caller must not do the
    /// work then: nothing says nobody else is.
    pub async fn try_acquire(
        backend: &Arc<dyn Backend>,
        cipher: &Arc<Cipher>,
        name: &str,
        ttl: Duration,
    ) -> Result<Option<Self>> {
        let root = format!("{PREFIX}/{name}");
        // Unique per call, not per process: `WriterLease::acquire` hands a
        // live lease back to whoever presents its holder id.
        let holder = format!("{}-{:016x}", std::process::id(), rand::random::<u64>());
        let held = match WriterLease::acquire(backend.as_ref(), cipher, &root, &holder, ttl).await {
            Ok(held) => held,
            Err(refused) => {
                // `acquire` answers a live lease and a failed request with
                // the same kind of error, so the record is what tells them apart.
                let current = WriterLease::current(backend.as_ref(), cipher, &root).await;
                if let Ok(Some(other)) = &current
                    && !other.is_expired(now_ms())
                {
                    debug!(lease = name, holder = %other.holder_id, "lease held by another instance");
                    return Ok(None);
                }
                return Err(refused.context(format!("taking the lease {name}")));
            }
        };
        let stop = CancellationToken::new();
        let lost = CancellationToken::new();
        let renewal = tokio::spawn(keep(
            held,
            Arc::clone(backend),
            Arc::clone(cipher),
            ttl,
            name.to_string(),
            stop.clone(),
            lost.clone(),
        ));
        Ok(Some(Self {
            stop,
            lost,
            renewal: Some(renewal),
        }))
    }

    /// Resolves once the lease is no longer this holder's: it went a whole
    /// TTL without a renewal that worked, so another instance may have taken
    /// it. Never resolves otherwise.
    pub async fn lost(&self) {
        self.lost.cancelled().await;
    }

    /// Runs `work` and gives the lease back. `None` when the lease was lost
    /// first: `work` is then dropped where it was, so it must survive that as
    /// it survives the process being killed.
    pub async fn run<T>(self, work: impl Future<Output = T>) -> Option<T> {
        let done = tokio::select! {
            done = work => Some(done),
            () = self.lost() => None,
        };
        self.release().await;
        done
    }

    /// Gives the lease back and waits until that is written, so whoever asks
    /// next finds it free.
    pub async fn release(mut self) {
        self.stop.cancel();
        if let Some(renewal) = self.renewal.take()
            && let Err(e) = renewal.await
        {
            warn!(error = %e, "lease renewal task ended badly, the lease is left to expire");
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

/// Renews `held` until `stop`, then gives it back. Ends early, cancelling
/// `lost`, once a TTL has passed without a renewal that worked.
async fn keep(
    mut held: WriterLease,
    backend: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
    ttl: Duration,
    name: String,
    stop: CancellationToken,
    lost: CancellationToken,
) {
    let mut ticker = tokio::time::interval(ttl / 3);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The first tick of an interval is immediate, and the lease is new.
    ticker.tick().await;
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            _ = ticker.tick() => {}
        }
        let renewed = tokio::select! {
            // A renewal cut here may or may not have been written; the
            // release below reads the record again instead of trusting it.
            () = stop.cancelled() => break,
            renewed = held.renew(backend.as_ref(), &cipher) => renewed,
        };
        let Err(e) = renewed.context("renewing the lease") else {
            continue;
        };
        if !held.looks_valid() {
            warn!(lease = %name, error = %format!("{e:#}"), "lease lost: not renewed within its TTL");
            lost.cancel();
            return;
        }
        warn!(lease = %name, error = %format!("{e:#}"), "lease not renewed, trying again");
    }
    held.release(backend.as_ref(), &cipher).await;
}

/// A lease on the mirror work of a repo that no longer exists.
#[derive(Debug)]
pub struct OrphanLease {
    pub uid: Uid,
    etag: String,
}

fn mirror_lease_key(uid: &Uid) -> String {
    format!("{PREFIX}/{MIRROR_SYNC}/{uid}/WRITER-LEASE.json")
}

/// Every repo whose mirror work has a lease stored, alive or not, whether or not
/// the repo exists.
///
/// # Errors
///
/// The leases couldn't be listed.
pub async fn repos_with_mirror_lease(backend: &dyn Backend) -> Result<Vec<Uid>> {
    let prefix = format!("{PREFIX}/{MIRROR_SYNC}/");
    let keys = list_all_keys(backend, &prefix).await?;
    Ok(keys
        .iter()
        .filter_map(|key| key.strip_prefix(&prefix)?.strip_suffix("/WRITER-LEASE.json"))
        .filter(|uid| !uid.contains('/'))
        .map(|uid| Uid::from(uid.to_string()))
        .collect())
}

/// The expired leases on the mirror work of repos of which nothing is left. One
/// still alive isn't an orphan even so: its holder is finishing, and gives it
/// back itself. Nor is that of a repo that only lost its config or refs, which
/// may get them back.
///
/// # Errors
///
/// The leases or the repos couldn't be listed, or a lease couldn't be read.
pub async fn orphan_mirror_leases(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<OrphanLease>> {
    let mut orphans = Vec::new();
    for uid in repos_with_mirror_lease(backend).await? {
        let (record, etag) = get_json::<LeaseRecord>(backend, &mirror_lease_key(&uid), cipher)
            .await
            .with_context(|| format!("reading the lease on the mirrors of repo {uid}"))?;
        let Some(etag) = etag.filter(|_| record.is_expired(now_ms())) else {
            continue;
        };
        if list_all_keys(backend, &format!("{REPOS_PREFIX}/{uid}/"))
            .await?
            .is_empty()
        {
            orphans.push(OrphanLease { uid, etag });
        }
    }
    Ok(orphans)
}

/// Deletes the lease unless it changed since [`orphan_mirror_leases`] read it,
/// which is the `Conflict`: somebody holds it again.
///
/// # Errors
///
/// The bucket refused or failed.
pub async fn remove_orphan(backend: &dyn Backend, orphan: &OrphanLease) -> Result<Cas> {
    backend.delete_cas(&mirror_lease_key(&orphan.uid), &orphan.etag).await
}
