//! A repo's issue workflow states (`RepoConfig.workflow_states`). Core owns
//! the list; the issues that point at its ids live in `gitquarry-tracker`,
//! which [`states_in_use`] asks.

use crate::app::{AppContext, ResolvedRepo};
use crate::storage;
use crate::storage::Cas;
use crate::storage::entities::{RepoConfig, WorkflowState};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_i18n::shared::workflow as t;
use std::collections::{BTreeSet, HashSet};
use std::fmt::Write;

/// Every state is an `<option>` on each issue page and a column a future
/// board binding can point at; past a few dozen it stops being a workflow.
pub const MAX_WORKFLOW_STATES: usize = 32;

/// Rendered on one line in a heading and a `<select>`.
const MAX_STATE_NAME_LEN: usize = 64;

const TERMINAL_MARKER: &str = "terminal";

/// The settings form's text: one state per line, `id | name` or
/// `id | name | terminal`, in display order. The inverse of [`parse_states`].
pub fn format_states(states: &[WorkflowState]) -> String {
    let mut text = String::new();
    for s in states {
        if !text.is_empty() {
            text.push('\n');
        }
        let _ = write!(text, "{} | {}", s.id, s.name);
        if s.terminal {
            let _ = write!(text, " | {TERMINAL_MARKER}");
        }
    }
    text
}

/// Bails on the first malformed line rather than dropping it: a dropped line
/// is a deleted state, which is exactly what the in-use check guards.
fn parse_states(raw: &str, locale: Locale) -> Result<Vec<WorkflowState>> {
    let mut states = Vec::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut fields = line.split('|').map(str::trim);
        let (Some(id), Some(name), kind, None) = (fields.next(), fields.next(), fields.next(), fields.next()) else {
            bail!(t::invalid_line(locale, line));
        };
        let terminal = match kind {
            None | Some("") => false,
            Some(TERMINAL_MARKER) => true,
            Some(_) => bail!(t::invalid_line(locale, line)),
        };
        states.push(WorkflowState {
            id: id.to_string(),
            name: name.to_string(),
            terminal,
        });
    }
    check_states(&states, locale)?;
    Ok(states)
}

/// Whether `states` can be a repo's workflow, whatever its issues are in. A name
/// is held to what the settings form gives back as it was: trimmed, on one line
/// and without its separator.
///
/// # Errors
///
/// The first thing wrong, for whoever asked.
pub(crate) fn check_states(states: &[WorkflowState], locale: Locale) -> Result<()> {
    let mut seen = HashSet::new();
    for WorkflowState { id, name, .. } in states {
        if crate::validate::validate_workflow_state_id(id).is_err() {
            bail!(t::invalid_id(locale, id));
        }
        if !super::issue_fields::is_entry_name(name, MAX_STATE_NAME_LEN) {
            bail!(t::invalid_name(locale, id));
        }
        if !seen.insert(id) {
            bail!(t::duplicate_id(locale, id));
        }
    }
    if states.len() > MAX_WORKFLOW_STATES {
        bail!(t::too_many(locale, MAX_WORKFLOW_STATES));
    }
    if !states.iter().any(|s| s.terminal) || !states.iter().any(|s| !s.terminal) {
        bail!(t::needs_both_kinds(locale));
    }
    Ok(())
}

/// Whether `states` can take the place of `config`'s while issues are in `in_use`:
/// those are neither dropped nor switched between terminal and non-terminal.
///
/// # Errors
///
/// The first state that can't, for whoever asked.
pub(crate) fn check_states_kept(
    config: &RepoConfig,
    states: &[WorkflowState],
    in_use: &BTreeSet<String>,
    locale: Locale,
) -> Result<()> {
    let current = config.effective_workflow_states();
    for current in current.iter().filter(|current| in_use.contains(&current.id)) {
        match states.iter().find(|s| s.id == current.id) {
            None => bail!(t::state_in_use(locale, &current.id)),
            Some(s) if s.terminal != current.terminal => bail!(t::state_kind_in_use(locale, &current.id)),
            Some(_) => {}
        }
    }
    Ok(())
}

/// Every state of `config`, for [`set_states`] when what the issues are in can't be
/// told: adding, renaming and reordering stay possible, but nothing that could strand
/// one is.
pub fn every_state(config: &RepoConfig) -> BTreeSet<String> {
    config
        .effective_workflow_states()
        .iter()
        .map(|s| s.id.clone())
        .collect()
}

/// Which of the repo's states some issue is in, for [`set_states`]. Without a
/// tracker to ask it is [`every_state`], since issues written while one was
/// configured are still in the bucket.
///
/// A confidential issue counts, so a save refused for it tells that it exists: a
/// caller answering someone who isn't shown them all uses [`every_state`] instead.
///
/// # Errors
///
/// The configured tracker can't be asked.
pub async fn states_in_use(ctx: &AppContext, resolved: &ResolvedRepo, config: &RepoConfig) -> Result<BTreeSet<String>> {
    #[cfg(feature = "tracker")]
    if let Some(tracker) = &ctx.tracker {
        let ids = crate::tracker_client::issue_state_ids(tracker, &resolved.uid).await?;
        return Ok(ids.into_iter().collect());
    }
    #[cfg(not(feature = "tracker"))]
    let _ = (ctx, resolved);
    Ok(every_state(config))
}

/// Replaces the repo's workflow in one CAS write (full replace, same shape
/// as `domain::repo::set_labels`): adding, renaming and reordering states is
/// free. A state any issue is in (`in_use`, from tracker's own scan) can be
/// neither dropped nor switched between terminal and non-terminal, since
/// either would silently reopen or close those issues and leave milestone
/// counters counting them on the wrong side.
///
/// # Errors
///
/// A malformed line, a duplicate or invalid id, no terminal or no
/// non-terminal state, more than [`MAX_WORKFLOW_STATES`], a change to an
/// in-use state as above, or a failed read/write of the repo config.
pub async fn set_states(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw: &str,
    in_use: &BTreeSet<String>,
    locale: Locale,
) -> Result<(Cas, Vec<WorkflowState>)> {
    let states = parse_states(raw, locale)?;
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    check_states_kept(&config, &states, in_use, locale)?;
    config.workflow_states = states;
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, config.workflow_states))
}
