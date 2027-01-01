//! What one viewer may be told of the issues that others name. An issue they
//! may not see has to leave no trace: whatever names it says what it would if
//! that number had never been filed, so nothing is cut or counted before the
//! ones left out are known.

use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::Result;
use gitquarry_wire::tracker::Viewer;
use std::collections::{BTreeSet, HashMap};

/// Issues read one batch after another for an answer to `viewer`, each once.
pub(super) struct Seen<'a> {
    state: &'a TrackerState,
    target: &'a TrackerTarget,
    viewer: &'a Viewer,
    /// Every one that was there, seen by `viewer` or not.
    read: HashMap<u64, IssueMeta>,
    damaged: BTreeSet<u64>,
    asked: BTreeSet<u64>,
}

impl<'a> Seen<'a> {
    pub(super) fn new(state: &'a TrackerState, target: &'a TrackerTarget, viewer: &'a Viewer) -> Self {
        Seen {
            state,
            target,
            viewer,
            read: HashMap::new(),
            damaged: BTreeSet::new(),
            asked: BTreeSet::new(),
        }
    }

    /// Takes issues already read, so that they aren't read again.
    pub(super) fn with(mut self, known: impl IntoIterator<Item = IssueMeta>) -> Self {
        for issue in known {
            self.asked.insert(issue.number);
            self.read.insert(issue.number, issue);
        }
        self
    }

    /// Reads those of `numbers` it hasn't yet; whether there was any.
    pub(super) async fn read(&mut self, numbers: impl IntoIterator<Item = u64>) -> Result<bool> {
        let new: BTreeSet<u64> = numbers.into_iter().filter(|n| !self.asked.contains(n)).collect();
        if new.is_empty() {
            return Ok(false);
        }
        let new: Vec<u64> = new.into_iter().collect();
        let (backend, cipher) = (self.state.backend.as_ref(), &self.state.cipher);
        let found = issues::get_readable_issues_unfiltered(backend, cipher, &self.target.uid, &new).await?;
        self.asked.extend(new);
        self.damaged.extend(found.unreadable);
        self.read
            .extend(found.issues.into_iter().map(|issue| (issue.number, issue)));
        Ok(true)
    }

    /// Issue `number` as read, whoever asks: for checking, never for an answer.
    pub(super) fn unfiltered(&self, number: u64) -> Option<&IssueMeta> {
        self.read.get(&number)
    }

    /// Issue `number`, if it was read and the viewer may see it.
    pub(super) fn get(&self, number: u64) -> Option<&IssueMeta> {
        self.read.get(&number).filter(|issue| issue.visible_to(self.viewer))
    }

    /// Those that couldn't be parsed, whoever asks.
    pub(super) fn damaged(&self) -> &BTreeSet<u64> {
        &self.damaged
    }

    /// Whether `number` was read and an answer must go on as if nothing had
    /// that number. Never for whoever sees every issue: they are told of a
    /// damaged one.
    pub(super) fn leaves_out(&self, number: u64) -> bool {
        !self.viewer.sees_confidential() && self.asked.contains(&number) && self.get(number).is_none()
    }

    /// The first `most` of `numbers` that the answer doesn't leave out, all of
    /// them read, and whether there are more.
    pub(super) async fn first(
        &mut self,
        numbers: impl Iterator<Item = u64> + Clone,
        most: usize,
    ) -> Result<(Vec<u64>, bool)> {
        loop {
            let mut first: Vec<u64> = numbers
                .clone()
                .filter(|number| !self.leaves_out(*number))
                .take(most.saturating_add(1))
                .collect();
            // Any of the new ones may be left out and make room for another.
            if !self.read(first.iter().copied()).await? {
                let more = first.len() > most;
                first.truncate(most);
                return Ok((first, more));
            }
        }
    }

    /// Takes out of `found` the links to issues the viewer may not see.
    pub(super) async fn clear_links(&mut self, found: &mut [IssueMeta]) -> Result<()> {
        if self.viewer.sees_confidential() {
            return Ok(());
        }
        self.read(found.iter().flat_map(IssueMeta::linked)).await?;
        for issue in found {
            issue.retain_links(|number| self.get(number).is_some());
        }
        Ok(())
    }
}

/// Those of `numbers` that are there and of which an answer to `viewer` may not
/// say even that. One that can't be parsed is among them, as it may be
/// confidential; a number that names no issue isn't. Reads nothing for whoever
/// sees every issue.
pub(in crate::domain) async fn hidden_from(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    numbers: impl IntoIterator<Item = u64>,
) -> Result<BTreeSet<u64>> {
    if viewer.sees_confidential() {
        return Ok(BTreeSet::new());
    }
    let mut seen = Seen::new(state, target, viewer);
    seen.read(numbers).await?;
    let unseen = seen.read.values().filter(|issue| !issue.visible_to(viewer));
    let mut hidden: BTreeSet<u64> = unseen.map(|issue| issue.number).collect();
    hidden.append(&mut seen.damaged);
    Ok(hidden)
}

/// An opaque token of what `issue` says, links already cleared for whoever gets
/// it. Not the storage etag: a link to an issue they may not see also changes
/// that one, and would tell of it.
pub(super) fn version(issue: &IssueMeta) -> Result<String> {
    use sha2::Digest;
    Ok(hex(&sha2::Sha256::digest(serde_json::to_vec(issue)?)))
}

pub(super) fn hex(digest: &[u8]) -> String {
    use std::fmt::Write;
    digest.iter().fold(String::with_capacity(64), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}
