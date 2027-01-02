//! What a repo's issues can be, its labels, workflow states, priorities and kinds,
//! changed several at once in one write: for a client that sends lists, where each
//! settings form saves the text of one.

use super::issue_fields::{self, IssueField};
use super::workflow;
use crate::app::{AppContext, ResolvedRepo};
use crate::storage::entities::{IssueChoice, Label, RepoConfig, WorkflowState};
use crate::validate;
use anyhow::Result;
use gitquarry_i18n::Locale;
use std::collections::BTreeSet;

/// Every label is in the list of each issue form and filter.
pub(crate) const MAX_LABELS: usize = 500;

/// Rendered inside a pill, a row of them on every list.
pub(crate) const MAX_LABEL_NAME_LEN: usize = 100;

/// The lists to change; `None` leaves one as it is, and a list takes the place of
/// the whole one stored.
pub(crate) struct CataloguesPatch {
    pub labels: Option<Vec<Label>>,
    pub states: Option<Vec<WorkflowState>>,
    /// None at all puts the repo back on the defaults, as with `kinds`.
    pub priorities: Option<Vec<IssueChoice>>,
    pub kinds: Option<Vec<IssueChoice>>,
}

/// Why one list can't be what was asked, for whoever asked.
pub(crate) struct CatalogueRefused {
    pub field: &'static str,
    pub message: String,
}

fn refused(field: &'static str, message: impl ToString) -> CatalogueRefused {
    CatalogueRefused {
        field,
        message: message.to_string(),
    }
}

/// `current` with `patch` over it, for the caller to store at the etag it read
/// `current` with. Writes nothing.
///
/// As in the settings forms, what an issue is in or holds isn't dropped, but for a
/// label, which the issue keeps by its name.
///
/// # Errors
///
/// The tracker can't be asked what its issues hold; the inner one is what `patch`
/// got wrong.
pub(crate) async fn checked(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current: &RepoConfig,
    patch: CataloguesPatch,
) -> Result<Result<RepoConfig, CatalogueRefused>> {
    let locale = Locale::DEFAULT;
    let mut config = current.clone();
    if let Some(labels) = patch.labels {
        config.labels = match checked_labels(&config.labels, labels) {
            Ok(labels) => labels,
            Err(message) => return Ok(Err(refused("labels", message))),
        };
    }
    // One already in effect may be only the defaults: stored, it would no longer
    // follow them.
    if let Some(states) = patch
        .states
        .filter(|states| *states != *current.effective_workflow_states())
    {
        let field = "states";
        if let Err(e) = workflow::check_states(&states, locale) {
            return Ok(Err(refused(field, e)));
        }
        let in_use = workflow::states_in_use(ctx, resolved, current).await?;
        if let Err(e) = workflow::check_states_kept(current, &states, &in_use, locale) {
            return Ok(Err(refused(field, e)));
        }
        config.workflow_states = states;
    }
    for (name, field, choices) in [
        ("priorities", IssueField::Priority, patch.priorities),
        ("kinds", IssueField::Kind, patch.kinds),
    ] {
        let Some(choices) = choices.filter(|choices| *choices != *field.effective(current)) else {
            continue;
        };
        if let Err(e) = issue_fields::check_choices(&choices, locale) {
            return Ok(Err(refused(name, e)));
        }
        let in_use = issue_fields::choices_in_use(ctx, resolved, current, field).await?;
        config = match issue_fields::with_choices(&config, field, choices, &in_use, locale) {
            Ok(config) => config,
            Err(e) => return Ok(Err(refused(name, e))),
        };
    }
    Ok(Ok(config))
}

/// How many labels `asked` may have, and their names. A label already in `stored`
/// may stay whatever its name, or none could be changed beside it; so may as many
/// as there are.
///
/// # Errors
///
/// The reason, without a word of what was asked.
pub(crate) fn check_label_bounds(stored: &[Label], asked: &[Label]) -> Result<(), String> {
    if asked.len() > MAX_LABELS.max(stored.len()) {
        return Err(format!("at most {MAX_LABELS}"));
    }
    let known: BTreeSet<&str> = stored.iter().map(|label| label.name.as_str()).collect();
    for Label { name, .. } in asked {
        let is_name = !name.is_empty()
            && name.len() <= MAX_LABEL_NAME_LEN
            && name.trim() == name
            // The form splits its text by it.
            && !name.contains(|c: char| c == ',' || c.is_control());
        if !is_name && !known.contains(name.as_str()) {
            return Err(format!(
                "a name is 1 to {MAX_LABEL_NAME_LEN} bytes, with no comma, control character or space around it"
            ));
        }
    }
    Ok(())
}

/// `asked` as the settings form stores it, by name. Stricter than the form, which
/// keeps the last of two with one name.
fn checked_labels(stored: &[Label], asked: Vec<Label>) -> Result<Vec<Label>, String> {
    check_label_bounds(stored, &asked)?;
    for Label { color, .. } in &asked {
        validate::validate_hex_color(color).map_err(|e| e.to_string())?;
    }
    let mut labels = asked;
    labels.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(twice) = labels.windows(2).find(|pair| pair[0].name == pair[1].name) {
        return Err(format!("the label \"{}\" appears more than once", twice[0].name));
    }
    Ok(labels)
}
