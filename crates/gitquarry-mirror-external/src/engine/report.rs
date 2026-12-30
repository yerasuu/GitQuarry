//! What one mirror's ref sweep did.

use crate::access::RefSyncStatus;
use crate::archived::WritesRefused;
use crate::notice::SyncNotice;
use crate::ref_state::RefChanges;
use anyhow::Result;

/// What one mirror's ref sweep actually did.
///
/// [`sync_mirror_once`](super::sync_mirror_once) can't report this by returning `Err`: refs are
/// independent, so one failing must never abort the rest — every per-ref
/// outcome is recorded and the sweep runs to the end. Handing the outcomes
/// back instead of only writing them to each ref's own
/// [`RefSyncStatus`] is what lets a caller tell "nothing to do" apart from
/// "every push was rejected", which otherwise both came back as a bare
/// `Ok(())` — and made the interactive "sync now" click report success
/// while nothing moved.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub pushed: usize,
    pub pulled: usize,
    /// Refs left as they are on both sides because they disagree and no
    /// rule here may settle it: branches that moved on both sides with
    /// neither an ancestor of the other, and tags that point elsewhere on one
    /// side and may not be moved (`access::ExternalMirror::ref_status_reasons`
    /// says why).
    pub diverged: Vec<String>,
    /// Refs deleted on one side, left alone on the other. Tracked apart
    /// from `diverged` precisely so [`Self::failure_summary`] ignores them:
    /// somebody deleting a branch is a normal thing to do, and counting it
    /// as a failure left the mirror permanently red — and every "sync now"
    /// click reporting an error — until the other side was deleted too.
    pub deleted: Vec<String>,
    /// `(ref name, error)`, in sweep order. A pull that failed to be written
    /// comes after the rest, since pulls are written together at the end.
    /// Already redacted: every git call that takes a credentialed URL redacts
    /// its own `Err`.
    pub errors: Vec<(String, String)>,
    /// Refs deleted this run on the side that still had them (#258), each
    /// with a record that can restore it (`deletion::PendingStatus::Applied`).
    pub deletions_applied: Vec<String>,
    /// Refs whose deletion waits for a user's approval (`Confirm`). Not a
    /// failure: the mirror is doing what it was told.
    pub deletions_pending: Vec<String>,
    /// Why this run applied no deletion at all: a circuit breaker tripped
    /// (the message names every deletion it held back), or the deletion
    /// phase couldn't read what it needs. A failure, so the mirror's
    /// `last_error` says it.
    pub deletions_blocked: Option<String>,
    /// Which breaker [`Self::deletions_blocked`] is about; `None` when the
    /// deletion phase failed.
    pub deletions_notice: Option<SyncNotice>,
    /// Diverged refs the mirror's conflict level settled this run (#298),
    /// each with a restorable `force::ForcedOverwrite` record.
    pub resolved: Vec<String>,
    /// Diverged refs a conflict level would have settled, held back because
    /// the mirror reached `force::MAX_FORCES_PER_WINDOW`. Also in
    /// `diverged`; a failure, so `last_error` names them.
    pub resolutions_capped: Vec<String>,
    /// Refs in sync that the mirror's full record has no room to say so of. A
    /// failure, though nothing is wrong with them yet: one deleted on one side
    /// later is taken for new on the other, and comes back.
    pub unrecorded: Vec<String>,
    /// The repo is archived, or was while the run was under way: what it
    /// hadn't written by then waits, with no status of its own.
    pub archived: bool,
    /// The same for a deleted repo, until it is restored.
    pub repo_deleted: bool,
    /// The same for a mirror changed, disabled or deleted since the run read
    /// it: the next run goes by what is stored then.
    pub mirror_changed: bool,
}

impl SyncReport {
    /// Notes that what is left waits because of `refused`. `false`, nothing
    /// noted, for a config that couldn't be read, which is a failure.
    pub(super) fn wait_for(&mut self, refused: &WritesRefused) -> bool {
        match refused {
            WritesRefused::Archived => self.archived = true,
            WritesRefused::Deleted => self.repo_deleted = true,
            WritesRefused::MirrorChanged => self.mirror_changed = true,
            WritesRefused::Unread(_) => return false,
        }
        true
    }

    pub(super) fn waits(&self) -> bool {
        self.archived || self.repo_deleted || self.mirror_changed
    }

    /// How much of the mirror's per-run deletion cap this run's ref phase
    /// used, for the release phase that shares it.
    pub fn deletions_spent(&self) -> u32 {
        u32::try_from(self.deletions_applied.len()).unwrap_or(u32::MAX)
    }

    /// One line naming what didn't sync, or `None` if everything the sweep
    /// planned actually landed. A diverged ref counts: the caller asked for
    /// a sync and that ref didn't get one, whatever the reason. So do
    /// deletions a circuit breaker held back, conflict resolutions the
    /// force cap held back and refs the mirror's record has no room for, after
    /// any ref that failed; deletions waiting for
    /// approval don't. An archived or deleted repo, or a mirror changed
    /// meanwhile, is said before any of it.
    pub fn failure_summary(&self) -> Option<String> {
        self.outcome().map(|(text, _)| text)
    }

    /// [`Self::failure_summary`] with the notice of one that is no failure.
    pub(crate) fn outcome(&self) -> Option<(String, Option<SyncNotice>)> {
        if self.repo_deleted {
            return Some(WritesRefused::Deleted.outcome());
        }
        if self.archived {
            return Some(WritesRefused::Archived.outcome());
        }
        if self.mirror_changed {
            return Some(WritesRefused::MirrorChanged.outcome());
        }
        if let Some((ref_name, error)) = self.errors.first() {
            let more = match self.errors.len() {
                1 => String::new(),
                n => format!(" (and {} more ref(s) failed)", n - 1),
            };
            return Some((format!("{ref_name}: {error}{more}"), None));
        }
        if let Some(blocked) = &self.deletions_blocked {
            return Some((blocked.clone(), self.deletions_notice.clone()));
        }
        if !self.resolutions_capped.is_empty() {
            let text = format!(
                "automatic conflict resolution held back: this mirror already forced {} refs in the last 24 hours; still diverged: {}",
                crate::force::MAX_FORCES_PER_WINDOW,
                self.resolutions_capped.join(", ")
            );
            let refs = self.resolutions_capped.iter().cloned().collect();
            return Some((text, Some(SyncNotice::ResolutionsCapped { refs })));
        }
        // Before the diverged refs, which have a status of their own to show.
        if !self.unrecorded.is_empty() {
            let text = format!(
                "the mirror's record is full: {} synced ref(s) don't fit in it, and one deleted on one side may come back from the other; leave them out with the branch or tag patterns, or delete refs no longer needed on both sides: {}",
                self.unrecorded.len(),
                self.unrecorded.join(", ")
            );
            return Some((text, Some(SyncNotice::refs_unrecorded(&self.unrecorded))));
        }
        if self.diverged.is_empty() {
            return None;
        }
        let text = format!(
            "diverged, not synced (neither side is an ancestor of the other, or a tag points elsewhere): {}",
            self.diverged.join(", ")
        );
        let refs = self.diverged.iter().cloned().collect();
        Some((text, Some(SyncNotice::Diverged { refs })))
    }
}

/// Records what became of a ref this sweep tried to sync: `outcome` is the
/// sha both sides hold now, or why they don't.
pub(super) fn record_outcome(
    changes: &mut RefChanges,
    ref_name: &str,
    outcome: Result<String>,
    report: &mut SyncReport,
) {
    match outcome {
        Ok(sha) => changes.synced(ref_name, &sha),
        Err(e) => record_error(changes, ref_name, e.to_string(), report),
    }
}

pub(super) fn record_error(changes: &mut RefChanges, ref_name: &str, error: String, report: &mut SyncReport) {
    changes.status(ref_name, RefSyncStatus::Error(error.clone()), None);
    report.errors.push((ref_name.to_string(), error));
}
