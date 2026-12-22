//! Single-commit detail, diffstats, ranged diffs, and mailable patches.

use super::log::{CommitInfo, log};
use crate::git::run;
use anyhow::Result;
use std::ffi::OsStr;
use std::path::Path;

/// Detail of a commit: metadata + full diff (`git show`).
/// [`show_commit`] with a ceiling on the patch, for the HTML commit page.
///
/// The third field says the patch was cut short, so the page can offer the
/// raw one instead of rendering the rest — a merge of a long-lived branch
/// produces megabytes of diff (measured at 1.29MB of HTML for one ordinary
/// merge in this repo's own history), all of it escaped, colorized and
/// parsed by the browser for a page nobody scrolls to the end of. The raw
/// endpoints (`webui::export::patch`/`rawdiff`) stay uncapped: a download
/// is exactly where the whole thing belongs.
pub async fn show_commit_capped(git_dir: &Path, sha: &str, max_bytes: u64) -> Result<(CommitInfo, String, bool)> {
    let info = commit_info(git_dir, sha).await?;
    let (out, truncated) = crate::git::run_truncating(Some(git_dir), &show_args(sha), max_bytes).await?;
    Ok((info, String::from_utf8_lossy(&out).into_owned(), truncated))
}

pub async fn show_commit(git_dir: &Path, sha: &str) -> Result<(CommitInfo, String)> {
    let info = commit_info(git_dir, sha).await?;
    let out = run(Some(git_dir), &show_args(sha)).await?;
    Ok((info, String::from_utf8_lossy(&out).into_owned()))
}

/// The one commit `sha` names, with its signature presence filled in — this
/// page always renders a signature badge, so the pass `log` no longer does
/// inline belongs here.
async fn commit_info(git_dir: &Path, sha: &str) -> Result<CommitInfo> {
    let mut found = log(git_dir, sha, 1, None).await?;
    super::mark_signed(git_dir, &mut found).await?;
    // `git log` prints nothing, and succeeds, for the id of a tree or a blob.
    found
        .into_iter()
        .next()
        .ok_or_else(|| super::NoSuchPath::rev(sha).into())
}

/// `git show`'s arguments for one commit's patch, shared by the capped and
/// uncapped readers so the two can never render different bytes.
fn show_args(sha: &str) -> Vec<&OsStr> {
    vec![
        OsStr::new("show"),
        OsStr::new("--format="),
        // A merge commit has no patch at all under plain `git show`:
        // with more than one parent, git refuses to guess which one to
        // diff against and prints nothing. Every merge — including the
        // ones this app creates itself when a merge request is merged —
        // therefore rendered as an empty commit page.
        //
        // `-m --first-parent` diffs against the first parent only,
        // which for a merge is "what this merge brought onto the
        // branch" — the question a reader opening a merge commit is
        // actually asking. `--cc` (the combined diff) is the other
        // option and the wrong one here: it shows only hunks that
        // differ from *every* parent, so a conflict-free merge — which
        // is nearly all of them — still comes out empty.
        //
        // No effect on an ordinary single-parent commit: same bytes
        // either way.
        OsStr::new("-m"),
        OsStr::new("--first-parent"),
        OsStr::new("--end-of-options"),
        OsStr::new(sha),
    ]
}

/// Diffstat summary of a commit (`git show --stat`), without the patch body.
/// `--first-parent` for the same reason [`show_commit`] passes it: the stat
/// and the patch below it must count the same files, and on a merge commit
/// they otherwise disagree.
pub async fn diffstat(git_dir: &Path, sha: &str) -> Result<String> {
    let out = run(
        Some(git_dir),
        &[
            OsStr::new("show"),
            OsStr::new("--stat"),
            OsStr::new("--first-parent"),
            OsStr::new("--format="),
            OsStr::new("--end-of-options"),
            OsStr::new(sha),
        ],
    )
    .await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Diff between two revs, cut off after `max_bytes`. Three-dot
/// (`base...head`): changes on `head` since it diverged from `base`, not
/// polluted by unrelated commits `base` gained meanwhile — the semantics a
/// "compare" view wants, not a plain two-dot diff.
///
/// The second field says the output was cut short. Both callers render it
/// as HTML for whoever can read the repo, anonymous visitors of a public one
/// included, and a range from a root commit to a branch tip is the whole
/// history's worth of patch: the ceiling bounds memory and the page, the
/// same way [`show_commit_capped`] does for one commit.
pub async fn diff_range(git_dir: &Path, base: &str, head: &str, max_bytes: u64) -> Result<(String, bool)> {
    let range = format!("{base}...{head}");
    let (out, truncated) = match crate::git::run_truncating(
        Some(git_dir),
        &[OsStr::new("diff"), OsStr::new("--end-of-options"), OsStr::new(&range)],
        max_bytes,
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(super::unless_unknown_rev(git_dir, &range, e).await),
    };
    Ok((String::from_utf8_lossy(&out).into_owned(), truncated))
}

/// Diffstat summary of [`diff_range`], without the patch body, under the
/// same kind of ceiling: one line per touched file is still unbounded
/// across a large enough range.
pub async fn diffstat_range(git_dir: &Path, base: &str, head: &str, max_bytes: u64) -> Result<(String, bool)> {
    let range = format!("{base}...{head}");
    let (out, truncated) = match crate::git::run_truncating(
        Some(git_dir),
        &[
            OsStr::new("diff"),
            OsStr::new("--stat"),
            OsStr::new("--end-of-options"),
            OsStr::new(&range),
        ],
        max_bytes,
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(super::unless_unknown_rev(git_dir, &range, e).await),
    };
    Ok((String::from_utf8_lossy(&out).into_owned(), truncated))
}

/// Every path touched by [`diff_range`]'s same three-dot range, as stored
/// (never C-quoted, or no `git::codeowners` pattern would match it) and with
/// both paths of a rename (the old one's owners have a say too), no patch
/// body — what `git::codeowners` matches against, and what a
/// required-reviewers/CODEOWNERS merge gate needs instead of the raw diff
/// text every other caller in this file wants.
pub async fn diff_range_name_only(git_dir: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let range = format!("{base}...{head}");
    let out = run(
        Some(git_dir),
        &[
            OsStr::new("diff"),
            OsStr::new("--name-only"),
            OsStr::new("--no-renames"),
            OsStr::new("-z"),
            OsStr::new("--end-of-options"),
            OsStr::new(&range),
        ],
    )
    .await?;
    Ok(String::from_utf8_lossy(&out)
        .split_terminator('\0')
        .map(str::to_string)
        .collect())
}

/// `git format-patch --stdout -1 <sha>`: the commit as a mailable patch.
pub async fn format_patch(git_dir: &Path, sha: &str) -> Result<String> {
    let out = match run(
        Some(git_dir),
        &[
            OsStr::new("format-patch"),
            OsStr::new("--stdout"),
            OsStr::new("-1"),
            OsStr::new("--end-of-options"),
            OsStr::new(sha),
        ],
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(super::unless_unknown_rev(git_dir, sha, e).await),
    };
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// One file of [`diff_tree_files`]: the lines it gained and lost, `None`
/// both for a binary file.
#[derive(Debug)]
pub struct FileChange {
    pub path: String,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
}

/// `git diff`'s options shared by [`diff_tree_files`] and
/// [`diff_tree_patch`], so both describe the same set of files. Without
/// rename detection a file moved into `pathspec` from outside it shows as
/// an add, never with its old path beside it; no external diff or textconv
/// driver runs on a mirror's content.
fn tree_diff_args<'a>(format: &'a str, base: &'a str, head: &'a str, pathspec: Option<&'a str>) -> Vec<&'a OsStr> {
    let mut args = vec![
        OsStr::new("diff"),
        OsStr::new(format),
        OsStr::new("--no-renames"),
        OsStr::new("--no-ext-diff"),
        OsStr::new("--no-textconv"),
        OsStr::new("--no-color"),
        OsStr::new("--end-of-options"),
        OsStr::new(base),
        OsStr::new(head),
    ];
    if let Some(pathspec) = pathspec {
        args.extend([OsStr::new("--"), OsStr::new(pathspec)]);
    }
    args
}

/// The files that differ between the trees of `base` and `head` (two-dot,
/// as `git diff base head`), limited to `pathspec`, in git's path order.
/// The second field says the listing was cut at `max_bytes`; the files
/// returned are then whole, the rest missing.
pub async fn diff_tree_files(
    git_dir: &Path,
    base: &str,
    head: &str,
    pathspec: Option<&str>,
    max_bytes: u64,
) -> Result<(Vec<FileChange>, bool)> {
    let mut args = tree_diff_args("--numstat", base, head, pathspec);
    args.insert(1, OsStr::new("-z"));
    let (out, truncated) = crate::git::run_truncating(Some(git_dir), &args, max_bytes).await?;
    // "<added>\t<deleted>\t<path>\0", `-` for both counts on a binary file.
    let mut files = Vec::new();
    for record in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let record = String::from_utf8_lossy(record);
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        files.push(FileChange {
            path: path.to_string(),
            additions: added.parse().ok(),
            deletions: deleted.parse().ok(),
        });
    }
    // A record cut at the cap may parse with a partial path.
    if truncated {
        files.pop();
    }
    Ok((files, truncated))
}

/// The unified patch of [`diff_tree_files`]' same comparison, cut off after
/// `max_bytes`; the second field says it was.
pub async fn diff_tree_patch(
    git_dir: &Path,
    base: &str,
    head: &str,
    pathspec: Option<&str>,
    max_bytes: u64,
) -> Result<(String, bool)> {
    let args = tree_diff_args("--patch", base, head, pathspec);
    let (out, truncated) = crate::git::run_truncating(Some(git_dir), &args, max_bytes).await?;
    Ok((String::from_utf8_lossy(&out).into_owned(), truncated))
}
