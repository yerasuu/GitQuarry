//! What core decides about the issues linked to a merge request, whose links
//! `gitquarry-tracker` stores.

use super::rejection::{RejectionKind, reject};
use crate::app::{AppContext, ResolvedRepo};
use crate::storage::entities::CloseIssuesOn;
use crate::storage::merge_requests::{self, MergeRequestMeta, MrStatus};
use anyhow::Result;
use gitquarry_wire::PartialListing;
use gitquarry_wire::tracker::IssueMergeRequestDto;

/// The branches of a repo a merge into which closes issues, as its config and
/// default branch are now.
pub struct ClosingBranches {
    on: CloseIssuesOn,
    default_ref: Option<String>,
}

impl ClosingBranches {
    pub async fn of(target: &ResolvedRepo) -> Result<Self> {
        let (config, _etag) = target.remote.get_repo_config().await?;
        let (manifest, _etag) = target.remote.get_manifest().await?;
        Ok(ClosingBranches {
            on: config.close_issues_on,
            default_ref: manifest.head,
        })
    }

    /// `branch` without `refs/heads/`, as a merge request's target is stored.
    pub fn contains(&self, branch: &str) -> bool {
        self.on
            .closes_on(&format!("refs/heads/{branch}"), self.default_ref.as_deref())
    }
}

/// Refuses a change to the links of a merged merge request: what it closed is
/// done, and its links are the record of why. Asked besides
/// [`super::may_manage`] and whether the repo is archived.
///
/// # Errors
///
/// A [`RejectionKind::WrongStatus`] rejection.
pub fn require_links_editable(mr: &MergeRequestMeta, locale: gitquarry_i18n::Locale) -> Result<()> {
    if mr.status == MrStatus::Merged {
        return Err(reject(
            RejectionKind::WrongStatus,
            gitquarry_i18n::shared::merge_request::merge_request_links_frozen(locale),
        ));
    }
    Ok(())
}

/// The merge requests of `links`, newest first, each with whether merging it
/// closes the issue they are linked to. One that is gone is left out; one that
/// can't be parsed is counted.
///
/// # Errors
///
/// As [`merge_requests::list_readable_merge_requests`].
pub async fn linked(
    ctx: &AppContext,
    target: &ResolvedRepo,
    links: &[IssueMergeRequestDto],
) -> Result<PartialListing<(MergeRequestMeta, bool)>> {
    let found = merge_requests::get_readable_merge_requests(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &target.uid,
        links.iter().map(|link| link.number),
    )
    .await?;
    let closes = |mr: &MergeRequestMeta| links.iter().any(|link| link.number == mr.number && link.closes);
    Ok(PartialListing {
        items: found
            .items
            .into_iter()
            .map(|mr| {
                let closes = closes(&mr);
                (mr, closes)
            })
            .collect(),
        unreadable: found.unreadable,
    })
}
