//! Locking and pinning: what a repo's developers decide about an issue,
//! whoever filed it, so neither goes through the author-or-developer bar
//! the caller applies to [`super::edit`]. The bar is checked here, on the
//! permission the caller resolved, so no route can skip it.

use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_events::IssueEventKind;
use crate::storage::issues;
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;

/// The most issues of one repo that can be pinned at once, open or closed.
/// Closed ones count so the list can never have more to show than this,
/// whatever gets reopened.
pub const MAX_PINNED: usize = gitquarry_wire::tracker::MAX_PINNED_ISSUES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueFlag {
    Locked,
    Pinned,
}

/// One flag set or cleared on one issue.
#[derive(Debug, Clone, Copy)]
pub struct FlagChange<'a> {
    pub actor: &'a str,
    /// Whether `actor` is `Developer` or above on the repo, as the caller
    /// resolved it; `false` is refused.
    pub is_moderator: bool,
    pub flag: IssueFlag,
    pub enabled: bool,
    /// The version (see [`super::get_versioned`]) the change was made
    /// against; `None` skips the check.
    pub expected_version: Option<&'a str>,
}

/// Sets or clears `change.flag` on `number` and records it on the issue's
/// thread. Nothing is written, and no event recorded, when the issue already
/// reads as asked.
///
/// The pin cap is checked on a scan of the repo's issues before the write,
/// so two pins racing each other can both pass it; the list still shows at
/// most [`MAX_PINNED`]. Pinned issues that `viewer` may not see don't count, as a
/// refusal would tell of them.
///
/// # Errors
///
/// [`DomainError::Forbidden`] without `is_moderator`,
/// [`DomainError::NotFound`] for an issue that is missing or that `viewer` may
/// not see,
/// [`DomainError::Conflict`] for a stale `expected_version`,
/// [`DomainError::LimitReached`] for a pin past [`MAX_PINNED`].
/// `Ok(Cas::Conflict)` means the issue changed under the write and nothing
/// was written.
pub async fn set_flag(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    change: FlagChange<'_>,
    locale: Locale,
) -> Result<Cas> {
    if !change.is_moderator {
        bail!(DomainError::Forbidden(i18n::issue_moderation_forbidden(locale)));
    }
    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    super::check_issue_version(state, target, viewer, &issue, change.expected_version, locale).await?;
    let current = match change.flag {
        IssueFlag::Locked => &mut issue.locked,
        IssueFlag::Pinned => &mut issue.pinned,
    };
    if *current == change.enabled {
        return Ok(Cas::Ok);
    }
    *current = change.enabled;
    if change.flag == IssueFlag::Pinned && change.enabled {
        let pinned: Vec<u64> = issues::list_issues_unfiltered(&state.backend, &state.cipher, &target.uid)
            .await?
            .into_iter()
            .filter(|other| other.pinned && other.number != number && other.visible_to(viewer))
            .map(|other| other.number)
            .collect();
        if pinned.len() >= MAX_PINNED {
            let list = pinned.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ");
            bail!(DomainError::LimitReached(i18n::pin_limit_reached(
                locale, MAX_PINNED, &list
            )));
        }
    }
    issue.updated_at = now_stamp();
    let cas = issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await?;
    if cas == Cas::Ok {
        let event = match (change.flag, change.enabled) {
            (IssueFlag::Locked, true) => IssueEventKind::Locked,
            (IssueFlag::Locked, false) => IssueEventKind::Unlocked,
            (IssueFlag::Pinned, true) => IssueEventKind::Pinned,
            (IssueFlag::Pinned, false) => IssueEventKind::Unpinned,
        };
        super::events::record(state, target, number, change.actor, vec![event]).await;
    }
    Ok(cas)
}
