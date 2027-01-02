//! Read-only repo inventory: which repos a bulk operation (archive, delete,
//! move, usage report) would touch, decided from each repo's own
//! `RepoConfig` and never from an index, so a stale hint can't hide or add a
//! repo. Nothing here writes; the batch engine that acts on the rows owns
//! the CAS on [`RepoRow::config_etag`].

use crate::app::AppContext;
use crate::auth::access;
use crate::storage::entities::{OwnerRef, RepoConfig, Visibility};
use crate::storage::remote;
use crate::storage::uid::Uid;
use anyhow::{Context, Result};
use futures::{StreamExt, stream};
use std::collections::HashMap;

/// Config reads in flight at once: enough to hide S3 latency over thousands
/// of repos without bursting the backend.
const CONCURRENCY: usize = 16;

/// Filters of a repo selection; every `None`/empty field matches anything,
/// and the fields combine with AND.
#[derive(Debug, Default, Clone)]
pub struct Selector {
    /// First path segment of `full_name`, exact match.
    pub namespace: Option<String>,
    pub owner: Option<OwnerRef>,
    /// Only repos that nobody has for their namespace: with no owner on record, or
    /// whose owner isn't the account or a group with a name in it now, as it was
    /// deleted. What `gitquarry repo move` onto the same name settles.
    pub ownerless: bool,
    pub visibility: Option<Visibility>,
    pub archived: Option<bool>,
    /// `Some(true)` only soft-deleted repos, `Some(false)` only live ones.
    pub deleted: Option<bool>,
    /// Unix seconds; matches repos whose last activity (last push, else
    /// creation) is older, plus repos with neither stamp, which have no
    /// recorded activity at all.
    pub inactive_since: Option<u64>,
    /// Lower bound on pack plus LFS bytes, as the best-effort counters in
    /// `RepoConfig` report them.
    pub min_bytes: Option<u64>,
    /// Matched against `full_name` with `*` (any run, `/` included) and `?`
    /// (one char); nothing else is special.
    pub name_glob: Option<String>,
    /// When non-empty, only these uids are read; an unknown uid is skipped.
    pub uids: Vec<Uid>,
}

/// What a bulk operation needs to know about one selected repo.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoRow {
    pub uid: Uid,
    pub full_name: String,
    pub owner: Option<OwnerRef>,
    pub visibility: Visibility,
    pub archived: bool,
    pub deleted_at: Option<u64>,
    pub last_push: Option<u64>,
    pub created_at: Option<u64>,
    pub pack_bytes: u64,
    pub lfs_bytes: u64,
    /// Etag the row was read at; the precondition for any later write.
    pub config_etag: String,
}

impl RepoRow {
    pub fn total_bytes(&self) -> u64 {
        self.pack_bytes.saturating_add(self.lfs_bytes)
    }

    /// The owner its config names. An empty uid is no owner: [`Uid::is_empty`].
    pub fn recorded_owner(&self) -> Option<&OwnerRef> {
        let owner = self.owner.as_ref();
        owner.filter(|(OwnerRef::User(uid) | OwnerRef::Group(uid))| !uid.is_empty())
    }
}

/// Repos matching `selector`, ordered by uid so two runs over the same
/// bucket yield the same list (and the same plan digest).
///
/// # Errors
///
/// Listing the catalog or reading any candidate's config failed, or, for
/// [`Selector::ownerless`], whoever has its namespace; a partial inventory would
/// make a bulk plan silently incomplete, so it is not returned.
pub async fn select(ctx: &AppContext, selector: &Selector) -> Result<Vec<RepoRow>> {
    let backend = ctx.backend();
    let mut uids = if selector.uids.is_empty() {
        remote::list_repo_paths(backend.as_ref()).await?
    } else {
        selector.uids.clone()
    };
    uids.sort();
    uids.dedup();

    let mut rows: Vec<RepoRow> = Vec::new();
    let mut reads = stream::iter(uids.into_iter().map(|uid| {
        let backend = backend.clone();
        async move {
            let read = crate::storage::settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await;
            (uid, read)
        }
    }))
    .buffer_unordered(CONCURRENCY);
    while let Some((uid, read)) = reads.next().await {
        let found = read.with_context(|| format!("reading the config of repo {uid}"))?;
        // A manifest with no config behind it is a half-created repo, or one
        // whose config was lost (`gitquarry fsck` reports it): there
        // is nothing to select it by and no etag to write against.
        let Some((config, config_etag)) = found else { continue };
        if matches(selector, &config) {
            rows.push(row(uid, config, config_etag));
        }
    }
    if selector.ownerless {
        rows = without_owner(ctx, rows).await?;
    }
    rows.sort_by(|a, b| a.uid.cmp(&b.uid));
    Ok(rows)
}

async fn without_owner(ctx: &AppContext, rows: Vec<RepoRow>) -> Result<Vec<RepoRow>> {
    let mut holders: HashMap<String, Vec<OwnerRef>> = HashMap::new();
    let mut left = Vec::new();
    for row in rows {
        if let Some(owner) = row.recorded_owner() {
            let name = &row.full_name;
            let namespace = name.rsplit_once('/').map_or(name.as_str(), |(namespace, _)| namespace);
            if !holders.contains_key(namespace) {
                let found = holders_of(ctx, namespace)
                    .await
                    .with_context(|| format!("reading who has the namespace {namespace}"))?;
                holders.insert(namespace.to_string(), found);
            }
            if holders[namespace].contains(owner) {
                continue;
            }
        }
        left.push(row);
    }
    Ok(left)
}

/// The account called `namespace`, and the group and those it is inside: whose repos
/// are theirs there, as [`access::groups_over`] and [`access::owns_by_name`] tell.
async fn holders_of(ctx: &AppContext, namespace: &str) -> Result<Vec<OwnerRef>> {
    let backend = ctx.backend();
    let (user, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, namespace).await?;
    let groups = access::ancestor_group_chain(backend.as_ref(), &ctx.cipher, namespace).await?;
    let groups = groups.into_iter().map(|group| OwnerRef::Group(group.uid));
    Ok(user
        .map(|user| OwnerRef::User(user.uid))
        .into_iter()
        .chain(groups)
        .collect())
}

fn row(uid: Uid, config: RepoConfig, config_etag: String) -> RepoRow {
    RepoRow {
        uid,
        full_name: config.full_name,
        owner: config.owner,
        visibility: config.visibility,
        archived: config.archived,
        deleted_at: config.deleted_at,
        last_push: config.last_push,
        created_at: config.created_at,
        pack_bytes: config.pack_bytes,
        lfs_bytes: config.lfs_bytes,
        config_etag,
    }
}

fn matches(s: &Selector, c: &RepoConfig) -> bool {
    if let Some(ns) = &s.namespace
        && c.full_name.split_once('/').map(|(head, _)| head) != Some(ns.as_str())
    {
        return false;
    }
    if s.owner.as_ref().is_some_and(|o| c.owner.as_ref() != Some(o)) {
        return false;
    }
    if s.visibility.is_some_and(|v| c.visibility != v) {
        return false;
    }
    if s.archived.is_some_and(|a| c.archived != a) {
        return false;
    }
    if s.deleted.is_some_and(|d| c.deleted_at.is_some() != d) {
        return false;
    }
    if let Some(cutoff) = s.inactive_since
        && c.last_push.or(c.created_at).is_some_and(|at| at >= cutoff)
    {
        return false;
    }
    if s.min_bytes
        .is_some_and(|min| c.pack_bytes.saturating_add(c.lfs_bytes) < min)
    {
        return false;
    }
    s.name_glob.as_deref().is_none_or(|g| glob_match(g, &c.full_name))
}

/// Backtracking-free `*`/`?` matcher: on a mismatch it resumes after the
/// last `*`, which is enough for a glob with only those two wildcards.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p += 1;
                continue;
            }
            Some(&c) if c == '?' || c == text[t] => {
                p += 1;
                t += 1;
                continue;
            }
            _ => {}
        }
        if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}
