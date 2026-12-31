//! The levels of a repo's kinds, held to when an issue takes a new parent or a
//! new kind and at no other time: what is stored already may break them (it is
//! older than the levels, or the repo changed them since) and stays as it is.
//! Two edits at once can each pass and break them together, so the issue page
//! warns about a pair that does.

use super::index;
use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::{IssueChoice, Viewer, kind_nests_under};

/// An issue's number and kind, the latter possibly not stored yet.
type Placed<'a> = (u64, Option<&'a str>);

fn check(kinds: &[IssueChoice], child: Placed<'_>, parent: Placed<'_>, locale: Locale) -> Result<()> {
    if kind_nests_under(kinds, child.1, parent.1) {
        return Ok(());
    }
    if child.0 == super::UNNUMBERED {
        bail!(DomainError::Invalid(i18n::new_kind_level_refused(
            locale,
            child.1.unwrap_or_default(),
            parent.0,
            parent.1.unwrap_or_default(),
        )));
    }
    bail!(DomainError::Invalid(i18n::kind_level_refused(
        locale,
        child.0,
        child.1.unwrap_or_default(),
        parent.0,
        parent.1.unwrap_or_default(),
    )));
}

/// Refuses `parent` for `issue` when the level of `issue`'s kind isn't deeper.
/// Asks core for the kinds only when both issues have one.
pub(super) async fn check_new_parent(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: &IssueMeta,
    parent: &IssueMeta,
    locale: Locale,
) -> Result<()> {
    if issue.kind.is_none() || parent.kind.is_none() {
        return Ok(());
    }
    let kinds = state.core.issue_fields(target.uid.as_str()).await?.kinds;
    let child = (issue.number, issue.kind.as_deref());
    check(&kinds, child, (parent.number, parent.kind.as_deref()), locale)
}

/// Refuses `kind` for `issue` when its level doesn't fit under `parent`, both
/// what the issue ends up with, or over one of its children. A relative that
/// can't be parsed is passed over rather than failing the edit: its kind is
/// unknown, and nothing is written to it. So is one that `viewer` may not see,
/// which a refusal would tell of.
pub(super) async fn check_new_kind(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    issue: &IssueMeta,
    (parent, kind): (Option<u64>, &str),
    kinds: &[IssueChoice],
    locale: Locale,
) -> Result<()> {
    if !kinds.iter().any(|choice| choice.id == kind && choice.level.is_some()) {
        return Ok(());
    }
    let own = (issue.number, Some(kind));
    let read = |numbers: Vec<u64>| async move {
        issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, viewer, &numbers).await
    };
    if let Some(parent) = parent
        && let Some(parent) = read(vec![parent]).await?.issues.first()
    {
        check(kinds, own, (parent.number, parent.kind.as_deref()), locale)?;
    }
    let children = match index::issue_links(state, target, issue).await {
        Some((links, _unread)) => read(links.children.into_iter().collect()).await?.issues,
        None => {
            issues::list_readable_issues_unfiltered(&state.backend, &state.cipher, &target.uid)
                .await?
                .items
        }
    };
    let misplaced = children
        .iter()
        .filter(|child| child.parent == Some(issue.number) && child.visible_to(viewer))
        .filter(|child| !kind_nests_under(kinds, child.kind.as_deref(), Some(kind)))
        // The dry run of the API names the lowest one too.
        .min_by_key(|child| child.number);
    match misplaced {
        Some(child) => check(kinds, (child.number, child.kind.as_deref()), own, locale),
        None => Ok(()),
    }
}
