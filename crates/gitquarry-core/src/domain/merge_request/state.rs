use super::rejection::{RejectionKind, reject};
use crate::auth::entities::{Permission, User};
use crate::storage::merge_requests::{MergeRequestMeta, MrStatus};
use anyhow::Result;
use gitquarry_wire::time::now_stamp;

/// Whether `actor` may edit, close, reopen or flip the draft state of `mr`,
/// holding `permission` on its repo: its author always may, anyone else needs
/// `Developer`. Every transport gates those actions on this, so the web UI and
/// the API can't drift apart.
pub fn may_manage(mr: &MergeRequestMeta, actor: &User, permission: Option<Permission>) -> bool {
    mr.signature().is_of(&actor.account()) || may_merge(permission)
}

/// Whether `permission` on the repo is enough to merge, or to act on many
/// merge requests at once. No author exemption: opening a merge request
/// needs only read access, landing it is a write to the target branch.
pub fn may_merge(permission: Option<Permission>) -> bool {
    permission >= Some(Permission::Developer)
}

/// A status or draft change a manager makes by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateChange {
    /// `Open` to `Closed`, draft or not.
    Close,
    /// `Closed` to `Open`; a merged merge request never reopens.
    Reopen,
    /// An open, ready merge request back to draft.
    MarkDraft,
    /// An open draft to ready.
    MarkReady,
}

impl StateChange {
    /// Applies the change to `mr` in memory, stamping `updated_at`.
    ///
    /// # Errors
    ///
    /// A [`RejectionKind::WrongStatus`] rejection when `mr` isn't in the
    /// state this change starts from, an already-applied change included,
    /// and `mr` is left untouched.
    pub fn apply(self, mr: &mut MergeRequestMeta, locale: gitquarry_i18n::Locale) -> Result<()> {
        let allowed = match self {
            StateChange::Close => mr.status == MrStatus::Open,
            StateChange::Reopen => mr.status == MrStatus::Closed,
            StateChange::MarkDraft => mr.status == MrStatus::Open && !mr.is_draft,
            StateChange::MarkReady => mr.status == MrStatus::Open && mr.is_draft,
        };
        if !allowed {
            return Err(reject(
                RejectionKind::WrongStatus,
                gitquarry_i18n::shared::merge_request::merge_request_wrong_status(locale),
            ));
        }
        match self {
            StateChange::Close => mr.status = MrStatus::Closed,
            StateChange::Reopen => mr.status = MrStatus::Open,
            StateChange::MarkDraft => mr.is_draft = true,
            StateChange::MarkReady => mr.is_draft = false,
        }
        mr.updated_at = now_stamp();
        Ok(())
    }
}

/// Which merge requests a listing keeps by status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    Open,
    /// Closed and merged alike.
    NotOpen,
    All,
}

impl StatusFilter {
    pub fn keeps(self, mr: &MergeRequestMeta) -> bool {
        match self {
            StatusFilter::Open => mr.status == MrStatus::Open,
            StatusFilter::NotOpen => mr.status != MrStatus::Open,
            StatusFilter::All => true,
        }
    }
}

/// Whether `mr`'s title or description contains `query`, ignoring ASCII
/// case.
pub fn matches_query(mr: &MergeRequestMeta, query: &str) -> bool {
    let query = query.to_ascii_lowercase();
    mr.title.to_ascii_lowercase().contains(&query) || mr.description.to_ascii_lowercase().contains(&query)
}
