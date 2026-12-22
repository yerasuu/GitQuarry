//! Tree listing, filename search, and per-language byte stats.

use crate::git::run;
use anyhow::Result;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;

#[derive(Debug)]
pub struct TreeEntry {
    /// Octal, as git stores it: `100644`, `100755`, `120000` (symlink),
    /// `040000` (tree), `160000` (submodule).
    pub mode: String,
    pub kind: String,
    pub sha: String,
    /// The name as stored, never C-quoted.
    pub name: String,
    /// Bytes of a blob; `None` for a tree or a submodule, and for every
    /// entry [`ls_tree`] returns, since only [`ls_tree_sized`] asks git for
    /// sizes.
    pub size: Option<u64>,
}

fn tree_spec(rev: &str, path: &str) -> String {
    if path.is_empty() {
        rev.to_string()
    } else {
        format!("{rev}:{path}")
    }
}

/// Contents of a tree at `rev` (root if `path` is empty).
///
/// # Errors
///
/// [`super::NoSuchPath`] when nothing is there or it isn't a folder, or git
/// failing.
pub async fn ls_tree(git_dir: &Path, rev: &str, path: &str) -> Result<Vec<TreeEntry>> {
    list_tree(git_dir, rev, path, false).await
}

/// [`ls_tree`] with each blob's size filled in, which costs git a size
/// lookup per blob.
pub async fn ls_tree_sized(git_dir: &Path, rev: &str, path: &str) -> Result<Vec<TreeEntry>> {
    list_tree(git_dir, rev, path, true).await
}

/// The entry at `path` in the tree at `rev`, found by listing its parent:
/// `rev:path` syntax names the object but not its mode, and an `ls-tree`
/// pathspec would match globs and directory prefixes, not one exact name.
/// `None` when nothing is there, or a parent segment is not a tree. Never
/// called with the root, which has no entry of its own.
pub async fn entry_at(git_dir: &Path, rev: &str, path: &str) -> Result<Option<TreeEntry>> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    if !parent.is_empty() && !matches!(entry_kind_at(git_dir, rev, parent).await?.as_deref(), Some("tree")) {
        return Ok(None);
    }
    Ok(ls_tree_sized(git_dir, rev, parent)
        .await?
        .into_iter()
        .find(|entry| entry.name == name))
}

/// `git cat-file -t` of `rev:path`; `None` when it names nothing.
async fn entry_kind_at(git_dir: &Path, rev: &str, path: &str) -> Result<Option<String>> {
    let spec = tree_spec(rev, path);
    let out = tokio::process::Command::from(gitquarry_config::child_command("git"))
        .env("GIT_DIR", git_dir)
        .args(["cat-file", "-t", "--end-of-options", &spec])
        .stderr(std::process::Stdio::null())
        .output()
        .await?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

async fn list_tree(git_dir: &Path, rev: &str, path: &str, sized: bool) -> Result<Vec<TreeEntry>> {
    let spec = tree_spec(rev, path);
    let mut args = vec![OsStr::new("ls-tree"), OsStr::new("-z")];
    if sized {
        args.push(OsStr::new("-l"));
    }
    args.extend([OsStr::new("--end-of-options"), OsStr::new(&spec)]);
    let out = match run(Some(git_dir), &args).await {
        Ok(out) => out,
        Err(e) => return Err(super::unless_missing(git_dir, rev, path, "tree", e).await),
    };

    let mut entries = Vec::new();
    // "<mode> <type> <sha>[ <size>]\t<name>\0", the name raw under `-z`.
    for record in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let record = String::from_utf8_lossy(record);
        let Some((meta, name)) = record.split_once('\t') else {
            continue;
        };
        let mut meta_parts = meta.split_whitespace();
        let (Some(mode), Some(kind), Some(sha)) = (meta_parts.next(), meta_parts.next(), meta_parts.next()) else {
            continue;
        };
        entries.push(TreeEntry {
            mode: mode.to_string(),
            kind: kind.to_string(),
            sha: sha.to_string(),
            name: name.to_string(),
            size: meta_parts.next().and_then(|size| size.parse().ok()),
        });
    }
    Ok(entries)
}

/// Every file path in the tree at `rev` (recursive, unlike [`ls_tree`]'s
/// single level) whose name contains `query`, case-insensitively — one
/// `git ls-tree -r` per call, filtered in-process rather than via `git`'s
/// own pathspec matching, so `query` is a plain substring, not a glob the
/// caller has to escape. `query` itself is never validated here — same
/// convention as [`super::log::search_log`], the caller runs it through
/// `validate::validate_query` first. Names are as stored, never C-quoted.
pub async fn search_filenames(git_dir: &Path, rev: &str, query: &str) -> Result<Vec<String>> {
    let out = run(
        Some(git_dir),
        &[
            OsStr::new("ls-tree"),
            OsStr::new("-r"),
            OsStr::new("--name-only"),
            OsStr::new("-z"),
            OsStr::new("--end-of-options"),
            OsStr::new(rev),
        ],
    )
    .await?;
    let query_lower = query.to_ascii_lowercase();
    Ok(String::from_utf8_lossy(&out)
        .split_terminator('\0')
        .filter(|name| name.to_ascii_lowercase().contains(&query_lower))
        .map(str::to_string)
        .collect())
}

/// A bounded extension→language table, not full github-linguist parity —
/// covers common languages; anything else contributes to no language at
/// all rather than an "other" bucket (a handful of misc extensions
/// wouldn't render meaningfully on a bar this narrow anyway). Lowercase,
/// no leading dot.
fn language_for_extension(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "rs" => "Rust",
        "py" => "Python",
        "js" | "mjs" | "cjs" => "JavaScript",
        "ts" => "TypeScript",
        "tsx" => "TSX",
        "jsx" => "JSX",
        "go" => "Go",
        "java" => "Java",
        "kt" | "kts" => "Kotlin",
        "c" | "h" => "C",
        "cpp" | "cc" | "cxx" | "hpp" | "hxx" => "C++",
        "cs" => "C#",
        "rb" => "Ruby",
        "php" => "PHP",
        "swift" => "Swift",
        "scala" => "Scala",
        "hs" => "Haskell",
        "ex" | "exs" => "Elixir",
        "erl" => "Erlang",
        "lua" => "Lua",
        "pl" | "pm" => "Perl",
        "sh" | "bash" | "zsh" => "Shell",
        "ps1" => "PowerShell",
        "sql" => "SQL",
        "html" | "htm" => "HTML",
        "css" => "CSS",
        "scss" | "sass" => "SCSS",
        "vue" => "Vue",
        "svelte" => "Svelte",
        "json" => "JSON",
        "yaml" | "yml" => "YAML",
        "toml" => "TOML",
        "md" | "markdown" => "Markdown",
        "dockerfile" => "Dockerfile",
        "nix" => "Nix",
        "zig" => "Zig",
        "dart" => "Dart",
        "r" => "R",
        "jl" => "Julia",
        _ => return None,
    })
}

/// Approximate per-language byte totals across the tree at `rev`, sorted
/// by size descending — one `git ls-tree -r -l` (`-l` already gives each
/// blob's size, unlike [`ls_tree`]/[`search_filenames`], so there's no
/// second `cat-file`/[`super::blob::blob_size`] call per file). See
/// [`language_for_extension`] for what counts as a "language" here.
///
/// # Errors
///
/// [`super::NoSuchPath`] when `rev` names nothing, or git failing.
pub async fn language_stats(git_dir: &Path, rev: &str) -> Result<Vec<(String, u64)>> {
    let out = match run(
        Some(git_dir),
        &[
            OsStr::new("ls-tree"),
            OsStr::new("-r"),
            OsStr::new("-l"),
            OsStr::new("-z"),
            OsStr::new("--end-of-options"),
            OsStr::new(rev),
        ],
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(super::unless_unknown_rev(git_dir, rev, e).await),
    };
    let mut totals: HashMap<&'static str, u64> = HashMap::new();
    for line in String::from_utf8_lossy(&out).split_terminator('\0') {
        // "<mode> <type> <sha> <size>\t<path>"
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() < 4 || parts[1] != "blob" {
            continue;
        }
        let Some(size) = parts[3].parse::<u64>().ok() else {
            continue;
        };
        let Some(ext) = path.rsplit('.').next().filter(|e| *e != path) else {
            continue;
        };
        let Some(lang) = language_for_extension(&ext.to_ascii_lowercase()) else {
            continue;
        };
        *totals.entry(lang).or_insert(0) += size;
    }
    let mut totals: Vec<(String, u64)> = totals
        .into_iter()
        .map(|(lang, size)| (lang.to_string(), size))
        .collect();
    totals.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(totals)
}
