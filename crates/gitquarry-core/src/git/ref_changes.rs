//! Writes the refs a sync brought into a mirror: many at once, from a source
//! that may name refs git doesn't let anybody write.

use super::{list_refs, run_with_stdin, run_writer};
use anyhow::{Result, bail};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;

/// Longest file name, less the `.lock` git adds to it while it writes a ref.
const MAX_NAME_PART: usize = 255 - ".lock".len();

/// Longest path the system takes, less that `.lock`, a `/` and the final zero.
const MAX_PATH: usize = 4096 - 8;

/// A ref [`apply_ref_changes`] left as it was because git would refuse it, with
/// the object it should point at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedRef {
    pub name: String,
    pub sha: String,
}

/// Points each `(name, id)` of `updates` at its object and removes `deletes`,
/// in one `git update-ref --stdin` instead of one process per ref:
/// [`crate::mirror::sync_bare_repo_from_s3`] runs on every `info/refs` and
/// `upload-pack`. Both are expected to hold real changes only.
///
/// Every change is made or none is, also if the future is dropped, except
/// that a ref in the way of a new one may be gone already. git may still be
/// at work after a drop.
///
/// A ref git would refuse is left as it was, with a warning, and the others
/// are written: whoever a mirror follows could otherwise keep all of it from
/// being synced with a single one. Those are returned: nothing in the mirror
/// reaches their objects, so a caller that drops unreachable ones, or that takes
/// a ref the mirror lacks for a deleted one, has to look at them.
///
/// # Errors
///
/// git failing, for instance because the object of a ref is missing, or a name
/// or id with a line end, which would be another command for git.
pub(crate) async fn apply_ref_changes(
    git_dir: &Path,
    updates: &[(String, String)],
    deletes: &[String],
) -> Result<Vec<RefusedRef>> {
    if updates.is_empty() && deletes.is_empty() {
        return Ok(Vec::new());
    }
    let fields = updates.iter().flat_map(|(name, oid)| [name, oid]).chain(deletes);
    if let Some(field) = fields.into_iter().find(|field| field.contains('\n')) {
        bail!("a ref change contains a newline: {field:?}");
    }

    let deleted: HashSet<&str> = deletes.iter().map(String::as_str).collect();
    let mut held = list_refs(git_dir).await?;
    held.retain(|name| !deleted.contains(name.as_str()));
    let refused = refused(git_dir, updates, &held).await?;
    if !refused.is_empty() {
        let example = refused.iter().min().copied().unwrap_or_default();
        tracing::warn!(
            mirror = %git_dir.display(),
            count = refused.len(),
            example = %example.chars().take(200).collect::<String>(),
            "refs that git doesn't let anybody write were left out of a sync"
        );
    }
    let (left_out, updates): (Vec<_>, Vec<_>) = updates.iter().partition(|(name, _)| refused.contains(name.as_str()));

    // git doesn't write `a/b` in the transaction that removes `a`, nor the
    // other way round.
    let (first, rest) = split_deletes(deletes, updates.iter().map(|(name, _)| name.as_str()));
    write_refs(git_dir, &[], &first).await?;
    write_refs(git_dir, &updates, &rest).await?;
    Ok(left_out
        .into_iter()
        .map(|(name, sha)| RefusedRef {
            name: name.clone(),
            sha: sha.clone(),
        })
        .collect())
}

async fn write_refs(git_dir: &Path, updates: &[&(String, String)], deletes: &[&str]) -> Result<()> {
    if updates.is_empty() && deletes.is_empty() {
        return Ok(());
    }
    let mut script = String::from("start\n");
    for (name, oid) in updates {
        script.push_str(&format!("update {name} {oid}\n"));
    }
    for name in deletes {
        script.push_str(&format!("delete {name}\n"));
    }
    // Without `start` and this, git commits whatever it got when its input
    // ends, and a dropped future ends it anywhere.
    script.push_str("commit\n");
    run_writer(
        git_dir,
        &[OsStr::new("update-ref"), OsStr::new("--stdin")],
        script.as_bytes(),
    )
    .await?;
    Ok(())
}

/// The names in `updates` that git would refuse to write next to `held`, each
/// of which would fail the whole transaction.
async fn refused<'a>(git_dir: &Path, updates: &'a [(String, String)], held: &[String]) -> Result<HashSet<&'a str>> {
    let root = git_dir.as_os_str().len();
    let not_commits = branches_without_commit(git_dir, updates).await?;
    let mut refused: HashSet<&str> = updates
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| {
            not_commits.contains(name)
                || root + name.len() > MAX_PATH
                || name.split('/').any(|part| part.len() > MAX_NAME_PART)
        })
        .collect();

    // `None` for a ref the mirror has, which stays whatever comes.
    let mut names: Vec<(&str, Option<&'a str>)> = held.iter().map(|name| (name.as_str(), None)).collect();
    let held: HashSet<&str> = held.iter().map(String::as_str).collect();
    names.extend(
        updates
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| !held.contains(name) && !refused.contains(name))
            .map(|name| (name, Some(name))),
    );
    names.sort_unstable_by(|(a, _), (b, _)| by_folder(a, b));
    let mut last: Option<(&str, Option<&'a str>)> = None;
    for (name, new) in names {
        if let Some((outer, outer_new)) = last
            && is_inside(name, outer)
        {
            if let Some(new) = new {
                refused.insert(new);
                continue;
            }
            refused.extend(outer_new);
        }
        last = Some((name, new));
    }
    Ok(refused)
}

/// The branches in `updates` whose object is there but is no commit. A missing
/// object is not a ref's fault, and is left for git to fail on.
async fn branches_without_commit<'a>(git_dir: &Path, updates: &'a [(String, String)]) -> Result<HashSet<&'a str>> {
    let branches = || updates.iter().filter(|(name, _)| name.starts_with("refs/heads/"));
    let oids: HashSet<&str> = branches().map(|(_, oid)| oid.as_str()).collect();
    if oids.is_empty() {
        return Ok(HashSet::new());
    }
    let mut input = String::new();
    for oid in oids {
        input.push_str(oid);
        input.push('\n');
    }
    let args = [
        OsStr::new("cat-file"),
        OsStr::new("--batch-check=%(objectname) %(objecttype)"),
    ];
    let out = run_with_stdin(git_dir, &args, input.as_bytes()).await?;
    let out = String::from_utf8_lossy(&out);
    let kinds: HashMap<&str, &str> = out.lines().filter_map(|line| line.split_once(' ')).collect();
    Ok(branches()
        .filter(|(_, oid)| matches!(kinds.get(oid.as_str()), Some(&("blob" | "tree" | "tag"))))
        .map(|(name, _)| name.as_str())
        .collect())
}

/// `deletes` in two: those in the way of a name in `written`, and the rest.
fn split_deletes<'a>(deletes: &'a [String], written: impl Iterator<Item = &'a str>) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut names: Vec<(&str, bool)> = deletes.iter().map(|name| (name.as_str(), true)).collect();
    names.extend(written.map(|name| (name, false)));
    names.sort_unstable_by(|(a, _), (b, _)| by_folder(a, b));
    let mut in_the_way = HashSet::new();
    // Neither the deleted refs nor the written ones are inside one another, so
    // a name has at most one other around it.
    let mut last: Option<(&str, bool)> = None;
    for (name, delete) in names {
        if let Some((outer, outer_delete)) = last
            && is_inside(name, outer)
        {
            if delete != outer_delete {
                in_the_way.insert(if delete { name } else { outer });
            }
            continue;
        }
        last = Some((name, delete));
    }
    deletes
        .iter()
        .map(String::as_str)
        .partition(|name| in_the_way.contains(name))
}

/// Puts what is inside a folder right after a ref of the folder's name.
fn by_folder(a: &str, b: &str) -> Ordering {
    let rank = |byte: u8| if byte == b'/' { 0 } else { byte };
    a.bytes().map(rank).cmp(b.bytes().map(rank))
}

fn is_inside(name: &str, folder: &str) -> bool {
    name.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
}
