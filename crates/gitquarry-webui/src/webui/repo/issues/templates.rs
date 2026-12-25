//! `.gitquarry/ISSUE_TEMPLATE/*.md` on the repo's default branch: the
//! choices the new-issue form offers and the prefill each one carries, plus
//! the root-level `ISSUE_TEMPLATE.md`.

use anyhow::{Context, Result};
use gitquarry_core::app::ResolvedRepo;
use gitquarry_core::git;
use gitquarry_core::git::browse::TreeEntry;
use gitquarry_core::storage::uid::Uid;
use gitquarry_wire::without_contents;
use lru::LruCache;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use tokio::sync::OnceCell;

const LEGACY: &str = "ISSUE_TEMPLATE.md";
const DIR: &str = ".gitquarry/ISSUE_TEMPLATE";
const MAX_TEMPLATES: usize = 20;
const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_ID_LEN: usize = 64;
const MAX_NAME_CHARS: usize = 80;
const MAX_ABOUT_CHARS: usize = 200;
const MAX_TITLE_CHARS: usize = 120;

/// One listed template. `id` is the file's stem and is the only handle the
/// `?template=` query can name; it is never turned into a path.
pub struct IssueTemplate {
    pub id: String,
    pub name: String,
    pub about: Option<String>,
    pub title: Option<String>,
    pub body: String,
}

/// What the new-issue form needs to know about templates.
#[derive(Default)]
pub struct NewIssueTemplates<'a> {
    /// Root-level `ISSUE_TEMPLATE.md`, used when no listed template is chosen.
    pub legacy: Option<&'a str>,
    pub list: &'a [IssueTemplate],
    pub selected: Option<&'a IssueTemplate>,
}

/// Whether `id` is shaped like something [`load`] could have listed. Only a
/// cheap edge check: the id still has to match a listed file.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Every template of one commit.
#[derive(Default)]
pub struct RepoTemplates {
    /// See [`NewIssueTemplates::legacy`].
    pub legacy: Option<String>,
    /// At most [`MAX_TEMPLATES`].
    pub list: Vec<IssueTemplate>,
}

/// Commits whose templates stay in memory. At most about 1.3 MiB each
/// ([`MAX_TEMPLATES`] files and the root one, of [`MAX_FILE_BYTES`]).
const CACHED_COMMITS: NonZeroUsize = NonZeroUsize::new(64).unwrap();

/// By repo and commit. The form is open to anonymous visitors of a public
/// repo and reading the templates starts a git process per file. A commit's
/// files never change, so an entry can't go stale, and a push is read under
/// its new commit. The uid keeps repos sharing a commit (a fork) apart.
type Cache = LruCache<(Uid, String), Arc<OnceCell<Arc<RepoTemplates>>>>;

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(LruCache::new(CACHED_COMMITS)));

/// The templates of the default branch. Empty for a repo with no default
/// branch, none of the files or any git error: the form simply stays as it
/// was. A git error isn't remembered.
///
/// The caller must have checked that the requester may read the repo: the
/// answer can come from memory, filled by someone else's request.
pub async fn load(resolved: &ResolvedRepo, mirror_path: &Path) -> Arc<RepoTemplates> {
    let Some(commit) = default_branch_commit(resolved).await else {
        return Arc::default();
    };
    let slot = {
        let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(cache.get_or_insert_mut((resolved.uid.clone(), commit.clone()), Arc::default))
    };
    match slot
        .get_or_try_init(|| async { read(mirror_path, &commit).await.map(Arc::new) })
        .await
    {
        Ok(templates) => Arc::clone(templates),
        Err(error) => {
            tracing::warn!(target: "gitquarry_webui::issues", repo = %resolved.uid, error = %without_contents(&error), "couldn't read the issue templates");
            Arc::default()
        }
    }
}

/// `None` for a repo with no default branch yet or an unreadable manifest.
async fn default_branch_commit(resolved: &ResolvedRepo) -> Option<String> {
    let (mut manifest, _etag) = resolved.remote.get_manifest().await.ok()?;
    manifest.refs.remove(&manifest.head?)
}

async fn read(mirror_path: &Path, commit: &str) -> Result<RepoTemplates> {
    let legacy = match git::browse::entry_at(mirror_path, commit, LEGACY).await? {
        Some(entry) if readable(&entry) => Some(read_text(mirror_path, commit, LEGACY).await?),
        _ => None,
    };
    let has_dir = git::browse::entry_at(mirror_path, commit, DIR)
        .await?
        .is_some_and(|entry| entry.kind == "tree");
    let mut list = Vec::new();
    if has_dir {
        for entry in git::browse::ls_tree_sized(mirror_path, commit, DIR).await? {
            if list.len() == MAX_TEMPLATES {
                break;
            }
            let Some(id) = entry.name.strip_suffix(".md").filter(|id| valid_id(id)) else {
                continue;
            };
            if readable(&entry) {
                let text = read_text(mirror_path, commit, &format!("{DIR}/{}", entry.name)).await?;
                list.push(parse(id, &text));
            }
        }
    }
    Ok(RepoTemplates { legacy, list })
}

fn readable(entry: &TreeEntry) -> bool {
    // 120000 is a symlink, which `cat-file` would read through to its target's text.
    let regular = entry.kind == "blob" && matches!(entry.mode.as_str(), "100644" | "100755");
    regular && entry.size.is_some_and(|size| size <= MAX_FILE_BYTES)
}

async fn read_text(mirror_path: &Path, commit: &str, path: &str) -> Result<String> {
    let bytes = git::browse::read_blob(mirror_path, commit, path)
        .await
        .with_context(|| format!("reading {path}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Front matter is a leading `---` line, `key: value` lines and a closing
/// `---` line. Only `name`, `about` and `title` are read, everything else is
/// skipped, and a file whose front matter never closes is all body.
fn parse(id: &str, text: &str) -> IssueTemplate {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (mut name, mut about, mut title) = (None, None, None);
    let mut body = text;
    if let Some(rest) = strip_line(text, "---")
        && let Some((front, after)) = split_front_matter(rest)
    {
        for line in front.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let slot = match key.trim() {
                "name" => (&mut name, MAX_NAME_CHARS),
                "about" => (&mut about, MAX_ABOUT_CHARS),
                "title" => (&mut title, MAX_TITLE_CHARS),
                _ => continue,
            };
            let value = unquote(value.trim());
            if !value.is_empty() {
                *slot.0 = Some(value.chars().take(slot.1).collect::<String>());
            }
        }
        body = after;
    }
    IssueTemplate {
        id: id.to_string(),
        name: name.unwrap_or_else(|| id.to_string()),
        about,
        title,
        body: body.trim_start_matches(['\r', '\n']).to_string(),
    }
}

fn strip_line<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(marker)?;
    rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))
}

/// `(front matter, what follows the closing marker)`.
fn split_front_matter(rest: &str) -> Option<(&str, &str)> {
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value.strip_prefix(quote).and_then(|v| v.strip_suffix(quote)) {
            return inner;
        }
    }
    value
}
