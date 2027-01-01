//! A repo's issue priorities and kinds (`RepoConfig.issue_priorities`/
//! `issue_kinds`). Same split as `domain::workflow`: core owns the lists,
//! the issues holding their ids live in `gitquarry-tracker`, which
//! [`choices_in_use`] asks.

use crate::app::{AppContext, ResolvedRepo};
use crate::storage;
use crate::storage::Cas;
use crate::storage::entities::{IssueChoice, RepoConfig};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_i18n::shared::issue_fields as t;
use std::collections::{BTreeSet, HashSet};
use std::fmt::Write;

/// Each entry is an `<option>` on every issue form and in the list filter;
/// past a handful neither ranks nor sorts anything.
pub const MAX_ISSUE_CHOICES: usize = 16;

/// Rendered inside a badge on every list row.
const MAX_CHOICE_NAME_LEN: usize = 32;

/// The deepest level a kind takes: one per entry a list can have, so every
/// kind can sit at a level of its own.
const MAX_KIND_LEVEL: u8 = 16;

/// The settings form's text: one line per entry, in order, `id | name` or, for
/// a kind with a level, `id | name | level`. The inverse of [`parse_choices`].
pub fn format_choices(choices: &[IssueChoice]) -> String {
    let mut text = String::new();
    for c in choices {
        if !text.is_empty() {
            text.push('\n');
        }
        let _ = write!(text, "{} | {}", c.id, c.name);
        if let Some(level) = c.level {
            let _ = write!(text, " | {level}");
        }
    }
    text
}

/// Bails on the first malformed line rather than dropping it: a dropped line
/// is a deleted entry, which is exactly what the in-use check guards.
fn parse_choices(raw: &str, field: IssueField, locale: Locale) -> Result<Vec<IssueChoice>> {
    let mut choices = Vec::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut fields = line.split('|').map(str::trim);
        let (id, name, level) = match (fields.next(), fields.next(), fields.next(), fields.next(), field) {
            (Some(id), Some(name), None, None, _) => (id, name, None),
            (Some(id), Some(name), Some(level), None, IssueField::Kind) => (id, name, Some(level)),
            _ => bail!(field.invalid_line_error(locale, line)),
        };
        // The column left blank, as someone filling in a table would.
        let level = match level.filter(|level| !level.is_empty()).map(str::parse) {
            None => None,
            Some(Ok(level)) => Some(level),
            Some(Err(_)) => bail!(t::invalid_level(locale, id, MAX_KIND_LEVEL)),
        };
        choices.push(IssueChoice {
            id: id.to_string(),
            name: name.to_string(),
            level,
        });
    }
    check_choices(&choices, locale)?;
    Ok(choices)
}

/// Whether `name` is 1 to `max` bytes that the settings forms give back as they
/// were: trimmed, on one line and without the `|` they split a line by.
pub(super) fn is_entry_name(name: &str, max: usize) -> bool {
    !name.is_empty() && name.len() <= max && name.trim() == name && !name.contains(|c: char| c == '|' || c.is_control())
}

/// Whether `choices` can be a repo's priorities or kinds, whatever its issues
/// hold. A level on a priority isn't looked for.
///
/// # Errors
///
/// The first thing wrong, for whoever asked.
pub(crate) fn check_choices(choices: &[IssueChoice], locale: Locale) -> Result<()> {
    let mut seen = HashSet::new();
    for IssueChoice { id, name, level } in choices {
        if crate::validate::validate_issue_choice_id(id).is_err() {
            bail!(t::invalid_id(locale, id));
        }
        if !is_entry_name(name, MAX_CHOICE_NAME_LEN) {
            bail!(t::invalid_name(locale, id));
        }
        if level.is_some_and(|level| !(1..=MAX_KIND_LEVEL).contains(&level)) {
            bail!(t::invalid_level(locale, id, MAX_KIND_LEVEL));
        }
        if !seen.insert(id) {
            bail!(t::duplicate_id(locale, id));
        }
    }
    if choices.len() > MAX_ISSUE_CHOICES {
        bail!(t::too_many(locale, MAX_ISSUE_CHOICES));
    }
    Ok(())
}

/// `config` with `choices` as its `field`, if every entry it has that is `in_use`
/// is still there. None at all puts it back on the defaults, which are held to
/// the same.
///
/// # Errors
///
/// The first entry that would go, for whoever asked.
pub(crate) fn with_choices(
    config: &RepoConfig,
    field: IssueField,
    choices: Vec<IssueChoice>,
    in_use: &BTreeSet<String>,
    locale: Locale,
) -> Result<RepoConfig> {
    let mut changed = config.clone();
    *field.stored(&mut changed) = choices;
    let (current, effective) = (field.effective(config), field.effective(&changed));
    let missing = current
        .iter()
        .find(|c| in_use.contains(&c.id) && !effective.iter().any(|kept| kept.id == c.id));
    if let Some(missing) = missing {
        bail!(field.in_use_error(locale, &missing.id));
    }
    Ok(changed)
}

/// Which of the two lists a save replaces.
#[derive(Clone, Copy)]
pub enum IssueField {
    Priority,
    Kind,
}

impl IssueField {
    pub(crate) fn effective(self, config: &RepoConfig) -> std::borrow::Cow<'_, [IssueChoice]> {
        match self {
            Self::Priority => config.effective_issue_priorities(),
            Self::Kind => config.effective_issue_kinds(),
        }
    }

    fn stored(self, config: &mut RepoConfig) -> &mut Vec<IssueChoice> {
        match self {
            Self::Priority => &mut config.issue_priorities,
            Self::Kind => &mut config.issue_kinds,
        }
    }

    fn invalid_line_error(self, locale: Locale, line: &str) -> String {
        match self {
            Self::Priority => t::invalid_line(locale, line),
            Self::Kind => t::invalid_kind_line(locale, line),
        }
    }

    fn in_use_error(self, locale: Locale, id: &str) -> String {
        match self {
            Self::Priority => t::priority_in_use(locale, id),
            Self::Kind => t::kind_in_use(locale, id),
        }
    }
}

/// Every entry `config` has in `field`, for [`set_choices`] when what the issues hold
/// can't be told, as [`super::workflow::every_state`].
pub fn every_choice(config: &RepoConfig, field: IssueField) -> BTreeSet<String> {
    field.effective(config).iter().map(|c| c.id.clone()).collect()
}

/// Which of the repo's current entries some issue holds, for [`set_choices`]; a
/// confidential issue counts, and without a tracker to ask all of them do. Both as in
/// [`super::workflow::states_in_use`], and so is who mustn't be answered by it.
///
/// # Errors
///
/// The configured tracker can't be asked.
pub async fn choices_in_use(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    config: &RepoConfig,
    field: IssueField,
) -> Result<BTreeSet<String>> {
    #[cfg(feature = "tracker")]
    if let Some(tracker) = &ctx.tracker {
        let in_use = crate::tracker_client::issue_field_ids(tracker, &resolved.uid).await?;
        return Ok(match field {
            IssueField::Priority => in_use.priorities,
            IssueField::Kind => in_use.kinds,
        });
    }
    #[cfg(not(feature = "tracker"))]
    let _ = (ctx, resolved);
    Ok(every_choice(config, field))
}

/// Replaces the repo's priorities or kinds in one CAS write (full replace,
/// same shape as `domain::workflow::set_states`): adding, renaming and
/// reordering are free. An empty text stores an empty list, which puts the
/// repo back on the defaults. A current entry some issue holds (`in_use`,
/// from tracker's own scan) must still be in the resulting effective list,
/// so no issue is left pointing at an entry nobody can pick or filter by.
/// An in-use id already missing from the current list is not checked: it
/// can't be dropped twice, and refusing on it would block every save. New
/// levels don't look at the issues: what they no longer allow stays stored.
///
/// # Errors
///
/// A malformed line, a duplicate or invalid id, a level out of range, more than
/// [`MAX_ISSUE_CHOICES`], an in-use id missing from the result, or a failed
/// read/write of the repo config.
pub async fn set_choices(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    field: IssueField,
    raw: &str,
    in_use: &BTreeSet<String>,
    locale: Locale,
) -> Result<(Cas, Vec<IssueChoice>)> {
    let choices = parse_choices(raw, field, locale)?;
    let (config, etag) = resolved.remote.get_repo_config().await?;
    let config = with_choices(&config, field, choices, in_use, locale)?;
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, field.effective(&config).into_owned()))
}
