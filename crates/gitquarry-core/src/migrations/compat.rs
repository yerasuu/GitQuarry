//! The compatibility a release declares with the release before it, read
//! from its `tag-changelog/vX.Y.Z.md` so the deploy script (#309) can decide
//! between a rolling update and a stop without parsing Markdown
//! (`gitquarry release-compat`). `docs/release-compat.md` has the rule that
//! decides which one a release declares.
//!
//! The declaration is one line, `compat: rolling` or
//! `compat: stop-the-world`, exactly as written (trailing whitespace aside),
//! and it is the first non-blank line that isn't a Markdown heading, i.e.
//! right under `# vX.Y.Z`. No other line of the file may start with
//! `compat:`: a second one, even with the same value, is refused rather than
//! letting one of the two win.

use std::fmt;

const PREFIX: &str = "compat:";

/// What a release needs from a deploy, relative to the release before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compat {
    /// The previous release may keep serving the same bucket while this one
    /// starts, and may still be rolled back to.
    Rolling,
    /// Every process of the previous release must be stopped before this
    /// one starts.
    StopTheWorld,
}

impl Compat {
    /// The value as the declaration line and `gitquarry release-compat`
    /// spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Compat::Rolling => "rolling",
            Compat::StopTheWorld => "stop-the-world",
        }
    }
}

impl fmt::Display for Compat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a release's notes carry no usable declaration. Line numbers are
/// 1-based, as an editor shows them.
#[derive(Debug, PartialEq, Eq)]
pub enum CompatError {
    Missing,
    Duplicated {
        lines: Vec<usize>,
    },
    /// The only declaration isn't right under the title.
    Misplaced {
        line: usize,
    },
    /// `text` is the whole line, as written.
    UnknownValue {
        line: usize,
        text: String,
    },
}

impl fmt::Display for CompatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompatError::Missing => write!(f, "no `{PREFIX}` line"),
            CompatError::Duplicated { lines } => {
                write!(f, "more than one `{PREFIX}` line (lines {lines:?})")
            }
            CompatError::Misplaced { line } => write!(
                f,
                "the `{PREFIX}` line (line {line}) must be the first non-blank line after the title"
            ),
            CompatError::UnknownValue { line, text } => write!(
                f,
                "line {line}: `{text}` is neither `{PREFIX} rolling` nor `{PREFIX} stop-the-world`"
            ),
        }
    }
}

impl std::error::Error for CompatError {}

/// Reads the declaration from the whole text of one release's notes.
///
/// # Errors
///
/// [`CompatError`] when there is no declaration, more than one, it isn't
/// right under the title, or its value is neither `rolling` nor
/// `stop-the-world`.
pub fn declared(version_notes: &str) -> Result<Compat, CompatError> {
    let declarations: Vec<_> = version_notes
        .lines()
        .enumerate()
        .filter_map(|(index, line)| line.strip_prefix(PREFIX).map(|rest| (index + 1, line, rest)))
        .collect();
    let (line, text, rest) = match declarations.as_slice() {
        [] => return Err(CompatError::Missing),
        [only] => *only,
        several => {
            return Err(CompatError::Duplicated {
                lines: several.iter().map(|(line, _, _)| *line).collect(),
            });
        }
    };
    let first_body_line = version_notes
        .lines()
        .position(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|index| index + 1);
    if first_body_line != Some(line) {
        return Err(CompatError::Misplaced { line });
    }
    match rest.trim_end() {
        " rolling" => Ok(Compat::Rolling),
        " stop-the-world" => Ok(Compat::StopTheWorld),
        _ => Err(CompatError::UnknownValue {
            line,
            text: text.trim_end().to_string(),
        }),
    }
}
