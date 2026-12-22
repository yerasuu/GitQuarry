//! `.gitquarry/ISSUE_TEMPLATE/*.md` on the repo's default branch: the
//! choices the new-issue form offers and the prefill each one carries.

use gitquarry_core::app::ResolvedRepo;
use gitquarry_core::git;
use std::path::Path;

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

/// The templates of the default branch, at most [`MAX_TEMPLATES`]. Empty for
/// a repo with no default branch, no such directory or any git error: the
/// form simply stays as it was.
pub async fn load(resolved: &ResolvedRepo, mirror_path: &Path) -> Vec<IssueTemplate> {
    let Some(head) = super::super::default_branch_head(resolved).await else {
        return Vec::new();
    };
    let Ok(entries) = git::browse::ls_tree_sized(mirror_path, &head, DIR).await else {
        return Vec::new();
    };
    let mut templates = Vec::new();
    for entry in entries {
        if templates.len() == MAX_TEMPLATES {
            break;
        }
        // 120000 is a symlink, which `cat-file` would read through to its target's text.
        let regular = entry.kind == "blob" && matches!(entry.mode.as_str(), "100644" | "100755");
        let Some(id) = entry.name.strip_suffix(".md").filter(|id| valid_id(id)) else {
            continue;
        };
        if !regular || entry.size.is_none_or(|size| size > MAX_FILE_BYTES) {
            continue;
        }
        let path = format!("{DIR}/{}", entry.name);
        let Ok(bytes) = git::browse::read_blob(mirror_path, &head, &path).await else {
            continue;
        };
        templates.push(parse(id, &String::from_utf8_lossy(&bytes)));
    }
    templates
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
