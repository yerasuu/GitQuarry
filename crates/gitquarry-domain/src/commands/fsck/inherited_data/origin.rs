//! When a repo was made and from what, as the audit trail tells it.
//!
//! The trail names repos, not uids, and a name changes hands: a repo is
//! followed back through its moves, and given up on where its name was another
//! repo's.

use super::super::trail;
use anyhow::Result;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::audit::AuditEntry;
use std::sync::Arc;

pub(super) struct Creation {
    pub at: String,
    /// The source's name at the time, for a fork.
    pub source: Option<String>,
}

enum Event {
    Made(Creation),
    MovedTo(String),
}

/// The creations and moves of the trail, newest first, each with the repo's
/// name before it.
pub(super) struct Trail(Vec<(String, Event)>);

impl Trail {
    /// Reads the whole trail, since an entry's key doesn't tell its action. One
    /// that can't be read goes to `unreadable`.
    pub(super) async fn read(
        backend: &Arc<dyn Backend>,
        cipher: &Cipher,
        unreadable: &mut Vec<String>,
    ) -> Result<Self> {
        let keys = trail::keys(backend.as_ref()).await?;
        let entries = trail::read(backend.as_ref(), cipher, &keys, unreadable).await;
        Ok(Trail(entries.into_iter().filter_map(event).collect()))
    }

    /// The creation of the repo now called `name`.
    pub(super) fn creation_of(&self, name: &str) -> Option<&Creation> {
        let mut name = name;
        for (target, event) in &self.0 {
            match event {
                Event::Made(creation) if target == name => return Some(creation),
                Event::MovedTo(to) if to == name => name = target,
                // Another repo left the name free, so this one took it later,
                // in a way that wasn't audited (a push that created it).
                Event::MovedTo(_) if target == name => return None,
                Event::Made(_) | Event::MovedTo(_) => {}
            }
        }
        None
    }
}

fn event(entry: AuditEntry) -> Option<(String, Event)> {
    if let Some(to) = trail::moved_to(&entry) {
        let to = to.to_string();
        return Some((entry.target, Event::MovedTo(to)));
    }
    let event = match entry.action.as_str() {
        "repo.fork" => Event::Made(Creation {
            at: entry.at,
            source: entry.detail,
        }),
        "repo.create" => Event::Made(Creation {
            at: entry.at,
            source: None,
        }),
        _ => return None,
    };
    Some((entry.target, event))
}
