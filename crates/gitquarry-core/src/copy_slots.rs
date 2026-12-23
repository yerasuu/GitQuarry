//! How many repos are copied at once: forks, repos made from a template and
//! forks from a peer. Each moves a whole repo through this process, may take
//! minutes and goes on when whoever asked for it leaves, so without a limit
//! one user could keep as many running as they cared to ask for.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

/// Fixed rather than configurable by the owner's decision (#810).
pub const MAX_COPIES_PER_USER: usize = 2;

/// Across every user, [`MAX_COPIES_PER_USER`] included.
pub const MAX_COPIES: usize = 4;

/// How long a copy waits for its turn before it is refused with
/// [`TooManyCopies`].
pub const COPY_QUEUE_WAIT: Duration = Duration::from_secs(30);

/// Counts per `AppContext`, so per server process.
#[derive(Debug)]
pub struct CopySlots {
    server: Semaphore,
    /// Each user's own slots, by username, while any is taken or waited for.
    users: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl Default for CopySlots {
    fn default() -> Self {
        CopySlots {
            server: Semaphore::new(MAX_COPIES),
            users: Mutex::default(),
        }
    }
}

/// The right to run one copy, until dropped.
#[derive(Debug)]
pub struct CopySlot<'a> {
    _user: OwnedSemaphorePermit,
    _server: SemaphorePermit<'a>,
}

/// No slot came free within [`COPY_QUEUE_WAIT`]; nothing was copied. `Display`
/// is the [`gitquarry_i18n::Locale::DEFAULT`] sentence.
#[derive(Debug)]
pub struct TooManyCopies;

impl TooManyCopies {
    pub fn message(&self, locale: gitquarry_i18n::Locale) -> String {
        gitquarry_i18n::shared::repo::too_many_copies(locale)
    }
}

impl std::fmt::Display for TooManyCopies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message(gitquarry_i18n::Locale::DEFAULT))
    }
}

impl std::error::Error for TooManyCopies {}

impl CopySlots {
    /// Waits for `username`'s turn, in order of arrival. Dropping the future
    /// gives up the place in the queue.
    ///
    /// # Errors
    ///
    /// [`TooManyCopies`] after [`COPY_QUEUE_WAIT`].
    pub async fn take(&self, username: &str) -> Result<CopySlot<'_>, TooManyCopies> {
        // The user's share first: queueing for it must not hold a slot the
        // other users could have.
        let slot = async {
            let user = self.of_user(username).acquire_owned().await.ok()?;
            let server = self.server.acquire().await.ok()?;
            Some(CopySlot {
                _user: user,
                _server: server,
            })
        };
        tokio::time::timeout(COPY_QUEUE_WAIT, slot)
            .await
            .ok()
            .flatten()
            .ok_or(TooManyCopies)
    }

    fn of_user(&self, username: &str) -> Arc<Semaphore> {
        let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        // A semaphore in use has a permit or a waiter holding its `Arc`; the
        // rest would pile up, one per user who ever made a copy.
        users.retain(|_, slots| Arc::strong_count(slots) > 1);
        Arc::clone(
            users
                .entry(username.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(MAX_COPIES_PER_USER))),
        )
    }
}
