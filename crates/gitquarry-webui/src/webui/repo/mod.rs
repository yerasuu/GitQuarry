//! The repo index and every HTML browsing view: summary, refs, tree, blob,
//! log, commit, stats, blame. Views that don't return an HTML page (plain
//! blob bytes, patch, rawdiff, snapshot, atom, release assets) live on their
//! own route tree instead — see [`super::raw`].
//!
//! Split one file per view — [`components`] holds render helpers 2+ views
//! share (a table of refs, a table of commits); anything used by exactly one
//! view lives in that view's own file. The two entry points are the repo
//! index ([`handler_index`], in `home`) and the per-repo dispatcher
//! ([`handler_repo`], in `page`) that picks a view by `?view=` and calls its
//! `render_*`.
//! [`crate::webui::remote_repo::handler_remote_repo`] — federation
//! layer 2's read-only equivalent for a linked peer's repo — reuses
//! `render_tree`/`render_blob`/`render_log`/`render_blame` from here (they
//! only ever needed a bare-repo path) over a peer-synced mirror instead of
//! an S3-backed one, hence those and [`components`] being `pub(crate)`.

mod access;
mod activity;
pub(crate) mod blame;
pub(crate) mod blob;
#[cfg(feature = "tracker")]
pub(crate) mod board;
pub(crate) mod branches;
mod bulk;
pub(crate) mod commit;
mod compare;
pub(crate) mod components;
mod composer;
mod diff;
mod home;
#[cfg(feature = "tracker")]
pub(crate) mod issues;
pub(crate) mod log;
pub(crate) mod merges;
#[cfg(feature = "tracker")]
pub(crate) mod milestones;
pub(crate) mod moved;
mod page;
mod params;
mod refs;
pub(crate) mod releases;
mod stats;
mod summary;
pub(crate) mod tags;
pub(crate) mod tree;

use access::listable_repo;
pub(crate) use access::{
    Opened, Purpose, can_list_repo, can_view_repo, open_repo, require_unarchived, viewable_repo, writable_repo,
};
pub(crate) use home::{handler_index, relative_time_ago, visible_searchable_repos};
pub(crate) use page::handler_repo;
pub(crate) use params::{require_filename, require_number, require_sha, require_tag};
pub(crate) use summary::community_stats_html;

/// How many commits get listed under "recent commits" (tree/summary).
pub(crate) const RECENT_LOG_LIMIT: usize = 10;

/// Page size for the log tab and for the stats "commits per month" window.
const LOG_PAGE_SIZE: usize = 50;

const STATS_LOG_LIMIT: usize = 500;

/// How many branches/tags show on the summary tab before "see all".
pub(crate) const SUMMARY_REFS_LIMIT: usize = 5;

/// A blob bigger than this doesn't get rendered inline: pulling it into
/// memory and highlighting/escaping it multiplies its size several times
/// over. `export::plain` has its own, larger cap for raw downloads.
const MAX_BLOB_BYTES: u64 = 1 << 20;

/// How much of a patch the commit, compare and merge request pages render
/// before saying the rest is cut off (the commit page also links the raw
/// patch). Same reasoning as [`MAX_BLOB_BYTES`] and
/// the same order of magnitude — escaping and colorizing a diff several
/// times its own size, then asking a browser to lay it out, is the cost
/// being bounded, not git's own work. `export::patch`/`export::rawdiff`
/// stay uncapped.
pub(crate) const MAX_DIFF_BYTES: u64 = 512 << 10;
