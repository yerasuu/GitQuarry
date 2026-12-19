//! Text search over a tree (`git grep`), for clients that read a repo
//! without cloning it.

use anyhow::Result;
use std::ffi::OsStr;
use std::path::Path;

/// One matching line.
#[derive(Debug)]
pub struct GrepMatch {
    pub path: String,
    /// 1-based.
    pub line: u64,
    /// The line without its newline, lossily decoded.
    pub text: String,
}

/// Lines of text files in the tree of `rev` that contain `query` as a fixed
/// string (never a regex: a pattern a client sends must not be able to
/// cost the server catastrophic backtracking), limited to `pathspec`, in
/// path then line order. Binary files are skipped.
///
/// The second field says git's output was cut at `max_bytes`: the matches
/// returned are then the first ones, whole, and the rest are missing.
/// `rev` must be a full sha, which is what every path comes prefixed with.
pub async fn grep(
    git_dir: &Path,
    rev: &str,
    query: &str,
    ignore_case: bool,
    pathspec: Option<&str>,
    max_bytes: u64,
) -> Result<(Vec<GrepMatch>, bool)> {
    let mut args = vec![
        OsStr::new("grep"),
        OsStr::new("-z"),
        OsStr::new("-n"),
        OsStr::new("-I"),
        OsStr::new("-F"),
        OsStr::new("--no-color"),
        OsStr::new("--no-textconv"),
    ];
    if ignore_case {
        args.push(OsStr::new("-i"));
    }
    args.extend([
        OsStr::new("-e"),
        OsStr::new(query),
        OsStr::new("--end-of-options"),
        OsStr::new(rev),
    ]);
    if let Some(pathspec) = pathspec {
        args.extend([OsStr::new("--"), OsStr::new(pathspec)]);
    }
    // Exit code 1 is "no line matched", an empty answer and not a failure.
    let (out, truncated) = crate::git::run_truncating_accepting(Some(git_dir), &args, max_bytes, &[0, 1]).await?;
    let prefix = format!("{rev}:");
    // "<rev>:<path>\0<line>\0<text>\n"; under `-z` only the separators are
    // NULs, and a text file's line holds none (`-I` skipped any that did).
    let mut matches = Vec::new();
    for record in out.split(|&b| b == b'\n') {
        let mut fields = record.splitn(3, |&b| b == 0);
        let (Some(path), Some(line), Some(text)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        let path = String::from_utf8_lossy(path);
        let Some(path) = path.strip_prefix(&prefix) else {
            continue;
        };
        let Some(line) = std::str::from_utf8(line).ok().and_then(|n| n.parse().ok()) else {
            continue;
        };
        matches.push(GrepMatch {
            path: path.to_string(),
            line,
            text: String::from_utf8_lossy(text).into_owned(),
        });
    }
    // The last line may have been cut mid-text.
    if truncated {
        matches.pop();
    }
    Ok((matches, truncated))
}
