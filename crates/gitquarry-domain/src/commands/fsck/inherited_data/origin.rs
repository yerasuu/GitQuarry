//! When a repo was made and from what, as the audit trail tells it.
//!
//! The trail names repos, not uids, and a name changes hands: a repo is
//! followed back through its moves, and given up on where its name was another
//! repo's.

use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::audit::{AUDIT_ROOT_PUBLIC, AuditEntry};
use gitquarry_core::storage::{Backend, get_json, list_all_keys};
use std::sync::Arc;

const READS_AT_ONCE: usize = 16;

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
        let mut keys = list_all_keys(backend.as_ref(), &format!("{AUDIT_ROOT_PUBLIC}/")).await?;
        // By the last segment, which starts with the time: entries from before
        // the trail had a folder per month lie beside those folders.
        keys.sort_unstable_by(|a, b| b.rsplit('/').next().cmp(&a.rsplit('/').next()));
        let mut reads = stream::iter(keys)
            .map(|key| async move {
                let read = get_json::<AuditEntry>(backend.as_ref(), &key, cipher).await;
                (key, read)
            })
            .buffered(READS_AT_ONCE);
        let mut events = Vec::new();
        while let Some((key, read)) = reads.next().await {
            match read {
                Ok((entry, _etag)) => events.extend(event(entry)),
                Err(e) => unreadable.push(format!("{key}: {e:#}")),
            }
        }
        Ok(Trail(events))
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
    let event = match entry.action.as_str() {
        "repo.fork" => Event::Made(Creation {
            at: entry.at,
            source: entry.detail,
        }),
        "repo.create" => Event::Made(Creation {
            at: entry.at,
            source: None,
        }),
        "repo.move" => Event::MovedTo(entry.detail?),
        // `plan=<digest> to=<name>`, see `domain::repo_batch`.
        "repo.batch.move" => Event::MovedTo(entry.detail?.split_once(" to=")?.1.to_string()),
        _ => return None,
    };
    Some((entry.target, event))
}
