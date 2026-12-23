//! The repo names this process is creating a repo under right now.
//!
//! A claim in the bucket with no manifest behind it reads as a dead one, free
//! to be taken over, and a copy has no manifest until its last step. Without
//! this, asking again for a copy that takes minutes takes the name away from
//! the one under way, which copies to the end only to be thrown away, and
//! each further try adds another.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

/// In memory because only a live process can finish a creation: a claim left
/// by one that died has to stay free to take. The cost is that another
/// instance over the same bucket can still take the name over;
/// `storage::settings::confirm_repo_name` keeps that to one winner.
#[derive(Debug, Default)]
pub struct NamesInCreation {
    names: Mutex<HashSet<String>>,
}

impl NamesInCreation {
    /// `None` while someone else holds `full_name`. Whoever claims a repo name
    /// in the bucket holds it here from before the claim until the repo has
    /// its manifest.
    #[must_use]
    pub fn hold(&self, full_name: &str) -> Option<HeldName<'_>> {
        let full_name = full_name.to_owned();
        let mut names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
        // No `HeldName` may exist for a refused name: dropping it would lock
        // `names` again, and free the name under whoever holds it.
        if !names.insert(full_name.clone()) {
            return None;
        }
        Some(HeldName { names: self, full_name })
    }
}

/// A name nobody else in this process can create a repo under, until dropped.
#[derive(Debug)]
pub struct HeldName<'a> {
    names: &'a NamesInCreation,
    full_name: String,
}

impl Drop for HeldName<'_> {
    fn drop(&mut self) {
        let mut names = self.names.names.lock().unwrap_or_else(PoisonError::into_inner);
        names.remove(&self.full_name);
    }
}
