//! What a repo creation leaves under `repos/<uid>/` when its process dies
//! before the repo exists.
//!
//! [`super::new_repo`] removes its own leftovers when a creation fails, but not
//! when the process is killed in the middle of a fork: the objects copied so
//! far stay there, with no `refs.json`, so no listing reaches them and nobody
//! is charged for them.
//!
//! From the bucket alone a dead copy looks like one another instance is still
//! making, and no backend tells an object's age. So the first [`sweep`] that
//! finds such a prefix only notes what it holds, and a later one deletes it if
//! nothing under it changed for [`MIN_QUIET_SECS`]: a copy under way keeps
//! adding objects, which starts the wait again.

use crate::backup::pager::KeyPages;
use crate::backup::replica_mark;
use crate::crypto::Cipher;
use crate::domain::repo::INHERITED_BY_A_COPY;
use crate::storage::remote::MANIFEST_SUFFIX;
use crate::storage::uid::Uid;
use crate::storage::{Backend, REPOS_PREFIX};
use anyhow::{Context, Result, bail};
use gitquarry_wire::without_contents;
use s3db::Entity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::Arc;
use tracing::warn;

/// How long a prefix must stay exactly as it was noted before it is taken for
/// dead.
pub const MIN_QUIET_SECS: u64 = 24 * 60 * 60;

const CONFIG_SUFFIX: &str = ".conf/config.json";

/// What a copy holds besides [`INHERITED_BY_A_COPY`].
const RELEASES: &str = "releases/";

/// The tracker's data and the release trash. Up to 0.7 copies took them from
/// their source, so a fork killed back then left some; but a repo that lost
/// both its `refs.json` and its config looks the same, and there they are
/// people's work.
const PEOPLES_DATA: [&str; 8] = [
    "release-trash/",
    "issues/",
    "issue-index/",
    "issue-links/",
    "issue-questions/",
    "issue-time/",
    "board/",
    "milestones/",
];

/// What a prefix held when a sweep noted it, and since when.
#[derive(Debug, Default, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/unfinished-creations", without_history)]
pub struct Sighting {
    #[serde(default)]
    #[entity(key)]
    pub uid: String,
    /// Hex sha256 of the keys and sizes found.
    #[serde(default)]
    pub contents: String,
    /// Unix seconds of the first sweep that found exactly [`Self::contents`].
    #[serde(default)]
    pub since: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Writes nothing, not even the note a later deletion needs.
    Report,
    /// Notes what it finds for the first time and deletes what was noted long
    /// enough ago.
    Apply,
}

/// The objects of a repo that doesn't exist.
#[derive(Debug)]
pub struct Leftover {
    pub uid: Uid,
    pub objects: usize,
    pub bytes: u64,
    pub state: State,
}

#[derive(Debug, PartialEq, Eq)]
pub enum State {
    /// Holds something no creation writes before the repo exists: its config,
    /// or what only a repo in use gets. It is a repo that lost its `refs.json`,
    /// so it is never deleted here.
    WasARepo,
    /// Holds issues, a board, milestones or release trash, which may be the
    /// only copy, so it is never deleted here.
    HoldsData,
    /// Never noted as it is now: the wait hasn't started.
    NotNoted,
    /// Noted, and to be deleted once `secs` more go by with no change.
    Waiting {
        secs: u64,
    },
    /// Unchanged for long enough; [`Action::Apply`] deletes it.
    Removable,
    Removed,
    /// It changed, or became a repo, just before it was going to be deleted.
    /// Nothing was.
    Changed,
    /// It couldn't be noted or wholly deleted, and why.
    Failed(String),
}

/// Finds every prefix under `repos/` that is no repo and, with
/// [`Action::Apply`], notes or deletes it unless it may hold someone's data
/// ([`State::WasARepo`], [`State::HoldsData`]). `now` is in Unix seconds.
///
/// Only a prefix named like a uid of ours is considered, so a bucket from
/// before `repos/<uid>/` has nothing to lose here.
///
/// # Errors
///
/// The bucket or the notes couldn't be read, or [`Action::Apply`] was asked of
/// a backup's replica, which holds on purpose what its source no longer has. A
/// prefix that fails on its own is a [`State::Failed`] and the rest go on.
pub async fn sweep(backend: &Arc<dyn Backend>, cipher: &Cipher, action: Action, now: u64) -> Result<Vec<Leftover>> {
    if action == Action::Apply && replica_mark::is_replica(backend.as_ref()).await? {
        bail!(
            "this bucket is a backup's replica ({} is there): what it holds may be the last copy, so nothing is \
             deleted from it",
            replica_mark::KEY
        );
    }
    let mut leftovers = Vec::new();
    let mut noted = HashSet::new();
    for prefix in without_manifest(backend).await? {
        let state = if prefix.was_a_repo {
            State::WasARepo
        } else if prefix.holds_data {
            State::HoldsData
        } else {
            match settle(backend, cipher, &prefix, action, now).await {
                Ok(state) => state,
                Err(e) => State::Failed(without_contents(&e)),
            }
        };
        if !matches!(state, State::WasARepo | State::HoldsData | State::Removed) {
            noted.insert(prefix.uid.as_str().to_string());
        }
        leftovers.push(Leftover {
            uid: prefix.uid,
            objects: prefix.keys.len(),
            bytes: prefix.bytes,
            state,
        });
    }
    if action == Action::Apply {
        forget_all_but(backend.as_ref(), &noted).await?;
    }
    Ok(leftovers)
}

/// The repos that lost their `refs.json` ([`State::WasARepo`]), which
/// [`crate::storage::remote::list_repo_paths`] can't see. Writes nothing.
///
/// # Errors
///
/// The bucket couldn't be listed.
pub async fn repos_without_manifest(backend: &Arc<dyn Backend>) -> Result<Vec<Uid>> {
    Ok(without_manifest(backend)
        .await?
        .into_iter()
        .filter(|prefix| prefix.was_a_repo)
        .map(|prefix| prefix.uid)
        .collect())
}

/// The objects under one `repos/<uid>/`.
struct Prefix {
    uid: Uid,
    /// `repos/<uid>/`.
    root: String,
    keys: Vec<String>,
    bytes: u64,
    contents: Sha256,
    has_manifest: bool,
    was_a_repo: bool,
    /// Any of [`PEOPLES_DATA`].
    holds_data: bool,
}

impl Prefix {
    fn new(uid: &str) -> Self {
        Prefix {
            uid: Uid::from(uid.to_string()),
            root: format!("{REPOS_PREFIX}/{uid}/"),
            keys: Vec::new(),
            bytes: 0,
            contents: Sha256::new(),
            has_manifest: false,
            was_a_repo: false,
            holds_data: false,
        }
    }

    /// Must be called in key order, which [`Self::contents`] depends on.
    fn add(&mut self, key: String, size: u64) {
        let tail = key.strip_prefix(&self.root).unwrap_or(&key);
        self.has_manifest |= tail == MANIFEST_SUFFIX;
        self.was_a_repo |= is_only_in_a_repo(tail);
        self.holds_data |= PEOPLES_DATA.iter().any(|sub| tail.starts_with(sub));
        self.bytes += size;
        self.contents.update(format!("{key}\0{size}\n"));
        self.keys.push(key);
    }

    fn contents(&self) -> String {
        let digest = self.contents.clone().finalize();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Whether nothing but a repo that exists, or existed, has an object at `tail`.
/// A `refs.json` or a config further down is the layout with names in the key,
/// or a publish mirror's. A store no copy is known to write counts as a repo's,
/// so one added later is kept until someone lists it.
fn is_only_in_a_repo(tail: &str) -> bool {
    tail == CONFIG_SUFFIX
        || tail.ends_with(&format!("/{CONFIG_SUFFIX}"))
        || tail.ends_with(&format!("/{MANIFEST_SUFFIX}"))
        || !INHERITED_BY_A_COPY
            .iter()
            .chain(&PEOPLES_DATA)
            .chain([&RELEASES])
            .any(|sub| tail.starts_with(sub))
}

/// The uid whose prefix `key` is under, `None` when it isn't of the shape
/// `Uid::new` makes.
fn uid_of(key: &str) -> Option<&str> {
    let (uid, _tail) = key.strip_prefix(REPOS_PREFIX)?.strip_prefix('/')?.split_once('/')?;
    let is_uid = uid.len() == 32 && uid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    is_uid.then_some(uid)
}

async fn without_manifest(backend: &Arc<dyn Backend>) -> Result<Vec<Prefix>> {
    let mut found = Vec::new();
    let mut current: Option<Prefix> = None;
    let mut pages = KeyPages::new(Arc::clone(backend), &format!("{REPOS_PREFIX}/"));
    while let Some((key, size)) = pages.next().await? {
        let Some(uid) = uid_of(&key) else {
            continue;
        };
        if current.as_ref().is_none_or(|prefix| prefix.uid.as_str() != uid) {
            found.extend(current.replace(Prefix::new(uid)).filter(|prefix| !prefix.has_manifest));
        }
        if let Some(prefix) = &mut current {
            prefix.add(key, size);
        }
    }
    found.extend(current.filter(|prefix| !prefix.has_manifest));
    Ok(found)
}

async fn settle(
    backend: &Arc<dyn Backend>,
    cipher: &Cipher,
    prefix: &Prefix,
    action: Action,
    now: u64,
) -> Result<State> {
    let uid = prefix.uid.as_str();
    let (noted, etag) = Sighting::COLLECTION
        .get::<Sighting>(backend.as_ref(), cipher, uid)
        .await
        .context("reading its note")?;
    let contents = prefix.contents();
    if let Some(noted) = noted.filter(|noted| noted.contents == contents) {
        // A clock behind the one that noted it counts as no time at all.
        let secs = MIN_QUIET_SECS.saturating_sub(now.saturating_sub(noted.since));
        return match (secs, action) {
            (0, Action::Report) => Ok(State::Removable),
            (0, Action::Apply) => remove(backend, prefix).await,
            _ => Ok(State::Waiting { secs }),
        };
    }
    if action == Action::Report {
        return Ok(State::NotNoted);
    }
    let sighting = Sighting {
        uid: uid.to_string(),
        contents,
        since: now,
    };
    // A `Conflict` is another sweep that noted it just now.
    let _ = Sighting::COLLECTION
        .put(backend.as_ref(), cipher, uid, &sighting, etag.as_deref())
        .await
        .context("noting it")?;
    Ok(State::Waiting { secs: MIN_QUIET_SECS })
}

/// Deletes the objects of `prefix` if they are still the ones there. Exactly
/// the keys that were noted: whatever lands meanwhile is left for another sweep.
async fn remove(backend: &Arc<dyn Backend>, prefix: &Prefix) -> Result<State> {
    // The scan of the whole bucket may be hours old by now.
    let mut now_there = Prefix::new(prefix.uid.as_str());
    let mut pages = KeyPages::new(Arc::clone(backend), &prefix.root);
    while let Some((key, size)) = pages.next().await? {
        now_there.add(key, size);
    }
    if now_there.contents() != prefix.contents() {
        return Ok(State::Changed);
    }
    // Asked by key as well, since a listing of several pages can miss an object
    // written behind its cursor.
    for suffix in [CONFIG_SUFFIX, MANIFEST_SUFFIX] {
        let (_body, etag) = backend.get(&format!("{}{suffix}", prefix.root)).await?;
        if etag.is_some() {
            return Ok(State::Changed);
        }
    }
    let outcome = backend
        .delete_many(&prefix.keys)
        .await
        .context("deleting its objects")?;
    if outcome.confirmed < outcome.attempted {
        bail!(
            "{} of its {} objects weren't deleted; the wait starts again for them",
            outcome.attempted - outcome.confirmed,
            outcome.attempted
        );
    }
    Ok(State::Removed)
}

/// Drops every note but those of the uids in `kept`. A failure is only logged:
/// a note counts for nothing but the contents it was made for.
async fn forget_all_but(backend: &dyn Backend, kept: &HashSet<String>) -> Result<()> {
    for uid in Sighting::COLLECTION.list_names(backend).await? {
        if kept.contains(&uid) {
            continue;
        }
        // Not `Collection::delete`, which would keep a tombstone and a copy of
        // a note nobody restores.
        if let Err(e) = backend.delete(&Sighting::COLLECTION.key(&uid)?).await {
            warn!(repo = %uid, error = %without_contents(&e), "couldn't drop the note of an unfinished repo creation");
        }
    }
    Ok(())
}
