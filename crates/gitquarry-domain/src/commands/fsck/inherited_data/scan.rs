//! What of each repo the check looks at, read down to what a copy keeps
//! unchanged. No title, text or note leaves this module except inside
//! [`Repo::board`], which is only compared.

use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::audit::format_unix_secs;
use gitquarry_core::storage::remote::{Remote, TrashId};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, REPOS_PREFIX, get_json, list_all_keys, settings};
use gitquarry_wire::without_contents;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

const READS_AT_ONCE: usize = 8;

/// `gitquarry_tracker::storage::board`'s one object, written by the tracker
/// binary, which this crate can't depend on. Same for the `issues/` and
/// `milestones/` keys below.
pub(super) const BOARD_SUFFIX: &str = "board/board.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Kind {
    Release,
    Trash,
    Issue,
    IssueComment,
    IssueEvent,
    IssueQuestion,
    IssueTime,
    Milestone,
    Board,
}

impl Kind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Kind::Release => "draft release(s)",
            Kind::Trash => "release trash record(s)",
            Kind::Issue => "issue(s)",
            Kind::IssueComment => "issue comment(s), deleted ones included",
            Kind::IssueEvent => "issue event(s)",
            Kind::IssueQuestion => "issue question(s)",
            Kind::IssueTime => "issue time entry(ies), deleted ones included",
            Kind::Milestone => "milestone(s)",
            Kind::Board => "board",
        }
    }

    pub(super) fn is_tracker(self) -> bool {
        !matches!(self, Kind::Release | Kind::Trash)
    }
}

pub(super) struct Entry {
    pub kind: Kind,
    /// The same in a copy as in its source and, with the creation time in it,
    /// different for any two entries made apart: a number alone isn't, since
    /// every repo has an issue 1.
    pub id: String,
    /// `YYYY-MM-DDTHH:MM:SSZ`, which sorts by time.
    pub made_at: String,
    pub key: String,
    pub release: Option<Release>,
}

pub(super) struct Release {
    pub draft: bool,
    /// An external mirror's sync wrote it, not a person.
    pub from_mirror: bool,
    /// Last change of its fields, being a draft one of them. `None` if it is
    /// not known, never "not edited".
    pub edited_at: Option<String>,
}

pub(super) struct Repo {
    pub uid: Uid,
    pub name: String,
    pub made_at: Option<String>,
    pub source: Option<Uid>,
    pub entries: Vec<Entry>,
    pub board: Option<Value>,
}

impl Repo {
    pub(super) fn holds_data(&self) -> bool {
        !self.entries.is_empty() || self.board.is_some()
    }
}

/// Reads one repo. The second half lists what couldn't be read, which is left
/// out of the first.
///
/// # Errors
///
/// The repo's keys can't be listed.
pub(super) async fn repo(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, uid: Uid) -> Result<(Repo, Vec<String>)> {
    let prefix = format!("{REPOS_PREFIX}/{uid}/");
    let keys = list_all_keys(backend.as_ref(), &prefix).await?;
    let suffixes = || keys.iter().filter_map(|key| key.strip_prefix(&prefix));
    let mut unreadable = Vec::new();

    let config = match settings::find_repo_config(backend.as_ref(), uid.as_str(), cipher).await {
        Ok(found) => found.map(|(config, _etag)| config),
        Err(e) => {
            unreadable.push(format!("{prefix}.conf/config.json: {}", without_contents(&e)));
            None
        }
    };
    let (name, made_at, source) = match config {
        Some(config) => (
            config.full_name,
            config.created_at.map(format_unix_secs),
            config.forked_from,
        ),
        None => ("(no readable config.json)".to_string(), None, None),
    };

    let mut entries: Vec<Entry> = suffixes().filter_map(|suffix| trashed(suffix, &prefix)).collect();
    entries.extend(threads(suffixes(), &prefix));
    let mut reads = stream::iter(suffixes().filter_map(numbered))
        .map(|(kind, suffix)| {
            let key = format!("{prefix}{suffix}");
            async move {
                let read = get_json::<Value>(backend.as_ref(), &key, cipher).await;
                (kind, key, read)
            }
        })
        .buffered(READS_AT_ONCE);
    while let Some((kind, key, read)) = reads.next().await {
        match read {
            Ok((value, _etag)) => entries.extend(dated(kind, key, &value)),
            Err(e) => unreadable.push(format!("{key}: {}", without_contents(&e))),
        }
    }
    drop(reads);
    if suffixes().any(|suffix| suffix.starts_with("releases/")) {
        let remote = Remote::new(Arc::clone(backend), format!("{REPOS_PREFIX}/{uid}"), Arc::clone(cipher));
        releases(&remote, &prefix, &mut entries, &mut unreadable).await;
    }

    let mut board = None;
    if suffixes().any(|suffix| suffix == BOARD_SUFFIX) {
        let key = format!("{prefix}{BOARD_SUFFIX}");
        match get_json::<Value>(backend.as_ref(), &key, cipher).await {
            Ok((value, etag)) => board = etag.map(|_| value),
            Err(e) => unreadable.push(format!("{key}: {}", without_contents(&e))),
        }
    }

    let repo = Repo {
        uid,
        name,
        made_at,
        source,
        entries,
        board,
    };
    Ok((repo, unreadable))
}

/// `release-trash/<hex tag>-<unix secs>.json`: the key alone says when the
/// release was deleted.
fn trashed(suffix: &str, prefix: &str) -> Option<Entry> {
    let id: TrashId = suffix
        .strip_prefix("release-trash/")?
        .strip_suffix(".json")?
        .parse()
        .ok()?;
    let secs = id.as_str().rsplit_once('-')?.1.parse().ok()?;
    Some(Entry {
        kind: Kind::Trash,
        id: id.to_string(),
        made_at: format_unix_secs(secs),
        key: format!("{prefix}{suffix}"),
        release: None,
    })
}

/// Issue comments, events, questions and logged time, each once however many objects it has: s3db
/// keeps a deleted one under `.history/` and `.deleted/`, which a copy took
/// too.
fn threads<'a>(suffixes: impl Iterator<Item = &'a str>, prefix: &str) -> impl Iterator<Item = Entry> {
    let mut found: BTreeMap<(Kind, String), Entry> = BTreeMap::new();
    for (suffix, (kind, id, made_at)) in suffixes.filter_map(|suffix| Some((suffix, thread_entry(suffix)?))) {
        found.entry((kind, id.clone())).or_insert_with(|| Entry {
            kind,
            id,
            made_at,
            key: format!("{prefix}{suffix}"),
            release: None,
        });
    }
    found.into_values()
}

/// `issues/<n>/{comments,events}/[.history/|.deleted/]<unix nanos>-<random>`,
/// followed by `.json` or, for an archived one, by its version, and
/// `issue-questions/<n>-<unix nanos>-<random>.json`, and the same under `issue-time/`,
/// where deleted ones are archived too.
fn thread_entry(suffix: &str) -> Option<(Kind, String, String)> {
    if let Some(question) = suffix.strip_prefix("issue-questions/") {
        let (number, name) = question.strip_suffix(".json")?.split_once('-')?;
        return Some((Kind::IssueQuestion, format!("{number}/{name}"), made_at(name)?));
    }
    if let Some(time) = suffix.strip_prefix("issue-time/") {
        let archived = time
            .strip_prefix(".history/")
            .or_else(|| time.strip_prefix(".deleted/"));
        let name = archived.unwrap_or(time).split('/').next()?;
        let (number, name) = name.strip_suffix(".json").unwrap_or(name).split_once('-')?;
        return Some((Kind::IssueTime, format!("{number}/{name}"), made_at(name)?));
    }
    let mut parts = suffix.strip_prefix("issues/")?.split('/');
    let number = parts.next()?;
    let kind = match parts.next()? {
        "comments" => Kind::IssueComment,
        "events" => Kind::IssueEvent,
        _ => return None,
    };
    let mut name = parts.next()?;
    if name.starts_with('.') {
        name = parts.next()?;
    }
    let name = name.strip_suffix(".json").unwrap_or(name);
    Some((kind, format!("{number}/{name}"), made_at(name)?))
}

/// When the entry named `<unix nanos>-<random>` was made.
fn made_at(name: &str) -> Option<String> {
    let nanos: u128 = name.split_once('-')?.0.parse().ok()?;
    let secs = u64::try_from(nanos / 1_000_000_000).ok()?;
    Some(format_unix_secs(secs))
}

/// `issues/<n>.json` and `milestones/<n>.json`, not the counters beside them.
fn numbered(suffix: &str) -> Option<(Kind, &str)> {
    let (dir, name) = suffix.split_once('/')?;
    let kind = match dir {
        "issues" => Kind::Issue,
        "milestones" => Kind::Milestone,
        _ => return None,
    };
    name.strip_suffix(".json")?.parse::<u64>().ok()?;
    Some((kind, suffix))
}

/// `None` for an entry with no creation date (or gone since it was listed):
/// there is nothing to tell it from another repo's by.
fn dated(kind: Kind, key: String, value: &Value) -> Option<Entry> {
    let text = |field: &str| value.get(field).and_then(Value::as_str).unwrap_or_default();
    let made_at = text("created_at");
    if made_at.is_empty() {
        return None;
    }
    let number = value.get("number").and_then(Value::as_u64)?;
    Some(Entry {
        kind,
        id: format!("{number}/{made_at}/{}", text("author")),
        made_at: made_at.to_string(),
        key,
        release: None,
    })
}

/// Published ones too: a copy is entitled to those, but may have published a
/// draft it shouldn't have got.
async fn releases(remote: &Remote, prefix: &str, entries: &mut Vec<Entry>, unreadable: &mut Vec<String>) {
    let tags = match remote.list_release_tags().await {
        Ok(tags) => tags,
        Err(e) => {
            unreadable.push(format!("{prefix}releases/: {}", without_contents(&e)));
            return;
        }
    };
    let mut reads = stream::iter(tags)
        .map(|tag| async move {
            let read = remote.get_release(&tag).await;
            (tag, read)
        })
        .buffered(READS_AT_ONCE);
    while let Some((tag, read)) = reads.next().await {
        let key = format!("{prefix}releases/{tag}/meta.json");
        match read {
            Ok((meta, _etag)) if meta.created_at.is_empty() => {}
            Ok((meta, _etag)) => entries.push(Entry {
                kind: Kind::Release,
                id: format!("{tag}/{}/{}", meta.created_at, meta.created_by),
                made_at: meta.created_at,
                key,
                release: Some(Release {
                    draft: meta.is_draft,
                    from_mirror: meta.created_by.starts_with("mirror:"),
                    edited_at: meta.updated_at.map(format_unix_secs),
                }),
            }),
            Err(e) => unreadable.push(format!("{key}: {}", without_contents(&e))),
        }
    }
}
