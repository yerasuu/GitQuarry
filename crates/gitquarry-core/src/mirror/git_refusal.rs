//! What git refuses in a push once the `pre-receive` hook has accepted it.
//!
//! `receive-pack` runs the hook before it looks at the refs themselves, so a
//! hook that writes `refs.json` first would record a ref the client is then
//! told was refused, and one no mirror can hold stops every later sync of
//! the repo. [`refusal`] and [`conflict`] settle it before anything is
//! written.

use super::RefUpdate;
use super::hook::is_zero_sha;
use crate::git;
use crate::git::ref_dry_run::{self, RefChange};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::ops::Bound;
use std::path::Path;

/// How git groups the refs of a push into transactions.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Landing {
    /// Deletions first, then the rest: a plain push.
    DeletesFirst,
    /// All at once (`git push --atomic`). git then refuses a ref nested in
    /// the name of one the same push deletes.
    Atomic,
}

/// The ref of `refs` that can't exist next to `name`: one is a directory on
/// the path of the other.
fn nested<'a>(refs: &BTreeSet<&'a str>, name: &str) -> Option<&'a str> {
    let above = name.match_indices('/').find_map(|(i, _)| refs.get(&name[..i]).copied());
    above.or_else(|| {
        let inside = format!("{name}/");
        refs.range::<str, _>((Bound::Included(inside.as_str()), Bound::Unbounded))
            .next()
            .copied()
            .filter(|other| other.starts_with(&inside))
    })
}

/// The ref in `refs` that keeps `name` from being created, for a writer that
/// has no push to check.
pub(crate) fn nested_ref<'a>(refs: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    nested(&refs.keys().map(String::as_str).collect(), name)
}

/// Why `refs`, a manifest's with `updates` applied, can't all exist in one
/// repository. Only pairs an update is part of are looked at.
pub(crate) fn conflict(refs: &BTreeMap<String, String>, updates: &[RefUpdate]) -> Option<String> {
    let names = refs.keys().map(String::as_str).collect();
    updates.iter().filter(|u| !is_zero_sha(&u.new)).find_map(|u| {
        let other = nested(&names, &u.refname)?;
        Some(format!(
            "push rejected: '{}' and '{other}' can't both exist, one is inside the name of the other",
            u.refname
        ))
    })
}

fn change(update: &RefUpdate) -> RefChange<'_> {
    RefChange {
        refname: &update.refname,
        old: &update.old,
        new: &update.new,
    }
}

/// Why `receive-pack` would refuse `updates` in `mirror`, whose exclusive
/// lock the caller holds: otherwise the answer can be stale by the time git
/// acts. git refuses ref by ref and a hook only the whole push, so one bad
/// ref refuses them all.
///
/// Refs nested in one another across `updates` and the refs a push leaves
/// alone are only partly covered; [`conflict`] settles those.
///
/// # Errors
///
/// git can't be run.
pub(crate) async fn refusal(
    mirror: &Path,
    objects: Option<&Path>,
    updates: &[RefUpdate],
    landing: Landing,
) -> Result<Option<String>> {
    let reject = |why: String| Ok(Some(format!("push rejected: {why}")));

    // receive-pack's own rule, stricter than the ref transaction's.
    if let Some(update) = updates
        .iter()
        .find(|u| !is_zero_sha(&u.new) && u.refname.strip_prefix("refs/").is_none_or(|name| !name.contains('/')))
    {
        return reject(format!("'{}' is not a valid ref name", update.refname));
    }

    let deleted: BTreeSet<&str> = match landing {
        Landing::Atomic => BTreeSet::new(),
        Landing::DeletesFirst => updates
            .iter()
            .filter(|u| is_zero_sha(&u.new))
            .map(|u| u.refname.as_str())
            .collect(),
    };
    let (replacing, rest): (Vec<&RefUpdate>, Vec<&RefUpdate>) = updates
        .iter()
        .partition(|u| !is_zero_sha(&u.new) && nested(&deleted, &u.refname).is_some());

    if let Some(why) = ref_dry_run::refusal(mirror, objects, rest.into_iter().map(change)).await? {
        return reject(why);
    }
    if !replacing.is_empty() {
        // These only fit once the deletes are committed, which a dry run in
        // the mirror can't show, so a repository without refs answers.
        let empty = git::tree_edit::quarantine(mirror).await?;
        let created = replacing.iter().copied().map(change);
        if let Some(why) = ref_dry_run::refusal(empty.path(), objects, created).await? {
            return reject(why);
        }
        for update in replacing {
            let lock = mirror.join(format!("{}.lock", update.refname));
            match tokio::fs::symlink_metadata(&lock).await {
                Ok(_) => return reject(format!("cannot lock ref '{}': it is locked", update.refname)),
                // Not a directory: the deleted ref's own file is still there.
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(e) => return Err(e).with_context(|| format!("looking for {}", lock.display())),
            }
        }
    }
    Ok(refused_by_config(mirror, updates)
        .await?
        .map(|why| format!("push rejected: {why}")))
}

/// More than any sane `receive.*` configuration.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// The `receive.*` settings that make git refuse a ref. Nothing here sets
/// them, but a mirror also reads the host's system and user git config.
async fn refused_by_config(mirror: &Path, updates: &[RefUpdate]) -> Result<Option<String>> {
    let args = [
        "config",
        "-z",
        "--get-regexp",
        r"^(receive\.(denydeletes|denynonfastforwards|hiderefs)|transfer\.hiderefs)$",
    ]
    .map(OsStr::new);
    // 1 is "no such key".
    let (out, _) = git::run_truncating_accepting(Some(mirror), &args, MAX_CONFIG_BYTES, &[0, 1]).await?;
    let out = String::from_utf8_lossy(&out);
    let (mut deny_deletes, mut deny_non_fast_forwards, mut hidden) = (false, false, Vec::new());
    for entry in out.split_terminator('\0') {
        // A key without `=` has no value, and means true.
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        match key {
            "receive.denydeletes" => deny_deletes = config_bool(value),
            "receive.denynonfastforwards" => deny_non_fast_forwards = config_bool(value),
            _ => hidden.push(value),
        }
    }
    for update in updates {
        let name = &update.refname;
        if is_hidden(&hidden, name) {
            return Ok(Some(format!("'{name}' is hidden by the server's git configuration")));
        }
        if !name.starts_with("refs/heads/") || is_zero_sha(&update.old) {
            continue;
        }
        if is_zero_sha(&update.new) {
            if deny_deletes {
                return Ok(Some(format!("'{name}': the server's git configuration denies deletes")));
            }
        } else if deny_non_fast_forwards && !git::is_ancestor(mirror, &update.old, &update.new).await? {
            return Ok(Some(format!(
                "'{name}': the server's git configuration denies non-fast-forward pushes"
            )));
        }
    }
    Ok(None)
}

fn config_bool(value: &str) -> bool {
    !["false", "no", "off", "0", ""]
        .iter()
        .any(|no| value.eq_ignore_ascii_case(no))
}

/// git's `hideRefs` match: the last pattern that covers `name` decides, and
/// `!` in front of it un-hides. `^` only matters with ref namespaces.
fn is_hidden(patterns: &[&str], name: &str) -> bool {
    patterns
        .iter()
        .rev()
        .find_map(|pattern| {
            let (hides, prefix) = match pattern.strip_prefix('!') {
                Some(prefix) => (false, prefix),
                None => (true, *pattern),
            };
            let prefix = prefix.strip_prefix('^').unwrap_or(prefix).trim_end_matches('/');
            let rest = name.strip_prefix(prefix)?;
            (rest.is_empty() || rest.starts_with('/')).then_some(hides)
        })
        .unwrap_or(false)
}
