//! `CODEOWNERS` (GitHub's own file, same location convention: repo root)
//! parsing and path matching — a deliberate *subset* of gitignore-style
//! glob syntax, not a full implementation: exact paths, a `dir/` prefix
//! (everything under that directory), a bare `*`-pattern with no `/`
//! (matched against any path's final segment, repo-wide — `*.rs` matches
//! `src/lib.rs` just as much as `lib.rs`), and per-segment `*`/`**` inside a
//! `/`-containing pattern. Real CODEOWNERS files lean on a handful of
//! common shapes in practice; this covers those without pulling in a full
//! gitignore-matching crate for the long tail of edge cases nothing in
//! this codebase's own usage needs.
//!
//! Same "last matching rule wins, never a union of every match" semantics
//! GitHub's own CODEOWNERS has: a later, more specific rule overriding an
//! earlier, broader one is the whole point of listing them top-to-bottom.

use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub pattern: String,
    pub owners: Vec<String>,
}

/// Parses `CODEOWNERS` content: one rule per non-empty, non-comment line,
/// `<pattern> <owner> [<owner>...]`. Owners keep their leading `@` stripped
/// (GitHub's convention is `@username`, this codebase's usernames never
/// have one) — a line naming zero owners is skipped, same as a line that's
/// just a comment.
pub fn parse(content: &str) -> Vec<Rule> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pattern = parts.next()?.to_string();
            let owners: Vec<String> = parts.map(|o| o.trim_start_matches('@').to_string()).collect();
            (!owners.is_empty()).then_some(Rule { pattern, owners })
        })
        .collect()
}

/// The owners of the *last* rule in `rules` whose pattern matches `path`, or
/// an empty slice if nothing matches — same precedence CODEOWNERS itself
/// documents (bottom-most matching entry wins, entirely, not merged with
/// earlier matches).
pub fn owners_for_path<'a>(rules: &'a [Rule], path: &str) -> &'a [String] {
    rules
        .iter()
        .rev()
        .find(|rule| matches(&rule.pattern, path))
        .map(|rule| rule.owners.as_slice())
        .unwrap_or(&[])
}

/// Everyone [`owners_for_path`] names for at least one of `paths`. Blocking:
/// it takes as long as `rules` times `paths`.
pub fn owners_for_paths(rules: &[Rule], paths: &[String]) -> BTreeSet<String> {
    // One rule usually decides many paths, and its list of owners can be long.
    let mut deciding = HashSet::new();
    paths
        .iter()
        .map(|path| owners_for_path(rules, path))
        .filter(|owners| deciding.insert(owners.as_ptr()))
        .flatten()
        .cloned()
        .collect()
}

/// Whole-string, `/`-segmented glob match — `*` within one segment, `**`
/// spanning zero or more segments — with none of [`matches`]'s CODEOWNERS-
/// specific rules (leading-`/` stripping, a trailing `/` meaning "everything
/// under this directory", a slash-free pattern matching any path's *last*
/// segment repo-wide). Every segment of `pattern` is matched positionally
/// against `candidate`: `release/*` matches `release/1.0` but not
/// `team/release/1.0` (use `**/release/*` for that) — the predictable
/// behavior a caller matching whole names (e.g. branch names, not file
/// paths) wants, rather than CODEOWNERS' own path conventions.
pub fn segments_match(pattern: &str, candidate: &str) -> bool {
    match_segments(pattern.split('/'), candidate.split('/'), segment_glob)
}

fn matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    if let Some(dir) = pattern.strip_suffix('/') {
        return path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    }
    if !pattern.contains('/') {
        let basename = path.rsplit('/').next().unwrap_or(path);
        return segment_glob(pattern, basename);
    }
    segments_match(pattern, path)
}

/// Whether the segments of `pattern` match all of `path`'s, in order: `**` (a
/// segment of its own) takes zero or more of them, and any other takes one
/// that `segment` accepts.
///
/// Patterns come from whoever can push, so this neither recurses nor
/// allocates, and calls `segment` at most once per pair of segments. On a
/// mismatch only the last `**` takes one more segment: an earlier one taking
/// more would leave less of `path` for the same rest of the pattern.
pub fn match_segments<'p, 't>(
    mut pattern: impl Iterator<Item = &'p str> + Clone,
    mut path: impl Iterator<Item = &'t str> + Clone,
    segment: impl Fn(&str, &str) -> bool,
) -> bool {
    let mut last_double_star = None;
    loop {
        let wanted = pattern.next();
        if wanted == Some("**") {
            last_double_star = Some((pattern.clone(), path.clone()));
            continue;
        }
        let matched = match (wanted, path.next()) {
            (None, None) => return true,
            // No `**` can make up for a path that is already too short.
            (Some(_), None) => return false,
            (None, Some(_)) => false,
            (Some(wanted), Some(name)) => segment(wanted, name),
        };
        if matched {
            continue;
        }
        let Some((after, rest)) = &mut last_double_star else {
            return false;
        };
        rest.next();
        pattern = after.clone();
        path = rest.clone();
    }
}

/// `*` within one path segment (never crosses `/`, this is only ever called
/// with a single segment on each side) — splits `pattern` on `*` into
/// literal parts and checks they occur in `text` in order, anchored at the
/// start/end unless `pattern` itself starts/ends with `*`.
fn segment_glob(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let anchored_start = !pattern.starts_with('*');
    let anchored_end = !pattern.ends_with('*');
    let parts: Vec<&str> = pattern.split('*').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return true; // pattern was just "*" (or "**", but that never reaches here)
    }

    let mut rest = text;
    for (i, part) in parts.iter().enumerate() {
        let is_first = i == 0;
        let is_last = i == parts.len() - 1;
        if is_first && anchored_start {
            let Some(r) = rest.strip_prefix(part) else { return false };
            rest = r;
        } else if is_last && anchored_end {
            return rest.ends_with(part);
        } else {
            let Some(idx) = rest.find(part) else { return false };
            rest = &rest[idx + part.len()..];
        }
    }
    true
}
