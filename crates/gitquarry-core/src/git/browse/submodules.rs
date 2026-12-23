//! `.gitmodules` lookup, to link gitlink tree entries to their remote.

use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;

/// Far over any real `.gitmodules`; it is read whole for every folder page.
const MAX_GITMODULES_BYTES: u64 = 1024 * 1024;

/// `path -> url` entries from `.gitmodules` at `rev`, to link gitlink tree
/// entries to their submodule remote instead of treating them as blobs.
/// Returns an empty map if there is no such file at that rev, or it is over
/// 1 MiB: the links are only a hint, so the page goes on without them.
///
/// # Errors
///
/// [`super::NoSuchPath`] when `rev` names nothing, or git failing.
pub async fn read_gitmodules(git_dir: &Path, rev: &str) -> Result<HashMap<String, String>> {
    let entries = super::ls_tree(git_dir, rev, "").await?;
    let Some(entry) = entries.iter().find(|e| e.name == ".gitmodules" && e.kind == "blob") else {
        return Ok(HashMap::new());
    };
    let (bytes, cut_short) = super::read_blob_capped(git_dir, &entry.sha, MAX_GITMODULES_BYTES).await?;
    if cut_short {
        return Ok(HashMap::new());
    }
    Ok(parse_gitmodules(&String::from_utf8_lossy(&bytes)))
}

/// Minimal `.gitmodules` INI parser: only cares about `path` and `url` keys
/// inside `[submodule "..."]` sections, matched up when a new section starts
/// or the file ends.
fn parse_gitmodules(text: &str) -> HashMap<String, String> {
    let mut result = HashMap::new();
    let mut cur_path: Option<String> = None;
    let mut cur_url: Option<String> = None;
    let flush = |path: &mut Option<String>, url: &mut Option<String>, out: &mut HashMap<String, String>| {
        if let (Some(p), Some(u)) = (path.take(), url.take()) {
            out.insert(p, u);
        }
    };
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            flush(&mut cur_path, &mut cur_url, &mut result);
        } else if let Some(v) = line.strip_prefix("path")
            && let Some(v) = v.trim_start().strip_prefix('=')
        {
            cur_path = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("url")
            && let Some(v) = v.trim_start().strip_prefix('=')
        {
            cur_url = Some(v.trim().to_string());
        }
    }
    flush(&mut cur_path, &mut cur_url, &mut result);
    result
}
