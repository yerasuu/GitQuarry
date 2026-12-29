//! The dry run of `docs/publish-mirror-concept.md` §6: for the head of every
//! publishable ref, what would be published and what every gate says about
//! it. A snapshot mirror's gates are the run's own
//! ([`super::snapshot::snapshot_gates`]), over the same inputs. Reads the repo's local mirror and computes the public
//! ids in memory (see [`super::rewrite`]), so there is no scratch repository
//! to clean up and nothing that a crash halfway could leave behind. Of the
//! public remote it only lists the refs, to say what a run would refuse.

use super::audit::{self, GateReport, PublishedSet};
use super::epoch::published_epoch;
use super::filter::{Decision, ExcludedBy, Filter, REPO_FILTER_PATH, RepoFilterFile};
use super::log::{self, PublicHead, PublishLog};
use super::objects::{
    Commit, LocalRef, ObjectKind, ObjectReader, Oid, list_branches_and_tags, parse_tree, to_hex, topo_order_newest,
};
use super::rewrite::{EMPTY_TREE, Rewriter, entry_kind, join};
use super::snapshot::{Snapshot, add_blob_set_gate, add_excluded, base_for, plan_snapshot, snapshot_gates};
use super::{NEVER_PUBLISHED_REF_PREFIXES, PublishMirror, PublishMode};
use crate::git_remote;
use anyhow::{Context, Result};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::git::codeowners::segments_match;
use gitquarry_wire::without_contents;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Newest commits the preview rewrites and gates per ref, and the longest
/// path list it keeps. The preview runs inside the settings request, and
/// every commit costs several synchronous round trips to `git cat-file`, so
/// the cap keeps a deep history from outlasting the request; the path cap
/// keeps the page a size a browser lays out at once (a few hundred KB of
/// list items). Both are chosen for that, not measured; raising them is
/// safe, only slower or heavier.
pub const MAX_PREVIEW_COMMITS: usize = 5_000;
pub const MAX_PREVIEW_PATHS: usize = 2_000;

/// The whole preview of one mirror.
#[derive(Debug)]
pub struct Preview {
    pub host: GateReport,
    pub refs: Vec<RefPreview>,
    /// The mirror's epoch, which a publish would run under.
    pub epoch: u32,
    /// History mode: a publish would replace public refs this mirror
    /// published under an earlier epoch, with a force push.
    pub force_push: bool,
    /// History mode: the filter changed since this epoch was published, so
    /// a publish would refuse until an epoch bump is confirmed.
    pub epoch_bump_needed: bool,
    pub public_side: PublicSide,
}

/// What the preview learnt of the public remote, without which a run doesn't
/// push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicSide {
    /// The host gate refused the URL, so nothing was sent to it.
    NotAsked,
    /// The mirror has no push token.
    NoToken,
    /// The remote didn't list its refs; the reason carries none of the
    /// mirror's tokens.
    Unreachable(String),
    /// Listed: see [`RefPreview::foreign_head`], [`RefPreview::moved_tag`]
    /// and [`RefPreview::public_missing`].
    Listed,
}

impl Preview {
    /// Whether a publish run would be allowed to go ahead: every gate of
    /// every ref clean, at least one ref a run publishes, a token to push
    /// with, no public ref moved by somebody else and no published tag to
    /// move within the epoch.
    pub fn passed(&self) -> bool {
        self.host.passed()
            && !self.epoch_bump_needed
            && self.public_side == PublicSide::Listed
            && self.refs.iter().any(|r| !r.skipped)
            && self.refs.iter().all(|r| {
                r.error.is_none()
                    && r.foreign_head.is_none()
                    && r.moved_tag.is_none()
                    && !r.history_truncated
                    && r.gates.iter().all(GateReport::passed)
            })
    }
}

/// One publishable ref at its current head.
#[derive(Debug, Default)]
pub struct RefPreview {
    pub ref_name: String,
    pub private_head: String,
    /// A run doesn't publish this ref (a tag, in snapshot mode), so it has
    /// no gates and nothing else here but its names.
    pub skipped: bool,
    /// What a publish would leave on the public branch, by the mirror's
    /// mode: the snapshot commit, or the one already there when
    /// [`Self::unchanged`]. `None` when the filter leaves nothing, when
    /// the mode has no publisher to author the commit, or for a
    /// [`Self::skipped`] ref.
    pub public_head: Option<String>,
    /// A publish would push nothing: the public ref already holds what it
    /// would leave there.
    pub unchanged: bool,
    /// The file and gitlink paths of the public head tree, sorted, the first
    /// [`MAX_PREVIEW_PATHS`] of [`Self::published_paths_total`].
    pub published_paths: Vec<String>,
    pub published_paths_total: usize,
    /// Only the newest [`MAX_PREVIEW_COMMITS`] commits were rewritten, so
    /// every gate and count here speaks about that window and not the whole
    /// history. Never a pass: [`Preview::passed`] is false while it is set,
    /// because content older than the window was not looked at.
    pub history_truncated: bool,
    /// Entries excluded from the head tree, by the rule that excluded them.
    /// An excluded directory counts once: its children are never read.
    pub excluded: BTreeMap<ExcludedBy, usize>,
    /// Commits a publish would put on the public side: the rewritten history,
    /// or in snapshot mode the one snapshot commit, none when
    /// [`Self::unchanged`] or when the filter leaves nothing.
    pub published_commits: usize,
    /// History mode: commits that only touched excluded paths and so never
    /// appear. `None` for a snapshot, which publishes no history.
    pub collapsed_commits: Option<usize>,
    /// History mode: commits a publish would rewrite now, and commits an
    /// earlier publish of this epoch already rewrote.
    pub commits_to_rewrite: usize,
    pub commits_reused: usize,
    pub gates: Vec<GateReport>,
    /// Why this ref couldn't be previewed at all.
    pub error: Option<String>,
    /// The commit the public ref is at when this mirror didn't publish it:
    /// a run refuses to build on it or force over it.
    pub foreign_head: Option<String>,
    /// This mirror published the ref and the public remote no longer has it:
    /// a run publishes it again.
    pub public_missing: bool,
    /// History mode: where the public tag is when a publish would have to
    /// move it within the epoch, which a run refuses to do.
    pub moved_tag: Option<String>,
}

/// Runs every gate in dry-run against the repo's current refs.
///
/// # Errors
///
/// Fails when the local mirror can't be opened or read; a problem with one
/// ref is reported on that ref's [`RefPreview::error`] instead.
pub async fn preview(ctx: &AppContext, resolved: &ResolvedRepo, mirror: &PublishMirror) -> Result<Preview> {
    let host = audit::host_gate(&mirror.remote_url, &super::allowed_hosts(ctx).await?);
    // A mirror that was never saved has no id to key a log by, and nothing
    // published either.
    let log = if mirror.id.is_empty() {
        PublishLog::default()
    } else {
        log::get(ctx, &resolved.uid, &mirror.id).await?
    };
    // Listed first: what a snapshot run builds on depends on what the remote
    // holds.
    let (public_side, remote) = match list_public_side(mirror, &host).await {
        Ok(remote) => (PublicSide::Listed, Some(remote)),
        Err(side) => (side, None),
    };
    let epoch = mirror.filter_epoch;
    let (mut refs, force_push, epoch_bump_needed) = if mirror.mode == PublishMode::History {
        let history = super::history::preview::preview(ctx, resolved, mirror, &log).await?;
        (history.refs, history.force_push, history.epoch_bump_needed)
    } else {
        let local = ctx.open_mirror_read(resolved).await?;
        let (mirror, log, remote) = (mirror.clone(), log.clone(), remote.clone());
        // Thousands of synchronous pipe round trips, so off the async workers;
        // `local` moves in whole so the repo lock is held until it's done.
        let refs = tokio::task::spawn_blocking(move || {
            let refs = preview_refs(&local.path, &mirror, &log, remote.as_ref());
            drop(local);
            refs
        })
        .await
        .context("the preview task panicked")??;
        (refs, false, false)
    };
    if let Some(remote) = &remote {
        compare_public_side(mirror, remote, &mut refs, &log);
    }
    Ok(Preview {
        host,
        refs,
        epoch,
        force_push,
        epoch_bump_needed,
        public_side,
    })
}

/// The public remote's refs, or why they aren't known. A remote that can't
/// be asked is part of the answer, not a failed preview.
async fn list_public_side(mirror: &PublishMirror, host: &GateReport) -> Result<HashMap<String, String>, PublicSide> {
    if !host.passed() {
        return Err(PublicSide::NotAsked);
    }
    if mirror.token.is_empty() {
        return Err(PublicSide::NoToken);
    }
    git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose())
        .await
        .map_err(|e| {
            let secrets = [mirror.token.expose(), mirror.inbound_token.expose()];
            let message = git_remote::redact_secrets(&without_contents(&e), &secrets);
            PublicSide::Unreachable(log::stored_error(&message))
        })
}

/// Marks the refs the public remote holds somewhere a run wouldn't expect.
fn compare_public_side(
    mirror: &PublishMirror,
    remote: &HashMap<String, String>,
    refs: &mut [RefPreview],
    log: &PublishLog,
) {
    let same_epoch = published_epoch(log) == Some(mirror.filter_epoch);
    for r in refs.iter_mut().filter(|r| !r.skipped) {
        let Some(head) = remote.get(&r.ref_name) else {
            if log.heads.contains_key(&r.ref_name) {
                r.public_missing = true;
                r.unchanged = false;
            }
            continue;
        };
        // A history run also accepts a ref already at the value it would
        // push, whoever put it there; a snapshot run only what the log names.
        let ours = log
            .heads
            .get(&r.ref_name)
            .into_iter()
            .chain(log.pending.get(&r.ref_name))
            .any(|known| known.commit == *head)
            || (mirror.mode == PublishMode::History && r.public_head.as_ref() == Some(head));
        if !ours {
            r.foreign_head = Some(head.clone());
        } else if mirror.mode == PublishMode::History
            && same_epoch
            && r.ref_name.starts_with("refs/tags/")
            && r.public_head.as_ref().is_some_and(|public| public != head)
        {
            r.moved_tag = Some(head.clone());
        }
    }
}

/// The refs a mirror publishes: branches and tags matching its declared
/// patterns, nothing else.
pub(super) fn selected_refs(git_dir: &Path, mirror: &PublishMirror) -> Result<Vec<LocalRef>> {
    Ok(list_branches_and_tags(git_dir)?
        .into_iter()
        .filter(|r| is_published_ref(mirror, &r.name))
        .collect())
}

/// Whether `name` (a full ref name) is one `mirror` publishes.
pub(super) fn is_published_ref(mirror: &PublishMirror, name: &str) -> bool {
    if NEVER_PUBLISHED_REF_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    let (short, patterns) = match (name.strip_prefix("refs/heads/"), name.strip_prefix("refs/tags/")) {
        (Some(branch), _) => (branch, &mirror.publish_branches),
        (None, Some(tag)) => (tag, &mirror.publish_tags),
        (None, None) => return false,
    };
    patterns.iter().any(|p| segments_match(p, short))
}

pub(super) fn preview_refs(
    git_dir: &Path,
    mirror: &PublishMirror,
    log: &PublishLog,
    remote: Option<&HashMap<String, String>>,
) -> Result<Vec<RefPreview>> {
    let mut reader = ObjectReader::open(git_dir)?;
    let mut previews = Vec::new();
    // As in a snapshot run's build: the blob-set audit waits until every
    // branch has said what it excludes.
    let mut excluded = HashMap::new();
    let mut published = Vec::new();
    for LocalRef {
        name: ref_name,
        commit: head,
        ..
    } in selected_refs(git_dir, mirror)?
    {
        // A snapshot run publishes branches only, so it gates nothing else.
        if mirror.mode == PublishMode::Snapshot && !ref_name.starts_with("refs/heads/") {
            previews.push(RefPreview {
                private_head: head.map(|h| to_hex(&h)).unwrap_or_default(),
                ref_name,
                skipped: true,
                ..Default::default()
            });
            continue;
        }
        let preview = match head {
            Some(head) => preview_ref(
                &mut reader,
                git_dir,
                mirror,
                base(log, remote, &ref_name).as_ref(),
                &ref_name,
                head,
                &mut excluded,
            )
            .map(|(preview, set)| {
                published.extend(set.map(|set| (previews.len(), set)));
                preview
            })
            .unwrap_or_else(|e| RefPreview {
                ref_name: ref_name.clone(),
                private_head: to_hex(&head),
                error: Some(without_contents(&e)),
                ..Default::default()
            }),
            None => RefPreview {
                ref_name: ref_name.clone(),
                error: Some("doesn't point at a commit".to_string()),
                ..Default::default()
            },
        };
        previews.push(preview);
    }
    for (index, set) in published {
        add_blob_set_gate(&mut previews[index].gates, &set, &excluded);
    }
    Ok(previews)
}

/// One ref's preview. For a snapshot mirror also what its gates found
/// published, for the blob-set audit the caller still has to add, and its
/// excluded blobs go into `all_excluded`.
fn preview_ref(
    reader: &mut ObjectReader,
    git_dir: &Path,
    mirror: &PublishMirror,
    base: Option<&PublicHead>,
    ref_name: &str,
    head: Oid,
    all_excluded: &mut HashMap<Oid, String>,
) -> Result<(RefPreview, Option<PublishedSet>)> {
    let head_commit = super::objects::parse_commit(&reader.read_kind(&head, ObjectKind::Commit)?)?;
    let (repo_file, repo_file_error) = load_repo_filter(reader, head_commit.tree)?;
    let filter = Filter::new(&mirror.filter, repo_file.as_ref());
    let (commits, history_truncated) = topo_order_newest(git_dir, &head, MAX_PREVIEW_COMMITS)?;
    let mut rewriter = Rewriter::new(filter.clone(), mirror.identities.clone());
    if history_truncated {
        rewriter = rewriter.windowed();
    }
    for commit in commits {
        rewriter.rewrite_commit(reader, commit)?;
    }
    let full_head = rewriter.mapped(&head).flatten();
    let head_tree = full_head.and_then(|c| rewriter.public_tree_of(&c));
    // Gated even when unchanged, which a run is not: a run that finds the
    // branch gone from the remote publishes it anew.
    let (public_head, unchanged, set, gates) = match mirror.mode {
        PublishMode::Snapshot => {
            add_excluded(all_excluded, &rewriter);
            let (public_head, unchanged) = snapshot_head(mirror, base, ref_name, &head_commit, head_tree)?;
            let (set, gates) = snapshot_gates(
                reader,
                &rewriter,
                head_tree.filter(|tree| *tree != EMPTY_TREE),
                head,
                ref_name,
                repo_file_error,
                mirror,
            )?;
            (public_head, unchanged, Some(set), gates)
        }
        // Only reached for a history too long to preview whole, where the
        // window's ids are not the real public ones.
        PublishMode::History => {
            let set = audit::published_set(&rewriter, &filter);
            let gates = vec![
                audit::filter_gate(&set, repo_file_error),
                audit::blob_set_gate(&set, &rewriter),
                audit::license_gate(reader, &rewriter, head_tree, mirror.spdx.as_deref())?,
                audit::secret_gate(
                    reader,
                    &set,
                    rewriter.published.iter().map(|c| (c.private, c.message())),
                    &mirror.secret_allowlist,
                )?,
                audit::identity_gate(&rewriter, mirror.unmapped),
            ];
            (None, false, None, gates)
        }
    };
    let (published_commits, collapsed_commits) = match mirror.mode {
        // Not `public_head`: without a publisher there is none yet, and the
        // commit is still what a publish is for.
        PublishMode::Snapshot => {
            let new = !unchanged && head_tree.is_some_and(|t| t != EMPTY_TREE);
            (usize::from(new), None)
        }
        PublishMode::History => (rewriter.published.len(), Some(rewriter.collapsed)),
    };
    let mut excluded = BTreeMap::new();
    count_exclusions(reader, &filter, String::new(), head_commit.tree, false, &mut excluded)?;
    let mut paths = head_tree.map(|t| published_paths(&rewriter, t)).unwrap_or_default();
    let published_paths_total = paths.len();
    paths.truncate(MAX_PREVIEW_PATHS);
    let preview = RefPreview {
        ref_name: ref_name.to_string(),
        private_head: to_hex(&head),
        public_head: public_head.map(|c| to_hex(&c)),
        unchanged,
        published_paths: paths,
        published_paths_total,
        history_truncated,
        excluded,
        published_commits,
        collapsed_commits,
        gates,
        ..Default::default()
    };
    Ok((preview, set))
}

/// What a snapshot run would build on, by its own [`base_for`]. Without a
/// listing of the remote, or with a foreign head there, the last snapshot the
/// log recorded.
fn base(log: &PublishLog, remote: Option<&HashMap<String, String>>, ref_name: &str) -> Option<PublicHead> {
    let recorded = || log.heads.get(ref_name).cloned();
    let Some(remote) = remote else {
        return recorded();
    };
    let head = remote.get(ref_name)?;
    base_for(ref_name, Some(head), log).unwrap_or_else(|_| recorded())
}

/// The commit a snapshot publish would leave on the branch and whether it is
/// already there, from the same [`plan_snapshot`] the run uses.
fn snapshot_head(
    mirror: &PublishMirror,
    base: Option<&PublicHead>,
    ref_name: &str,
    head_commit: &Commit,
    head_tree: Option<Oid>,
) -> Result<(Option<Oid>, bool)> {
    let Some(tree) = head_tree.filter(|tree| *tree != EMPTY_TREE) else {
        return Ok((None, false));
    };
    let planned = plan_snapshot(mirror.publisher.as_ref(), ref_name, head_commit, tree, base)?;
    Ok(match planned.snapshot {
        Some(Snapshot::Unchanged { commit, .. }) => (Some(commit), true),
        Some(Snapshot::New { commit, .. }) => (Some(commit), false),
        None => (None, false),
    })
}

/// The in-repo half of the filter from `root`, or why it couldn't be used:
/// an unusable file is a filter-gate finding, never silently ignored.
pub(super) fn load_repo_filter(
    reader: &mut ObjectReader,
    root: Oid,
) -> Result<(Option<RepoFilterFile>, Option<String>)> {
    Ok(match read_repo_filter(reader, root)? {
        None => (None, None),
        Some(bytes) => match RepoFilterFile::parse(&bytes) {
            Ok(file) => (Some(file), None),
            Err(e) => (None, Some(without_contents(&e))),
        },
    })
}

/// `.gitquarry/publish.toml` in the source ref's head tree, if there is one.
fn read_repo_filter(reader: &mut ObjectReader, root: Oid) -> Result<Option<Vec<u8>>> {
    let mut tree = root;
    let mut parts = REPO_FILTER_PATH.split('/').peekable();
    while let Some(part) = parts.next() {
        let entries = parse_tree(&reader.read_kind(&tree, ObjectKind::Tree)?)?;
        let Some(entry) = entries.into_iter().find(|e| e.name == part.as_bytes()) else {
            return Ok(None);
        };
        match (parts.peek().is_some(), entry.is_tree()) {
            (true, true) => tree = entry.oid,
            (false, false) if !entry.is_gitlink() => {
                return Ok(Some(reader.read_kind(&entry.oid, ObjectKind::Blob)?));
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// The head tree walked with the filter only, to count what it excludes and
/// why. Separate from the rewrite because the rewrite's cache skips every
/// subtree it has already seen in an earlier commit.
pub(super) fn count_exclusions(
    reader: &mut ObjectReader,
    filter: &Filter,
    dir: String,
    tree: Oid,
    included: bool,
    counts: &mut BTreeMap<ExcludedBy, usize>,
) -> Result<()> {
    for entry in parse_tree(&reader.read_kind(&tree, ObjectKind::Tree)?)? {
        let path = join(&dir, &entry.name_lossy());
        match filter.decide(&path, entry_kind(&entry), included) {
            Decision::Exclude(by) => *counts.entry(by).or_default() += 1,
            Decision::Keep { included } if entry.is_tree() => {
                count_exclusions(reader, filter, path, entry.oid, included, counts)?;
            }
            Decision::Keep { .. } => {}
        }
    }
    Ok(())
}

pub(super) fn published_paths(rewriter: &Rewriter, root: Oid) -> Vec<String> {
    let mut paths = Vec::new();
    let mut stack = vec![(String::new(), root)];
    while let Some((dir, tree)) = stack.pop() {
        for entry in rewriter.public_trees.get(&tree).into_iter().flatten() {
            let path = join(&dir, &entry.name_lossy());
            if entry.is_tree() {
                stack.push((path, entry.oid));
            } else {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths
}
