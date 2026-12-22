//! Per-entry "last commit that touched it" for a tree listing — one
//! `git log --name-only` walk instead of one `git log -1 -- <entry>`
//! subprocess per row, which wouldn't scale to a directory with many entries.

use super::log::{CommitInfo, LOG_FORMAT, parse_log_line};
use crate::git::run;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;

/// How many commits of history `git log` itself is allowed to walk looking
/// for matches, regardless of how many `entries` are still unresolved.
/// `Command::output()` buffers the whole child process before this function
/// ever sees a line of it, so an early break on the Rust side alone doesn't
/// bound the git-side cost on a repo whose relevant directory hasn't
/// changed in a very long history — this cap does. An entry not found
/// within the cap is simply absent from the result; callers already treat
/// "no entry" as "unknown", the same as any other missing history.
const HISTORY_CAP: usize = 400;

/// For each name in `entries` (the immediate children of `path`, as
/// returned by [`super::ls_tree`]), the most recent commit whose changes
/// touched it — a file changed directly, or any file underneath it if it's
/// a directory. An entry can be missing from the result if nothing in the
/// last [`HISTORY_CAP`] commits touched it.
pub async fn last_touched(
    git_dir: &Path,
    rev: &str,
    path: &str,
    entries: &[String],
) -> Result<HashMap<String, CommitInfo>> {
    let mut pending: HashSet<&str> = entries.iter().map(String::as_str).collect();
    let mut resolved = HashMap::with_capacity(entries.len());
    if pending.is_empty() {
        return Ok(resolved);
    }

    let scoped = !path.is_empty();
    let limit_flag = format!("-n{HISTORY_CAP}");
    let format = LOG_FORMAT.replacen("%H", "%x00%H", 1);
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("log"),
        OsStr::new(&format),
        // Same `YYYY/MM/DD` display format `log_args` uses -- this walk
        // feeds the tree view's own "last touched" date column.
        OsStr::new("--date=format:%Y/%m/%d"),
        // One path per change, the new one for a rename: the path the commit
        // left behind, which is what a still-current entry matches.
        OsStr::new("--name-only"),
        // Names as stored, as `ls_tree` returns them, never C-quoted.
        OsStr::new("-z"),
        OsStr::new(&limit_flag),
        OsStr::new("--end-of-options"),
        OsStr::new(rev),
    ];
    if scoped {
        args.push(OsStr::new("--"));
        args.push(OsStr::new(path));
    }
    let out = run(Some(git_dir), &args).await?;
    let out = String::from_utf8_lossy(&out);

    let prefix = if scoped { format!("{path}/") } else { String::new() };
    let mut current: Option<CommitInfo> = None;
    // Each commit is "\0<header>\0", then "\n<path>\0", "<path>\0"... if it has
    // changes, so an empty field announces a header. Told apart by position,
    // since a stored name may hold any other byte a header does.
    let mut at_header = false;
    let mut first_path = false;
    for field in out.split('\0') {
        if pending.is_empty() {
            break;
        }
        if field.is_empty() {
            at_header = true;
            continue;
        }
        if at_header {
            current = parse_log_line(field);
            at_header = false;
            first_path = true;
            continue;
        }
        let changed = if first_path {
            field.strip_prefix('\n').unwrap_or(field)
        } else {
            field
        };
        first_path = false;
        let Some(commit) = current.as_ref() else { continue };
        let rel = if scoped {
            match changed.strip_prefix(&prefix) {
                Some(r) => r,
                None => continue,
            }
        } else {
            changed
        };
        let child = rel.split('/').next().unwrap_or(rel);
        if pending.remove(child) {
            resolved.insert(child.to_string(), commit.clone());
        }
    }
    Ok(resolved)
}
