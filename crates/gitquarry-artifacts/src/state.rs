//! Shared state for every artifacts web handler — this crate's own,
//! deliberately unrelated to `gitquarry-core`'s `AppContext` (no shared type
//! between the two processes beyond `gitquarry-wire`'s DTOs), same posture
//! `gitquarry-federation`'s own `FederationState` already establishes.

use crate::config::Limits;
use crate::core_client::CoreClient;
use crate::storage::reclaim::Removals;
use gitquarry_wire::ipc::AcceptedTokens;
use s3db::{Backend, Cipher};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

#[derive(Clone)]
pub struct ArtifactsState {
    pub backend: Arc<dyn Backend>,
    pub cipher: Arc<Cipher>,
    pub core: CoreClient,
    pub limits: Limits,
    /// The shared secret (current, or previous during a rotation) every
    /// request to [`crate::web::router`] must carry, which is also what makes
    /// its identity headers trustworthy.
    pub accepted_tokens: Arc<AcceptedTokens>,
    pub(crate) removals: Arc<Removals>,
    downloads: Arc<Semaphore>,
    publishes: Arc<Semaphore>,
}

/// `Semaphore::new` panics past `Semaphore::MAX_PERMITS`, which a hand-built
/// [`Limits`] can ask for.
fn semaphore(permits: u64) -> Arc<Semaphore> {
    let permits = usize::try_from(permits)
        .unwrap_or(usize::MAX)
        .min(Semaphore::MAX_PERMITS);
    Arc::new(Semaphore::new(permits))
}

impl ArtifactsState {
    /// Sizes the download and publish slots from `limits`, which is why this
    /// is the only way to build one.
    pub fn new(
        backend: Arc<dyn Backend>,
        cipher: Arc<Cipher>,
        core: CoreClient,
        limits: Limits,
        accepted_tokens: AcceptedTokens,
    ) -> Self {
        ArtifactsState {
            backend,
            cipher,
            core,
            downloads: semaphore(limits.max_concurrent_downloads),
            publishes: semaphore(limits.max_concurrent_publishes),
            limits,
            removals: Arc::default(),
            accepted_tokens: Arc::new(accepted_tokens),
        }
    }

    /// One of `max_concurrent_downloads` slots, taken without waiting: a
    /// full server refuses rather than queues, since a queued request would
    /// still hold its connection. The slot is free again once the permit
    /// drops.
    ///
    /// # Errors
    ///
    /// [`TryAcquireError::NoPermits`] when every slot is taken.
    pub(crate) fn download_slot(&self) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        Arc::clone(&self.downloads).try_acquire_owned()
    }

    /// One of `max_concurrent_publishes` slots, as [`Self::download_slot`].
    ///
    /// # Errors
    ///
    /// [`TryAcquireError::NoPermits`] when every slot is taken.
    pub(crate) fn publish_slot(&self) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        Arc::clone(&self.publishes).try_acquire_owned()
    }
}

pub type State_ = axum::extract::State<Arc<ArtifactsState>>;
