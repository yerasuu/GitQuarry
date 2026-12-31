//! Which issues merging a merge request closes: those its text names after a
//! closing keyword and those linked to it by hand (`storage::issue_links`).
//! What a link says stands above the text, in both directions.
//!
//! Whether the target branch closes issues at all, who may edit the links and
//! until when is core's to decide, since it holds the merge request and the
//! repo's config.

use super::relations::{IssueRef, damaged_refusal, with_around};
use super::seen::Seen;
use super::workflow::closing_issue_numbers;
use super::{events, workflow_states};
use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_events::IssueEventKind;
use crate::storage::issue_links::{self, MergeLink};
use crate::storage::issues;
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::MergeRequestMeta;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{IssueMergeRequestDto, LinkIssueDto, Viewer, kind_closes_on_merge};
use std::collections::{BTreeMap, BTreeSet};

/// Per merge request and per issue. Two edits at once may each pass the check
/// and go one over it.
const MAX_MERGE_LINKS: usize = 50;

/// Issues listed only because the text closes them. A description fits
/// thousands, each a read for whoever opens the page; the merge itself closes
/// them all.
const MAX_KEYWORDS_SHOWN: usize = 100;

pub struct MergeLinksEdit<'a> {
    /// Recorded on each link and on the history of its issue.
    pub actor: &'a str,
    pub add: &'a [LinkIssueDto],
    pub remove: &'a [u64],
    /// Checks and answers as the edit would, and writes nothing.
    pub dry_run: bool,
}

#[derive(Debug)]
pub struct MergeRequestIssue {
    /// With its [`IssueRef::child`].
    pub issue: IssueRef,
    pub linked: bool,
    pub by_keyword: bool,
    /// Whether a merge that closes issues closes this one.
    pub closes: bool,
}

#[derive(Debug)]
pub struct MergeRequestIssues {
    /// Lowest number first.
    pub issues: Vec<MergeRequestIssue>,
    /// The text closes more than [`MAX_KEYWORDS_SHOWN`].
    pub partial: bool,
    /// Issues missing from `issues` because they can't be parsed; zero for
    /// whoever doesn't see every issue.
    pub unreadable: usize,
}

fn text_closes(title: &str, description: &str) -> BTreeSet<u64> {
    closing_issue_numbers(&format!("{title} {description}"))
        .into_iter()
        .collect()
}

/// The issues linked to merge request `number`, with whether each closes.
async fn links_of(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<BTreeMap<u64, bool>> {
    let backend = state.backend.as_ref();
    let mut links = issue_links::list_merge_links(backend, &target.uid).await?;
    links.retain(|(merge_request, _)| *merge_request == number);
    let closing = issue_links::merge_links_closing(backend, &state.cipher, &target.uid, &links).await?;
    Ok(closing
        .into_iter()
        .map(|((_, issue), closes)| (issue, closes))
        .collect())
}

/// The issues that merging merge request `number` closes, given its text.
///
/// # Errors
///
/// A link that can't be read: closing by the text alone could close an issue
/// that somebody chose to keep open.
pub(super) async fn closed_by_merging(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    title: &str,
    description: &str,
) -> Result<BTreeSet<u64>> {
    let mut closed = text_closes(title, description);
    for (issue, closes) in links_of(state, target, number).await? {
        if closes {
            closed.insert(issue);
        } else {
            closed.remove(&issue);
        }
    }
    Ok(closed)
}

async fn listed(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    links: &BTreeMap<u64, bool>,
    by_text: &BTreeSet<u64>,
) -> Result<MergeRequestIssues> {
    let numbers: BTreeSet<u64> = by_text
        .iter()
        .take(MAX_KEYWORDS_SHOWN)
        .chain(links.keys())
        .copied()
        .collect();
    let numbers: Vec<u64> = numbers.into_iter().collect();
    let found =
        issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, viewer, &numbers).await?;
    let states = workflow_states(state, target).await?;
    let issues = with_around(state, target, viewer, &found.issues, &states).await?;
    Ok(MergeRequestIssues {
        issues: issues
            .into_iter()
            .map(|issue| {
                let link = links.get(&issue.number).copied();
                let by_keyword = by_text.contains(&issue.number);
                MergeRequestIssue {
                    linked: link.is_some(),
                    by_keyword,
                    closes: link.unwrap_or(by_keyword),
                    issue,
                }
            })
            .collect(),
        partial: by_text.len() > MAX_KEYWORDS_SHOWN,
        unreadable: found.unreadable.len(),
    })
}

async fn merge_request(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<MergeRequestMeta>> {
    state.core.mr_summary(target.uid.as_str(), number).await
}

/// `None` if the repo has no merge request `number`.
pub async fn merge_request_issues(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<MergeRequestIssues>> {
    let Some(mr) = merge_request(state, target, number).await? else {
        return Ok(None);
    };
    let links = links_of(state, target, number).await?;
    listed(state, target, viewer, &links, &text_closes(&mr.title, &mr.description))
        .await
        .map(Some)
}

/// The merge requests linked to issue `number`, lowest number first; one that
/// only names it in its text is not among them. `None` if `number` doesn't
/// exist or `viewer` may not see it.
pub async fn linked_merge_requests(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<Vec<IssueMergeRequestDto>>> {
    let backend = state.backend.as_ref();
    let (issue, _etag) = issues::get_issue(backend, &state.cipher, &target.uid, viewer, number).await?;
    if issue.is_none() {
        return Ok(None);
    }
    let mut links = issue_links::list_merge_links(backend, &target.uid).await?;
    links.retain(|(_, issue)| *issue == number);
    let closing = issue_links::merge_links_closing(backend, &state.cipher, &target.uid, &links).await?;
    Ok(Some(
        closing
            .into_iter()
            .map(|((number, _), closes)| IssueMergeRequestDto { number, closes })
            .collect(),
    ))
}

/// Each issue the edit names, at most once.
fn check_named(number: u64, edit: &MergeLinksEdit<'_>, locale: Locale) -> Result<()> {
    if edit.add.len().max(edit.remove.len()) > MAX_MERGE_LINKS {
        bail!(DomainError::Invalid(i18n::merge_request_too_many_issues(
            locale,
            number,
            MAX_MERGE_LINKS
        )));
    }
    let mut seen = BTreeSet::new();
    for issue in edit
        .add
        .iter()
        .map(|link| link.number)
        .chain(edit.remove.iter().copied())
    {
        if !seen.insert(issue) {
            bail!(DomainError::Invalid(i18n::linked_named_twice(locale, issue)));
        }
    }
    Ok(())
}

/// What each issue of `new`, none linked yet, is to say: the choice made for
/// it or, without one, whether the text closes it already or its kind does by
/// default.
async fn choices_for_new(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    new: &[LinkIssueDto],
    by_text: &BTreeSet<u64>,
    locale: Locale,
) -> Result<Vec<(u64, bool)>> {
    let numbers: Vec<u64> = new.iter().map(|link| link.number).collect();
    let found =
        issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, viewer, &numbers).await?;
    if !found.unreadable.is_empty() {
        bail!(damaged_refusal(&found.unreadable, locale));
    }
    let kinds = if new.iter().any(|link| link.closes.is_none()) {
        state.core.issue_fields(target.uid.as_str()).await?.kinds
    } else {
        Vec::new()
    };
    let mut chosen = Vec::with_capacity(new.len());
    for link in new {
        let Some(issue) = found.issues.iter().find(|issue| issue.number == link.number) else {
            bail!(DomainError::Invalid(i18n::relation_unknown_issue(locale, link.number)));
        };
        let closes = link
            .closes
            .unwrap_or_else(|| by_text.contains(&issue.number) || kind_closes_on_merge(&kinds, issue.kind.as_deref()));
        chosen.push((issue.number, closes));
    }
    Ok(chosen)
}

/// Links merge request `number` to the issues of `edit.add`, takes away its
/// links to those of `edit.remove`, and answers those of its issues that
/// `viewer` may see afterwards. A link already as asked for is left alone, so
/// repeating an edit changes nothing. Its links to issues that they may not see
/// are neither counted nor changed.
///
/// The whole edit is checked before anything is written. Each link is then a
/// write of its own: when one fails the ones before it stay, and repeating the
/// edit finishes it.
///
/// # Errors
///
/// [`DomainError::NotFound`] if the repo has no merge request `number`;
/// [`DomainError::Invalid`] for an issue to link that doesn't exist, that
/// `viewer` may not see or that can't be parsed, one named twice, or a link that
/// would leave either side with more than [`MAX_MERGE_LINKS`].
pub async fn edit_merge_request_issues(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    edit: MergeLinksEdit<'_>,
    locale: Locale,
) -> Result<MergeRequestIssues> {
    check_named(number, &edit, locale)?;
    let backend = state.backend.as_ref();
    let Some(mr) = merge_request(state, target, number).await? else {
        bail!(DomainError::NotFound(i18n::merge_request_not_found(locale, number)));
    };
    let by_text = text_closes(&mr.title, &mr.description);
    let mut links = links_of(state, target, number).await?;
    let mut seen = Seen::new(state, target, viewer);
    seen.read(links.keys().copied()).await?;
    links.retain(|issue, _| !seen.leaves_out(*issue));

    let (known, new): (Vec<LinkIssueDto>, Vec<LinkIssueDto>) =
        edit.add.iter().partition(|link| links.contains_key(&link.number));
    let mut changes = choices_for_new(state, target, viewer, &new, &by_text, locale).await?;
    let remove: Vec<u64> = edit
        .remove
        .iter()
        .copied()
        .filter(|issue| links.contains_key(issue))
        .collect();
    if !new.is_empty() {
        if (links.len() + new.len()).saturating_sub(remove.len()) > MAX_MERGE_LINKS {
            bail!(DomainError::Invalid(i18n::merge_request_too_many_issues(
                locale,
                number,
                MAX_MERGE_LINKS
            )));
        }
        let all = issue_links::list_merge_links(backend, &target.uid).await?;
        let full =
            |link: &&LinkIssueDto| all.iter().filter(|(_, issue)| *issue == link.number).count() >= MAX_MERGE_LINKS;
        if let Some(full) = new.iter().find(full) {
            bail!(DomainError::Invalid(i18n::issue_too_many_merge_requests(
                locale,
                full.number,
                MAX_MERGE_LINKS
            )));
        }
    }
    changes.extend(known.iter().filter_map(|link| Some((link.number, link.closes?))));
    changes.retain(|(issue, closes)| links.get(issue) != Some(closes));

    links.extend(changes.iter().copied());
    links.retain(|issue, _| !remove.contains(issue));
    if !edit.dry_run {
        for &issue in &remove {
            if issue_links::remove_merge_link(backend, &state.cipher, &target.uid, (number, issue)).await? {
                let event = vec![IssueEventKind::MergeRequestUnlinked { number }];
                events::record(state, target, issue, edit.actor, event).await;
            }
        }
        for &(issue, closes) in &changes {
            let link = MergeLink {
                actor: edit.actor.to_string(),
                created_at: now_stamp(),
                closes,
            };
            if issue_links::set_merge_link(backend, &state.cipher, &target.uid, (number, issue), &link).await? {
                let event = vec![IssueEventKind::MergeRequestLinked { number, closes }];
                events::record(state, target, issue, edit.actor, event).await;
            }
        }
    }
    listed(state, target, viewer, &links, &by_text).await
}
