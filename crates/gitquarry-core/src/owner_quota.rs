//! Room in an owner's storage quota for what is about to become theirs: a
//! whole repo (a fork, a repo from a template, a fork from a peer or a move), a
//! release asset or a Git LFS object. Its size is known before anything is
//! stored, so unlike the "already over" gate of a push
//! ([`crate::auth::access::check_quota`]) it is weighed against the room left.
//!
//! Either counts in the bucket only once it is stored, minutes after it was
//! weighed, so until then its bytes are held here: otherwise several at once
//! would each be weighed as if the others weren't coming. In memory, so it
//! doesn't see what another instance over the same bucket is storing.

use crate::app::AppContext;
use crate::auth::access;
use crate::storage::entities::OwnerRef;
use crate::storage::settings::sum_owner_repo_bytes;
use crate::storage::uid::Uid;
use anyhow::Result;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// The repo, asset or LFS object doesn't fit in what is left of its new owner's quota;
/// nothing was stored. `Display` is the [`gitquarry_i18n::Locale::DEFAULT`] sentence, for
/// someone who may see the owner's usage.
#[derive(Debug)]
pub struct OverQuota {
    /// Its size, or 0 when the owner had no room for any.
    pub incoming: u64,
    /// What is stored, plus what is held for what is on its way.
    pub used: u64,
    pub limit: u64,
}

impl OverQuota {
    pub fn message(&self, locale: gitquarry_i18n::Locale) -> String {
        gitquarry_i18n::shared::repo::copy_over_quota(locale, self.used, self.limit)
    }
}

impl std::fmt::Display for OverQuota {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message(gitquarry_i18n::Locale::DEFAULT))
    }
}

impl std::error::Error for OverQuota {}

/// Bytes on their way to each owner, by the owner's uid.
#[derive(Debug, Default)]
pub struct IncomingBytes {
    by_owner: Mutex<HashMap<Uid, u64>>,
}

impl IncomingBytes {
    fn held(&self, owner: &OwnerRef) -> u64 {
        let (OwnerRef::User(owner) | OwnerRef::Group(owner)) = owner;
        let by_owner = self.by_owner.lock().unwrap_or_else(PoisonError::into_inner);
        by_owner.get(owner).copied().unwrap_or_default()
    }

    /// Holds `bytes` for `owner` and answers how many others already held.
    fn hold(&self, owner: &OwnerRef, bytes: u64) -> (HeldRoom<'_>, u64) {
        let (OwnerRef::User(owner) | OwnerRef::Group(owner)) = owner;
        let mut by_owner = self.by_owner.lock().unwrap_or_else(PoisonError::into_inner);
        let held = by_owner.entry(owner.clone()).or_default();
        let others = *held;
        // Only what was added is given back, so a sum at the ceiling can't
        // free bytes that others hold.
        let bytes = bytes.min(u64::MAX - others);
        *held += bytes;
        let room = HeldRoom {
            incoming: self,
            owner: owner.clone(),
            bytes,
        };
        (room, others)
    }
}

/// What an owner with a limit has taken of it: stored, plus held for what is on
/// its way.
#[derive(Debug)]
pub(crate) struct Usage {
    used: u64,
    limit: u64,
}

impl Usage {
    /// Counts `incoming` bytes more, if they fit. None at all always fit, also
    /// for an owner already over the limit.
    ///
    /// # Errors
    ///
    /// [`OverQuota`], and nothing more is counted.
    pub(crate) fn add(&mut self, incoming: u64) -> Result<(), OverQuota> {
        let Usage { used, limit } = *self;
        let total = used.saturating_add(incoming);
        if incoming > 0 && total > limit {
            return Err(OverQuota { incoming, used, limit });
        }
        self.used = total;
        Ok(())
    }
}

/// `owner`'s usage now, `None` if they have no limit. Holds nothing, so only
/// for refusing early: what stores something takes [`hold_room`] first.
///
/// # Errors
///
/// A failed read of the limit or the usage.
pub(crate) async fn usage(ctx: &AppContext, owner: &OwnerRef) -> Result<Option<Usage>> {
    let backend = ctx.backend();
    let Some(limit) = access::quota_limit(backend.as_ref(), &ctx.cipher, owner).await? else {
        return Ok(None);
    };
    let stored = sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, owner).await?;
    // Read after the sum, unlike in `hold_room`: what is stored in between is
    // missed, which `hold_room` makes up for, and never refused as counted twice.
    let used = stored.saturating_add(ctx.incoming_bytes.held(owner));
    Ok(Some(Usage { used, limit }))
}

/// Room for one repo, release asset or LFS object in its owner's quota, until
/// dropped. Whoever stores it keeps this until [`sum_owner_repo_bytes`] counts
/// it: a repo once it is in the owner's index, an asset once its release lists
/// it, an LFS object once the repo's `lfs_bytes` has it.
#[derive(Debug)]
#[must_use = "the room is given back as soon as this is dropped"]
pub struct HeldRoom<'a> {
    incoming: &'a IncomingBytes,
    owner: Uid,
    bytes: u64,
}

impl Drop for HeldRoom<'_> {
    fn drop(&mut self) {
        let mut by_owner = self.incoming.by_owner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = by_owner.get_mut(&self.owner) {
            *held = held.saturating_sub(self.bytes);
            if *held == 0 {
                by_owner.remove(&self.owner);
            }
        }
    }
}

/// Holds room for `incoming` bytes more in `owner`'s quota, `None` if they
/// have no limit. `incoming` is only awaited if they have one, as finding it
/// out may take a listing.
///
/// # Errors
///
/// [`OverQuota`], a failed read of the limit or the usage, or `incoming`'s own.
pub(crate) async fn hold_room<'a>(
    ctx: &'a AppContext,
    owner: &OwnerRef,
    incoming: impl Future<Output = Result<u64>>,
) -> Result<Option<HeldRoom<'a>>> {
    let backend = ctx.backend();
    let Some(limit) = access::quota_limit(backend.as_ref(), &ctx.cipher, owner).await? else {
        return Ok(None);
    };
    let incoming = incoming.await?;
    // Held before the sum is read: what is stored in between is then counted
    // twice, which refuses too much for a moment, and never missed.
    let (room, others) = ctx.incoming_bytes.hold(owner, incoming);
    let stored = sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, owner).await?;
    let used = stored.saturating_add(others);
    Usage { used, limit }.add(incoming)?;
    Ok(Some(room))
}
