//! What differs between a diverged ref and its counterpart on the mirror's
//! remote (`docs/external-mirror-concept.md` §10, #295): the merge base, the
//! commits each side has that the other lacks, the files each side changed
//! since the base, one file's diff on request, and for a tag what each side's
//! tag is. Read-only on both sides; the web UI's "view difference" and the
//! CLI (#297) call it, and the forced sync (#296) previews with it.
//!
//! # Where the remote ref goes
//!
//! A [`Workspace`] fetches the remote ref to
//! `refs/gitquarry-mirror/<mirror id>/<ref>` ([`private_ref`]) in a bare repo
//! of its own, in a temporary directory, which borrows the served mirror's
//! objects through `objects/info/alternates`. Not into the served mirror
//! itself, because a ref there would be:
//!
//! - advertised by `upload-pack` to every clone and fetch of the repo, since
//!   the server sets no `uploadpack.hideRefs`;
//! - listed as a ref by anything that walks `refs/` in the mirror;
//! - deleted again by the next `mirror::sync_bare_repo_from_s3`, which makes
//!   the mirror's refs equal the manifest, so its lifetime would depend on
//!   when somebody next pushes.
//!
//! The workspace is none of those: nothing serves it, the manifest is never
//! written from it, the sync pushes from the served mirror only, and
//! `gitquarry-domain`'s repack builds its own throwaway mirror from the
//! bucket (its `refs/gitquarry-keep/` refs live there), so the fetched
//! objects never reach a pack in the bucket and keep nothing alive in one.
//!
//! # Retention
//!
//! The private ref and every object the fetch brought live exactly as long as
//! the [`Workspace`]: dropping it deletes the directory. A view, a file diff
//! or a CLI run each open one, use it and drop it; nothing is kept between
//! two requests, so the next request fetches again, which costs only what the
//! served mirror still lacks. The served mirror's lock is held shared for the
//! workspace's whole life, so its objects can't be evicted or rewritten under
//! the alternates link, while reads of the repo carry on.
//!
//! # Limits
//!
//! [`DiffLimits`] bounds the fetch (bytes on disk and time), the commits per
//! page, the files per side and one file's diff. The fetch runs through
//! `git_remote::fetch_untrusted`: no hooks, no tags beyond the one asked
//! for, no submodules, every object fsck'd, no user or system config, only
//! the transport the mirror's URL names, the token in the environment and no
//! credential prompt.

mod git;

pub(crate) use git::init_workspace;
pub use git::{ChangeKind, ChangedFile, CommitSummary, TagKind};

use crate::access::ExternalMirror;
use crate::git_remote::{self, Fetched, redact_secrets};
use crate::validate;
use anyhow::{Context, Result};
use git::{COMMIT_FORMAT, parse_commits, parse_name_status, parse_tag, run_capped, run_text};
use gitquarry_core::app::{AppContext, Mirror, ResolvedRepo};
use gitquarry_wire::without_contents;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use tracing::debug;

/// Prefix of the refs a [`Workspace`] fetches into. Exists only inside one.
pub const PRIVATE_REF_PREFIX: &str = "refs/gitquarry-mirror/";

/// Where `ref_name` of mirror `mirror_id` is fetched inside a [`Workspace`].
pub fn private_ref(mirror_id: &str, ref_name: &MirrorRefName) -> String {
    format!("{PRIVATE_REF_PREFIX}{mirror_id}/{}", ref_name.as_str())
}

/// Bounds on one [`Workspace`]. The defaults suit an interactive request;
/// the CLI may pass its own.
#[derive(Debug, Clone)]
pub struct DiffLimits {
    /// Bytes the fetch may write to the workspace. Past it git is killed and
    /// the view refused with [`DivergenceRefused::FetchTooLarge`].
    pub max_fetch_bytes: u64,
    /// Time the fetch may take, the `ls-remote` before it included.
    pub fetch_timeout: Duration,
    /// Commits listed per side and page.
    pub commits_per_page: usize,
    /// Changed files listed per side.
    pub max_files: usize,
    /// Bytes of one file's patch shown; the rest is cut and said so.
    pub max_file_diff_bytes: u64,
    /// A file larger than this on either side gets no patch at all.
    pub max_blob_bytes: u64,
}

impl Default for DiffLimits {
    fn default() -> Self {
        Self {
            max_fetch_bytes: 256 << 20,
            fetch_timeout: Duration::from_secs(120),
            commits_per_page: 50,
            max_files: 300,
            max_file_diff_bytes: 512 << 10,
            max_blob_bytes: 5 << 20,
        }
    }
}

/// A full branch or tag name, checked by
/// [`validate::validate_mirror_ref_name`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRefName(String);

impl MirrorRefName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for MirrorRefName {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> Result<Self> {
        validate::validate_mirror_ref_name(name)?;
        Ok(Self(name.to_string()))
    }
}

/// A path inside a tree, checked by [`validate::validate_diff_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffPath(String);

impl DiffPath {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for DiffPath {
    type Err = anyhow::Error;

    fn from_str(path: &str) -> Result<Self> {
        validate::validate_diff_path(path)?;
        Ok(Self(path.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// This repo, as its manifest holds the ref.
    Local,
    /// The mirror's remote.
    Remote,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Local => "local",
            Side::Remote => "remote",
        }
    }
}

impl FromStr for Side {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "local" => Ok(Side::Local),
            "remote" => Ok(Side::Remote),
            _ => anyhow::bail!("invalid side: {s:?}"),
        }
    }
}

/// Why no workspace was opened. Typed, so a caller can word it for its user;
/// every other failure is an `anyhow` error with the mirror's token taken
/// out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DivergenceRefused {
    /// The ref is outside the mirror's `branch_patterns`/`tag_patterns`.
    OutOfScope,
    /// This repo has no such ref.
    MissingLocal,
    /// The remote has no such ref.
    MissingRemote,
    /// The side moved away from the sha the caller pinned (or, for the
    /// remote, between its `ls-remote` and its fetch).
    Moved(Side),
    /// The fetch wrote more than [`DiffLimits::max_fetch_bytes`].
    FetchTooLarge,
    /// The fetch took longer than [`DiffLimits::fetch_timeout`].
    FetchTimedOut,
}

impl fmt::Display for DivergenceRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfScope => f.write_str("the ref is outside what this mirror syncs"),
            Self::MissingLocal => f.write_str("this repo has no such ref"),
            Self::MissingRemote => f.write_str("the remote has no such ref"),
            Self::Moved(side) => write!(f, "the {} side moved since it was shown", side.as_str()),
            Self::FetchTooLarge => f.write_str("the remote ref needs more data than the fetch limit allows"),
            Self::FetchTimedOut => f.write_str("fetching the remote ref took longer than allowed"),
        }
    }
}

impl std::error::Error for DivergenceRefused {}

/// The shas a caller already showed, so that a follow-up (the next page, one
/// file's diff, #296's forced sync) refuses instead of describing other
/// commits than the ones the user looked at.
#[derive(Debug, Clone, Copy)]
pub struct Pins<'a> {
    pub local: &'a str,
    pub remote: &'a str,
}

/// What a tag object says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagInfo {
    pub kind: TagKind,
    /// The object the tag names, and its type (`commit`, `tree`, `blob`,
    /// `tag`); for a lightweight tag the ref's own target.
    pub target: String,
    pub target_type: String,
    /// The message and any signature block, as the tag carries it: untrusted
    /// text, to be escaped wherever it is shown. Empty for a lightweight tag.
    pub message: String,
    pub message_truncated: bool,
}

/// One side of the ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefSide {
    pub sha: String,
    /// `Some` for a ref under `refs/tags/`.
    pub tag: Option<TagInfo>,
    /// The commit the ref leads to once tags are peeled, `None` when it
    /// leads to a tree or a blob.
    pub commit: Option<String>,
}

/// One page of a side's own commits, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPage {
    pub commits: Vec<CommitSummary>,
    pub offset: usize,
    /// Every commit of the side, not only this page.
    pub total: u64,
}

impl CommitPage {
    pub fn has_more(&self) -> bool {
        !self.commits.is_empty() && ((self.offset + self.commits.len()) as u64) < self.total
    }
}

/// The paths a side changed since the merge base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSummary {
    pub files: Vec<ChangedFile>,
    /// More changed than [`DiffLimits::max_files`].
    pub truncated: bool,
}

/// Merge base, commits and files, for two sides that both lead to commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    /// `None` for two unrelated histories; files are then counted from the
    /// empty tree.
    pub merge_base: Option<String>,
    pub local_commits: CommitPage,
    pub remote_commits: CommitPage,
    pub local_files: FileSummary,
    pub remote_files: FileSummary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence {
    pub ref_name: String,
    pub local: RefSide,
    pub remote: RefSide,
    /// `None` when either side leads to a tree or a blob, which no merge
    /// base or commit list can describe; the two [`RefSide`]s still do.
    pub comparison: Option<Comparison>,
}

/// Where each side's commit list starts.
#[derive(Debug, Clone, Copy, Default)]
pub struct Offsets {
    pub local: usize,
    pub remote: usize,
}

/// One file's change on one side since the merge base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDiff {
    /// The patch, lossily UTF-8; `truncated` when it was cut at
    /// [`DiffLimits::max_file_diff_bytes`].
    Text {
        patch: String,
        truncated: bool,
    },
    Binary,
    /// Larger than [`DiffLimits::max_blob_bytes`] on either side.
    TooLarge {
        bytes: u64,
    },
    /// The side didn't change that path as a single file.
    Unchanged,
}

/// Longest tag message read; signatures are a few KiB at most.
const MAX_TAG_MESSAGE: u64 = 16 << 10;
/// Upper bound on what `git log` prints per commit with the truncating
/// placeholders of [`git::COMMIT_FORMAT`]: an id, a 100-column name, a time and
/// a 200-column subject, each column up to four UTF-8 bytes.
const MAX_COMMIT_RECORD: u64 = 64 + 100 * 4 + 24 + 200 * 4;
/// Room per changed path in a `--name-status` listing.
const MAX_NAME_STATUS_ENTRY: u64 = 4096 + 8;

/// A private fetch of one remote ref next to the served mirror, for as long
/// as this value lives; see the module documentation.
pub struct Workspace {
    _mirror: Mirror,
    _scratch: tempfile::TempDir,
    dir: PathBuf,
    ref_name: MirrorRefName,
    private_ref: String,
    local: String,
    remote: String,
    limits: DiffLimits,
}

impl Workspace {
    /// Fetches `ref_name` from `mirror`'s remote into a new workspace.
    ///
    /// Checks first that the ref is one the mirror syncs, that the mirror's
    /// host is still allowed, and that both sides have the ref; with `pins`,
    /// that neither side moved from them.
    ///
    /// # Errors
    ///
    /// [`DivergenceRefused`] for the cases it names; anything else (a forge
    /// that refuses the token, a git failure) as an error whose text never
    /// carries the mirror's token or a credentialed URL.
    pub async fn open(
        ctx: &AppContext,
        resolved: &ResolvedRepo,
        mirror: &ExternalMirror,
        ref_name: &MirrorRefName,
        pins: Option<Pins<'_>>,
        limits: DiffLimits,
    ) -> Result<Workspace> {
        Self::open_unredacted(ctx, resolved, mirror, ref_name, pins, limits)
            .await
            .map_err(|e| match e.downcast_ref::<DivergenceRefused>() {
                Some(_) => e,
                None => anyhow::anyhow!(redact_secrets(&without_contents(&e), &[mirror.token.expose()])),
            })
    }

    async fn open_unredacted(
        ctx: &AppContext,
        resolved: &ResolvedRepo,
        mirror: &ExternalMirror,
        ref_name: &MirrorRefName,
        pins: Option<Pins<'_>>,
        limits: DiffLimits,
    ) -> Result<Workspace> {
        validate::validate_mirror_id(&mirror.id)?;
        if !crate::deletion::in_scope(mirror, ref_name.as_str()) {
            return Err(DivergenceRefused::OutOfScope.into());
        }
        let (settings, _etag) =
            gitquarry_core::storage::settings::get_settings(ctx.latest_backend().as_ref(), &ctx.cipher).await?;
        validate::check_host_allowed(&mirror.remote_url, &validate::effective_allowed_hosts(&settings))?;
        debug!(repo = %resolved.uid, mirror = %mirror.id, ref_name = ref_name.as_str(), "divergence fetch");

        // Before the repo's lock, like the sync's own `ls-remote`: a slow
        // forge must not hold every push of the repo behind it.
        let started = tokio::time::Instant::now();
        let remote_refs = tokio::time::timeout(
            limits.fetch_timeout,
            git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose()),
        )
        .await
        .map_err(|_elapsed| DivergenceRefused::FetchTimedOut)??;
        let remote = remote_refs
            .get(ref_name.as_str())
            .cloned()
            .ok_or(DivergenceRefused::MissingRemote)?;

        let served = ctx.open_mirror_read(resolved).await?;
        let refused = gitquarry_core::mirror::refused_refs(&served.path).await?;
        // The served mirror has such a ref at an older object or not at all,
        // and a forced sync would put that older one on the remote.
        let local = match refused.into_iter().find(|r| r.name == ref_name.as_str()) {
            Some(refused) => refused.sha,
            None => git_remote::list_refs_with_sha(&served.path)
                .await?
                .remove(ref_name.as_str())
                .ok_or(DivergenceRefused::MissingLocal)?,
        };
        if let Some(pins) = pins {
            if pins.local != local {
                return Err(DivergenceRefused::Moved(Side::Local).into());
            }
            if pins.remote != remote {
                return Err(DivergenceRefused::Moved(Side::Remote).into());
            }
        }

        let scratch = gitquarry_core::git::scratch_dir(&std::env::temp_dir())?;
        let dir = scratch.path().join("divergence.git");
        let format = gitquarry_core::git::object_format(&served.path).await?;
        git::init_workspace(&dir, &served.path, format.as_str()).await?;
        let private = private_ref(&mirror.id, ref_name);
        let refspec = format!("+{}:{private}", ref_name.as_str());
        let remaining = limits.fetch_timeout.saturating_sub(started.elapsed());
        let fetched = tokio::time::timeout(
            remaining,
            git_remote::fetch_untrusted(
                &dir,
                &mirror.remote_url,
                mirror.token.expose(),
                &[refspec],
                limits.max_fetch_bytes,
                ctx.mirror_pack_memory,
            ),
        )
        .await
        .map_err(|_elapsed| DivergenceRefused::FetchTimedOut)?
        .context("fetching the remote ref")?;
        if fetched == Fetched::OverBudget {
            return Err(DivergenceRefused::FetchTooLarge.into());
        }
        let got = run_text(
            &dir,
            &[
                OsStr::new("rev-parse"),
                OsStr::new("--verify"),
                OsStr::new("--end-of-options"),
                OsStr::new(&private),
            ],
        )
        .await?;
        if got != remote {
            return Err(DivergenceRefused::Moved(Side::Remote).into());
        }
        Ok(Workspace {
            _mirror: served,
            _scratch: scratch,
            dir,
            ref_name: ref_name.clone(),
            private_ref: private,
            local,
            remote,
            limits,
        })
    }

    /// The workspace's bare repo: the remote side's objects, and the served
    /// mirror's through its alternates. A forced sync packs and pushes from
    /// here, so the served mirror is never written while its lock is shared.
    pub(crate) fn git_dir(&self) -> &Path {
        &self.dir
    }

    /// The ref the remote side was fetched to, inside this workspace only.
    pub fn private_ref(&self) -> &str {
        &self.private_ref
    }

    pub fn sha(&self, side: Side) -> &str {
        match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        }
    }

    /// Both sides described; when both lead to commits, the merge base, each
    /// side's commits from `offsets` on and each side's changed files.
    ///
    /// # Errors
    ///
    /// A git failure in the workspace, or a commit list git printed in a
    /// shape that can't be read back reliably.
    pub async fn summary(&self, offsets: Offsets) -> Result<Divergence> {
        let local = self.describe(&self.local).await?;
        let remote = self.describe(&self.remote).await?;
        let comparison = match (&local.commit, &remote.commit) {
            (Some(l), Some(r)) => Some(self.compare(l, r, offsets).await?),
            _ => None,
        };
        Ok(Divergence {
            ref_name: self.ref_name.as_str().to_string(),
            local,
            remote,
            comparison,
        })
    }

    /// `path` as `side` changed it since the merge base, unless the file is
    /// binary or larger than [`DiffLimits::max_blob_bytes`].
    ///
    /// # Errors
    ///
    /// A git failure in the workspace.
    pub async fn file_diff(&self, side: Side, path: &DiffPath) -> Result<FileDiff> {
        let (Some(local), Some(remote)) = (self.peel(&self.local).await?, self.peel(&self.remote).await?) else {
            return Ok(FileDiff::Unchanged);
        };
        let base = match self.merge_base(&local, &remote).await? {
            Some(base) => base,
            None => self.empty_tree().await?,
        };
        let tip = match side {
            Side::Local => local,
            Side::Remote => remote,
        };
        let path_arg = OsStr::new(path.as_str());
        let (numstat, _cut) = run_capped(
            &self.dir,
            &[
                OsStr::new("diff-tree"),
                OsStr::new("-r"),
                OsStr::new("-z"),
                OsStr::new("--numstat"),
                OsStr::new("--no-renames"),
                OsStr::new("--end-of-options"),
                OsStr::new(&base),
                OsStr::new(&tip),
                OsStr::new("--"),
                path_arg,
            ],
            MAX_NAME_STATUS_ENTRY * 2,
        )
        .await?;
        // `<added>\t<deleted>\t<path>\0`, exactly one entry naming exactly
        // this path: a directory or a path the side didn't touch is no file
        // change to show.
        let mut entries = numstat.split(|b| *b == 0).filter(|e| !e.is_empty());
        let (Some(entry), None) = (entries.next(), entries.next()) else {
            return Ok(FileDiff::Unchanged);
        };
        let mut fields = entry.splitn(3, |b| *b == b'\t');
        let (Some(added), Some(_deleted), Some(named)) = (fields.next(), fields.next(), fields.next()) else {
            return Ok(FileDiff::Unchanged);
        };
        if named != path.as_str().as_bytes() {
            return Ok(FileDiff::Unchanged);
        }
        if added == b"-" {
            return Ok(FileDiff::Binary);
        }
        let size = self
            .blob_size(&base, path)
            .await?
            .max(self.blob_size(&tip, path).await?);
        if size > self.limits.max_blob_bytes {
            return Ok(FileDiff::TooLarge { bytes: size });
        }
        let (patch, truncated) = run_capped(
            &self.dir,
            &[
                OsStr::new("diff-tree"),
                OsStr::new("-p"),
                OsStr::new("--no-ext-diff"),
                OsStr::new("--no-textconv"),
                OsStr::new("--no-renames"),
                OsStr::new("--no-color"),
                OsStr::new("--end-of-options"),
                OsStr::new(&base),
                OsStr::new(&tip),
                OsStr::new("--"),
                path_arg,
            ],
            self.limits.max_file_diff_bytes,
        )
        .await?;
        Ok(FileDiff::Text {
            patch: String::from_utf8_lossy(&patch).into_owned(),
            truncated,
        })
    }

    async fn describe(&self, sha: &str) -> Result<RefSide> {
        let tag = match self.ref_name.as_str().starts_with("refs/tags/") {
            true => Some(self.tag_info(sha).await?),
            false => None,
        };
        Ok(RefSide {
            sha: sha.to_string(),
            tag,
            commit: self.peel(sha).await?,
        })
    }

    async fn tag_info(&self, sha: &str) -> Result<TagInfo> {
        let kind = self.object_type(sha).await?;
        if kind != "tag" {
            return Ok(TagInfo {
                kind: TagKind::Lightweight,
                target: sha.to_string(),
                target_type: kind,
                message: String::new(),
                message_truncated: false,
            });
        }
        let (raw, cut) = run_capped(
            &self.dir,
            &[OsStr::new("cat-file"), OsStr::new("tag"), OsStr::new(sha)],
            MAX_TAG_MESSAGE,
        )
        .await?;
        let tag = parse_tag(&String::from_utf8_lossy(&raw))?;
        Ok(TagInfo {
            kind: tag.kind,
            target: tag.target,
            target_type: tag.target_type,
            message: tag.message,
            message_truncated: cut,
        })
    }

    async fn object_type(&self, rev: &str) -> Result<String> {
        run_text(
            &self.dir,
            &[
                OsStr::new("cat-file"),
                OsStr::new("-t"),
                OsStr::new("--end-of-options"),
                OsStr::new(rev),
            ],
        )
        .await
    }

    /// The commit `sha` leads to through any chain of tags, or `None` for a
    /// tree or a blob.
    async fn peel(&self, sha: &str) -> Result<Option<String>> {
        let peeled = format!("{sha}^{{}}");
        if self.object_type(&peeled).await? != "commit" {
            return Ok(None);
        }
        let commit = run_text(
            &self.dir,
            &[
                OsStr::new("rev-parse"),
                OsStr::new("--verify"),
                OsStr::new("--end-of-options"),
                OsStr::new(&peeled),
            ],
        )
        .await?;
        Ok(Some(commit))
    }

    async fn merge_base(&self, local: &str, remote: &str) -> Result<Option<String>> {
        git::merge_base(&self.dir, local, remote).await
    }

    async fn empty_tree(&self) -> Result<String> {
        run_text(
            &self.dir,
            &[
                OsStr::new("hash-object"),
                OsStr::new("-t"),
                OsStr::new("tree"),
                OsStr::new("--stdin"),
            ],
        )
        .await
    }

    async fn compare(&self, local: &str, remote: &str, offsets: Offsets) -> Result<Comparison> {
        let merge_base = self.merge_base(local, remote).await?;
        let range = format!("{local}...{remote}");
        let counts = run_text(
            &self.dir,
            &[
                OsStr::new("rev-list"),
                OsStr::new("--left-right"),
                OsStr::new("--count"),
                OsStr::new("--end-of-options"),
                OsStr::new(&range),
            ],
        )
        .await?;
        let (left, right) = counts
            .split_once('\t')
            .and_then(|(l, r)| Some((l.parse().ok()?, r.parse().ok()?)))
            .context("unreadable commit count")?;
        let base = match &merge_base {
            Some(base) => base.clone(),
            None => self.empty_tree().await?,
        };
        Ok(Comparison {
            local_commits: self.commits(&range, "--left-only", offsets.local, left).await?,
            remote_commits: self.commits(&range, "--right-only", offsets.remote, right).await?,
            local_files: self.files(&base, local).await?,
            remote_files: self.files(&base, remote).await?,
            merge_base,
        })
    }

    async fn commits(&self, range: &str, only: &str, offset: usize, total: u64) -> Result<CommitPage> {
        let per_page = self.limits.commits_per_page;
        if offset as u64 >= total || per_page == 0 {
            return Ok(CommitPage {
                commits: Vec::new(),
                offset,
                total,
            });
        }
        let skip = format!("--skip={offset}");
        let max = format!("--max-count={per_page}");
        let (out, cut) = run_capped(
            &self.dir,
            &[
                OsStr::new("log"),
                OsStr::new("-z"),
                OsStr::new("--no-show-signature"),
                OsStr::new(COMMIT_FORMAT),
                OsStr::new(only),
                OsStr::new(&skip),
                OsStr::new(&max),
                OsStr::new("--end-of-options"),
                OsStr::new(range),
            ],
            MAX_COMMIT_RECORD * per_page as u64,
        )
        .await?;
        anyhow::ensure!(!cut, "the commit list is larger than its bound");
        Ok(CommitPage {
            commits: parse_commits(&out)?,
            offset,
            total,
        })
    }

    async fn files(&self, base: &str, tip: &str) -> Result<FileSummary> {
        let max = self.limits.max_files;
        let (out, cut) = run_capped(
            &self.dir,
            &[
                OsStr::new("diff-tree"),
                OsStr::new("-r"),
                OsStr::new("-z"),
                OsStr::new("--name-status"),
                OsStr::new("--no-renames"),
                OsStr::new("--end-of-options"),
                OsStr::new(base),
                OsStr::new(tip),
            ],
            MAX_NAME_STATUS_ENTRY * (max as u64 + 1),
        )
        .await?;
        let (files, truncated) = parse_name_status(&out, cut, max);
        Ok(FileSummary { files, truncated })
    }

    /// Size of `path` in `tree_ish`, 0 when it isn't a blob there.
    async fn blob_size(&self, tree_ish: &str, path: &DiffPath) -> Result<u64> {
        let (out, _cut) = run_capped(
            &self.dir,
            &[
                OsStr::new("ls-tree"),
                OsStr::new("-l"),
                OsStr::new("-z"),
                OsStr::new("--full-tree"),
                OsStr::new("--end-of-options"),
                OsStr::new(tree_ish),
                OsStr::new("--"),
                OsStr::new(path.as_str()),
            ],
            MAX_NAME_STATUS_ENTRY * 2,
        )
        .await?;
        // `<mode> <type> <id> <size>\t<path>\0`; the size is `-` for anything
        // but a blob.
        Ok(out
            .split(|b| *b == 0)
            .next()
            .and_then(|entry| entry.split(|b| *b == b'\t').next())
            .and_then(|meta| meta.split(|b| *b == b' ').filter(|f| !f.is_empty()).nth(3))
            .and_then(|size| std::str::from_utf8(size).ok()?.parse().ok())
            .unwrap_or(0))
    }
}
