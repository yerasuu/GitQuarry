//! What the repo index shows besides the repos: LISTs that no backend cache
//! absorbs, on the page anonymous visitors and crawlers hit most.
//!
//! Only instance-wide data belongs here, never anything read for a viewer:
//! one visitor's read answers the next one's request.

use crate::app::AppContext;
use crate::storage::audit::{self, AuditEntry};
use anyhow::Result;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(10);

/// Backs [`AppContext::user_count`] and [`AppContext::code_activity`].
#[derive(Debug, Default)]
pub struct HomePageCache {
    user_count: Slot<usize>,
    code_activity: Slot<Arc<[AuditEntry]>>,
}

#[derive(Debug)]
struct Slot<T>(Mutex<Option<(Instant, T)>>);

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T: Clone> Slot<T> {
    fn fresh(&self) -> Option<T> {
        let cached = self.0.lock().expect("cache mutex poisoned");
        cached
            .as_ref()
            .filter(|(at, _)| at.elapsed() < TTL)
            .map(|(_, value)| value.clone())
    }

    fn store(&self, value: T) {
        *self.0.lock().expect("cache mutex poisoned") = Some((Instant::now(), value));
    }
}

impl AppContext {
    /// How many accounts exist, up to a few seconds old.
    ///
    /// # Errors
    /// If the users cannot be listed; a failure is not cached.
    pub async fn user_count(&self) -> Result<usize> {
        if let Some(count) = self.home_page_cache.user_count.fresh() {
            return Ok(count);
        }
        let count = crate::auth::access::list_usernames(self.backend().as_ref())
            .await?
            .len();
        self.home_page_cache.user_count.store(count);
        Ok(count)
    }

    /// The releases and merged merge requests among the recent audit
    /// entries, newest first, up to a few seconds old.
    ///
    /// Covers **every** repo, private ones included: the caller must drop
    /// each entry whose target its viewer may not see before showing it.
    ///
    /// # Errors
    /// If the audit log cannot be listed; a failure is not cached.
    pub async fn code_activity(&self) -> Result<Arc<[AuditEntry]>> {
        if let Some(entries) = self.home_page_cache.code_activity.fresh() {
            return Ok(entries);
        }
        let entries: Arc<[AuditEntry]> = audit::list_recent(&self.backend(), &self.cipher)
            .await?
            .into_iter()
            .filter(|e| matches!(e.action.as_str(), "release.create" | "merge_request.merge"))
            .collect();
        self.home_page_cache.code_activity.store(Arc::clone(&entries));
        Ok(entries)
    }
}
