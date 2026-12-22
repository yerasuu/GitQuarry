//! Limits how many nonexistent accounts one account can name (CWE-204).
//!
//! Granting a repo permission or adding a group member has to say when a
//! typed name matches nobody, so anyone with a repo or a group of their own
//! could walk a dictionary through it. Only names that miss are counted: past
//! [`MISSES_PER_MINUTE`] every name gets the same refusal, existing ones
//! included, since answering those would keep the enumeration going.

use crate::api::limits::Windows;
use crate::app::Locks;
use anyhow::Result;

/// Names matching nobody that one account may try per minute, over every
/// route together. Far above what mistyping takes.
pub const MISSES_PER_MINUTE: u32 = 10;

/// What [`UsernameLookups::find`] answered.
#[derive(Debug)]
pub enum Lookup<T> {
    Found(T),
    Unknown,
    /// Over the limit. The lookup did not run, so neither the answer nor its
    /// timing depends on the name.
    Refused {
        /// Seconds until the actor's window ends.
        retry_after: u64,
    },
}

/// The per-account counters, one per process, held by
/// [`crate::app::AppContext::username_lookups`]. In memory: a restart clears
/// them, as with [`crate::app::LoginAttempts`].
#[derive(Debug, Default)]
pub struct UsernameLookups {
    misses: Windows,
    turns: Locks,
}

impl UsernameLookups {
    /// Runs `lookup`, which resolves a name `actor` (a username) typed, unless
    /// `actor` is over the limit; `None` from it counts as a miss.
    ///
    /// One actor's lookups run one at a time. Otherwise a burst sent at once
    /// would all pass the check before its first miss was counted, and counting
    /// each before its outcome is known would refuse an actor naming many
    /// existing accounts at once.
    ///
    /// # Errors
    ///
    /// Whatever `lookup` fails with, which is not counted.
    pub async fn find<T>(&self, actor: &str, lookup: impl Future<Output = Result<Option<T>>>) -> Result<Lookup<T>> {
        let _turn = self.turns.lock(actor).await;
        let quota = self.misses.peek(actor, MISSES_PER_MINUTE);
        if quota.exceeded() {
            return Ok(Lookup::Refused {
                retry_after: quota.reset(),
            });
        }
        Ok(match lookup.await? {
            Some(found) => Lookup::Found(found),
            None => {
                self.misses.hit(actor, MISSES_PER_MINUTE);
                Lookup::Unknown
            }
        })
    }
}
