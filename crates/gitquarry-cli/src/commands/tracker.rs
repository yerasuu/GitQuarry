//! What `gq issue`, `gq milestone` and `gq board` share: the argument
//! groups they repeat and the small pieces of the request and the report.

use crate::cli::{IfMatchArgs, RepoArg, WriteArgs};
use crate::error::Error;
use clap::{Args, ValueEnum};

/// An issue or a milestone of a repo, by its number.
#[derive(Debug, Args)]
pub struct Numbered {
    #[command(flatten)]
    pub repo: RepoArg,
    /// Its number
    pub number: u64,
}

/// What `--status` filters a listing by.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Status {
    Open,
    Closed,
    All,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Closed => "closed",
            Status::All => "all",
        }
    }
}

/// The `If-Match` value for `--if-match VERSION`. The server compares the
/// quoted tag it sent, so a bare `MTc` is quoted; `*` and an already quoted
/// tag go as they are.
pub fn version(args: &IfMatchArgs) -> Option<String> {
    args.if_match.as_deref().map(|raw| {
        let raw = raw.trim();
        if raw == "*" || raw.starts_with('"') || raw.starts_with("W/") {
            raw.to_string()
        } else {
            format!("\"{raw}\"")
        }
    })
}

/// What a `PATCH` with no field to send reports, naming the flags that
/// would have made one.
pub fn nothing_to_change(flags: &str) -> Error {
    Error::usage("nothing to change").with_hint(format!("pass {flags}"))
}

/// The line a write's report starts with.
pub fn outcome(write: &WriteArgs, done: &str, would: &str) -> String {
    if write.dry_run {
        format!("Dry run, nothing changed. {would}")
    } else {
        done.to_string()
    }
}

/// `none` clears a field an edit sets to `null`; anything else sets it.
pub fn clearable(value: Option<String>) -> Option<serde_json::Value> {
    value.map(|v| {
        if v.eq_ignore_ascii_case("none") {
            serde_json::Value::Null
        } else {
            serde_json::Value::from(v)
        }
    })
}
