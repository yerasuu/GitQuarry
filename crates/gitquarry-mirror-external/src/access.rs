//! [`ExternalMirror`] CRUD — one entity per repo-scoped push/pull mirror
//! against a non-gitquarry forge (GitHub/GitLab/Codeberg), see
//! `docs/external-mirror-concept.md`. Hand-built collection, not
//! `#[derive(Entity)]`: same reason as `gitquarry_core::storage::merge_requests`
//! — the path needs the *target* repo's `Uid` at runtime, and
//! `#[entity(collection = "...")]` only accepts a compile-time literal.
//!
//! `token` is stored reversibly (plain string, not a hash): unlike
//! `AccessToken::token_hash`, the sync loop has to reuse the same token on
//! every tick to authenticate against the external forge, so it can't be a
//! one-way hash. `s3db` encrypts every object at rest unconditionally, so
//! this needs no crypto handling of its own beyond that — same shape as
//! an external forge's API credential.

use crate::notice::SyncNotice;
use crate::validate::{
    validate_mirror_label, validate_mirror_tag_patterns, validate_mirror_token, validate_mirror_url,
};
use anyhow::{Context, Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::history::forget_deleted_history;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, REPOS_PREFIX};
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// How many CAS-conflict retries [`update_last_synced`] attempts before
/// giving up — same bound `storage::merge_requests::next_mr_number` uses for
/// its own CAS retry loop.
pub(crate) const UPDATE_MAX_RETRIES: u32 = 8;

/// Longest error text kept on a mirror or one of its refs.
///
/// These strings are whatever the other side said: `git`'s stderr, or an
/// HTTP body a forge returned verbatim (`{url} returned {status}: {body}`
/// in the `gitquarry-forge-clients` adapters). An error page can be
/// megabytes, and this text is stored in the bucket and re-rendered into
/// the settings tab on every load — a diagnostic is worth the first
/// paragraph, never the whole document.
const MAX_ERROR_LEN: usize = 500;

/// Caps `text` at [`MAX_ERROR_LEN`], on a character boundary, marking that
/// it was cut so nobody reads a truncated message as the whole story.
pub fn cap_error(text: &str) -> String {
    if text.len() <= MAX_ERROR_LEN {
        return text.to_string();
    }
    let cut = (0..=MAX_ERROR_LEN)
        .rev()
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(0);
    format!("{}… (truncated)", &text[..cut])
}

/// A value none of an enum's names is. The names are the ones the settings
/// form sends and `as_str` gives.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownName {
    pub given: String,
    pub known: &'static [&'static str],
}

impl std::fmt::Display for UnknownName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown value {:?} (one of: {})", self.given, self.known.join(", "))
    }
}

impl std::error::Error for UnknownName {}

/// The names of an enum whose [`std::str::FromStr`] takes those and no other,
/// so a typo is an error where a stored value a later binary wrote is not.
macro_rules! gitquarry_names {
    ($enum:ident { $($variant:ident = $name:literal),+ $(,)? }) => {
        impl $enum {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }

        impl std::str::FromStr for $enum {
            type Err = $crate::access::UnknownName;

            fn from_str(given: &str) -> Result<Self, $crate::access::UnknownName> {
                match given {
                    $($name => Ok(Self::$variant),)+
                    _ => Err($crate::access::UnknownName {
                        given: given.to_string(),
                        known: &[$($name),+],
                    }),
                }
            }
        }
    };
}
pub(crate) use gitquarry_names;

gitquarry_names!(ExternalMirrorProvider {
    GitHub = "github",
    GitLab = "gitlab",
    Codeberg = "codeberg",
    Other = "other",
});

gitquarry_names!(SyncDirection {
    PushOnly = "push_only",
    PullOnly = "pull_only",
    Bidirectional = "bidirectional",
});

gitquarry_names!(RefDeletionMode {
    Confirm = "confirm",
    Auto = "auto",
    Off = "off",
});

gitquarry_names!(OnDiverge {
    LocalWins = "local_wins",
    RemoteWins = "remote_wins",
    NewestWins = "newest_wins",
    Manual = "manual",
});

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum ExternalMirrorProvider {
    #[default]
    GitHub,
    GitLab,
    Codeberg,
    Other,
}

/// Per-ref sync state, UI-facing — kept separate from [`ExternalMirror::last_synced`]
/// so a diverged/errored ref never loses its last known-good sha (see that
/// field's own doc comment).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RefSyncStatus {
    InSync,
    Diverged,
    Error(String),
}

/// No variant is a "natural" default for a ref never synced before — `InSync`
/// is picked here only as the harmless starting point [`update_mirror`]'s
/// get/modify/put loop needs before the very first write ever lands.
impl Default for RefSyncStatus {
    fn default() -> Self {
        RefSyncStatus::InSync
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum SyncDirection {
    PushOnly,
    PullOnly,
    #[default]
    Bidirectional,
}

impl SyncDirection {
    pub fn allows_push(self) -> bool {
        matches!(self, SyncDirection::PushOnly | SyncDirection::Bidirectional)
    }

    pub fn allows_pull(self) -> bool {
        matches!(self, SyncDirection::PullOnly | SyncDirection::Bidirectional)
    }
}

/// Whether a ref deleted on one side of a mirror is deleted on the other
/// (decision #278). The direction still decides which way a deletion may
/// travel: `PushOnly` only ever deletes on the forge, `PullOnly` only here.
///
/// Its own enum, never a new variant of [`SyncDirection`]: an older binary
/// ignores the unknown `deletions` field instead of failing to read the
/// whole mirror. An unknown value written by a later binary reads as
/// [`Self::Off`], the side that deletes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RefDeletionMode {
    /// A deletion is queued for a user to approve before it is applied.
    Confirm,
    /// A deletion is applied on the next sync, within
    /// [`ExternalMirror::deletion_cap`]. One applied here must stay
    /// recoverable (#286).
    Auto,
    /// A deletion is reported and left alone, the only behaviour before this
    /// field existed.
    #[default]
    #[serde(other)]
    Off,
}

/// What a sync does with an object that changed on both sides since it was
/// last synced, where neither side contains the other.
///
/// Every level but [`Self::Manual`] is an automatic overwrite: the losing
/// side's version is replaced, so it is only allowed when the mirror's
/// direction can write the side that loses ([`validate_external_mirror`]).
/// The sync applies it through `force::apply_policy`, the same path as a
/// user's forced sync: a lease on the shas the run saw, a restorable
/// `force::ForcedOverwrite` record, the audit, and the
/// `force::MAX_FORCES_PER_WINDOW` cap, which user and automatic forces
/// share. It never applies to a protected ref or the branch `HEAD` points
/// at, never under `engine::SyncTrigger::PreServe`, and never to a tag on a
/// tree or a blob. An unknown value written by a later binary reads as
/// `Manual`.
///
/// The `releases` class is settled by the release phase instead
/// (`releases::resolve`): no force record or cap there, the overwritten
/// version is kept in the release link and audited as
/// `mirror.release.force`. The `assets` class is stored and validated and
/// does nothing until assets sync (#271).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnDiverge {
    /// This repo's version replaces the forge's. Needs a direction that
    /// pushes.
    LocalWins,
    /// The forge's version replaces this repo's. Needs a direction that
    /// pulls.
    RemoteWins,
    /// The version with the later date wins, so either side may be
    /// overwritten and the direction must be bidirectional. The date
    /// compared per class:
    ///
    /// - branches: the committer date of each side's tip commit;
    /// - tags: the tagger date of an annotated tag, or the committer date
    ///   of the commit a lightweight tag points at;
    /// - releases: the last edit on each side when both record one
    ///   (`ReleaseMeta::updated_at` here, the forge's `updated_at`, which only
    ///   GitHub has); otherwise `ReleaseMeta::created_at` against the forge's
    ///   publication date (its creation date for a draft), and then only when
    ///   neither side is a copy a mirror made. Either pair must be more than
    ///   `releases::RELEASE_DATE_TOLERANCE` apart;
    /// - release assets: `AssetMeta::uploaded_at` here against the forge's
    ///   upload date.
    ///
    /// Equal dates, a date missing on either side (an old tag without a
    /// tagger line), or a date more than `conflict::MAX_FUTURE_SKEW` ahead of
    /// this server's clock decide nothing: the object is left as under
    /// `Manual`. Both dates are whatever the author's clock said, so a date
    /// in the future is the one an author can use to always win.
    NewestWins,
    /// Neither side is touched: the object is marked diverged and the owner
    /// resolves it by hand.
    #[default]
    #[serde(other)]
    Manual,
}

/// One [`OnDiverge`] level per class of object a mirror syncs. A struct
/// rather than a map so each class is named in code, and so a class added
/// later is one more `#[serde(default)]` field that older records read as
/// `Manual`.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ConflictPolicy {
    #[serde(default)]
    pub branches: OnDiverge,
    #[serde(default)]
    pub tags: OnDiverge,
    /// Release metadata (title, notes, draft and prerelease flags).
    #[serde(default)]
    pub releases: OnDiverge,
    /// Release assets. Reserved until assets sync (#271).
    #[serde(default)]
    pub assets: OnDiverge,
}

impl ConflictPolicy {
    /// Each class with its level, in a fixed order, for validation and the
    /// settings form.
    pub fn classes(&self) -> [(&'static str, OnDiverge); 4] {
        [
            ("branches", self.branches),
            ("tags", self.tags),
            ("releases", self.releases),
            ("assets", self.assets),
        ]
    }
}

/// Orders the mirrors of one repo against each other, 0 to
/// [`SyncPriority::MAX`], higher first; 50 when unset.
///
/// Ordering and tie-break only: within one sweep the mirrors of a repo sync
/// in descending priority (equal priorities by id), so when two mirrors
/// disagree about a ref, the higher one's view is applied first and the
/// lower one is then compared against that result. It never makes one
/// mirror overwrite what another wrote; that is [`ConflictPolicy`]'s job.
///
/// A newtype so a mirror stored without it reads as 50 rather than 0. The
/// order is `engine::sort_by_sync_priority`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SyncPriority(pub u8);

impl SyncPriority {
    pub const MAX: u8 = 100;
}

impl Default for SyncPriority {
    fn default() -> Self {
        SyncPriority(50)
    }
}

/// Why a ref sits in the [`RefSyncStatus`] it does, for the cases the bare
/// status can't tell apart (a moved tag and a real divergence are both
/// `Diverged`). Kept in [`ExternalMirror::ref_status_reasons`] beside the
/// status rather than as new [`RefSyncStatus`] variants, which an older
/// binary could not deserialize. A reason this binary doesn't know reads as
/// [`Self::Unknown`], so a later binary adding one can't break it either.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefStatusReason {
    /// A tag points somewhere else on one side and isn't moved: `move_tags`
    /// is off, the tag is protected, the sync is a pre-serve one, the
    /// direction can't write the side that stayed, both sides moved, or
    /// there is no `last_synced` sha to tell which side did.
    TagMoved,
    /// The ref is a protected branch or tag, or the default branch: it is
    /// never moved or deleted by a mirror. Also a tag deleted on the forge
    /// that has a release here, which isn't deleted here while the release
    /// exists (decision #278).
    Protected,
    /// A tag names a tree or a blob, which no ancestry check can order.
    NotACommit,
    /// Deleted on one side and left alone on the other: deletions are `Off`,
    /// the direction can't write the side that still has it, or a user
    /// cancelled its queued deletion.
    DeletedOneSide,
    /// Deleted on one side and changed since `last_synced` on the other.
    DeleteConflict,
    /// A deletion waits in the `Confirm` queue.
    DeletionPending,
    /// More deletions than [`ExternalMirror::deletion_cap`] in one run, so
    /// none was applied.
    DeletionCapped,
    /// The remote listed no refs at all while `last_synced` had some, so no
    /// deletion was applied in either direction.
    RemoteEmpty,
    #[serde(other)]
    Unknown,
}

/// One push/pull mirror linking a gitquarry repo to a ref on an external
/// forge. `remote_url` never carries a token (unlike the credentialed URL
/// built at sync time from `remote_url` + `token`) — same separation as
/// `Peer::git_base_url`/`PeerCredential::secret`.
///
/// # Compatibility
///
/// Every field is `#[serde(default)]` and the object is read without
/// `deny_unknown_fields`, so binaries on either side of a field's arrival
/// read each other's mirrors:
///
/// - A newer binary reading a mirror saved by an older one gets each missing
///   field's default: `tag_patterns` empty (every tag), `deletions` `Off`,
///   `move_tags` off, `max_deletions_per_run` `None`, every `on_diverge`
///   class `Manual`, `sync_priority` 50, no reasons, and the default 30
///   days of `applied_retention_days` — exactly what the older binary did.
///   `release_trash_retention_days` is the exception: missing, it means 30
///   days too, and older binaries never purged the release trash. So is
///   `deletions_ready`: missing, the next sync deletes nothing.
/// - An older binary reading a mirror saved by a newer one ignores the
///   fields it doesn't know, and drops them the next time it rewrites the
///   mirror, which every sync tick does (`update_mirror`). After a
///   downgrade every mirror therefore falls back to syncing all tags with
///   deletions, tag moves and automatic conflict resolution off, the side
///   that overwrites nothing, and deletion records kept for the default 30
///   days; the settings have to be set again after upgrading back. A
///   `release_trash_retention_days` of 0 is among them: until it is set
///   again, the upgraded binary purges. So is `remote_generation`: until
///   the URL changes again, the links of its first remote would be read.
/// - A value a later binary adds to [`RefDeletionMode`], [`OnDiverge`] or
///   [`RefStatusReason`] reads as `Off`, `Manual` or `Unknown`, never as a
///   failure to read the mirror.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalMirror {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub remote_url: String,
    /// Which remote what this mirror remembers is about: a new random id each
    /// time `remote_url` changes ([`crate::domain::update`] sets it, whatever
    /// the caller put here), empty while it never has. A URL changed back gets
    /// a new one too: the repo behind it may be another by then, and merge
    /// request and release numbers mean nothing in another repo. See
    /// [`Self::remote_key`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remote_generation: String,
    #[serde(default)]
    pub token: crate::publish::MirrorToken,
    #[serde(default)]
    pub provider: ExternalMirrorProvider,
    #[serde(default)]
    pub direction: SyncDirection,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub label: String,
    /// Glob patterns (`gitquarry_core::git::codeowners::segments_match`
    /// syntax) restricting which branches this mirror syncs — tags go by
    /// `tag_patterns`. Empty means every branch, the same as before this
    /// field existed.
    #[serde(default)]
    pub branch_patterns: BTreeSet<String>,
    /// Short tag names or globs (`v*`, `release/**`), same matcher as
    /// `branch_patterns`, restricting which tags this mirror syncs. Empty
    /// means every tag.
    #[serde(default)]
    pub tag_patterns: BTreeSet<String>,
    #[serde(default)]
    pub deletions: RefDeletionMode,
    /// Whether a sync may propagate deletions yet. `false` on a record whose
    /// `last_synced` may name refs that were pulled and never stored, as
    /// versions before this field could leave it: missing here, those read as
    /// deleted here. The first sweep or "sync now" with `deletions` on drops
    /// such entries, deletes nothing, and sets it
    /// (`engine::sync_mirror_once`). [`crate::domain::create`] sets it too.
    #[serde(default)]
    pub deletions_ready: bool,
    /// Lets a sync move a tag on the other side when it moved on one side
    /// since `last_synced`, with a lease on the old sha. Never applies to a
    /// protected tag, to a tag on a tree or a blob, or to a pre-serve sync
    /// (`engine::SyncTrigger::PreServe`). Off, a moved tag is left alone and
    /// reported as [`RefStatusReason::TagMoved`].
    #[serde(default)]
    pub move_tags: bool,
    /// Most deletions one sync run may apply; see [`Self::deletion_cap`]
    /// for `None`.
    #[serde(default)]
    pub max_deletions_per_run: Option<u32>,
    /// Days the record of a deletion this mirror applied is kept, so the
    /// ref can be restored, and with it the objects `gitquarry repack`
    /// keeps for that restore; see [`Self::applied_retention`] for `None`.
    #[serde(default)]
    pub applied_retention_days: Option<u32>,
    /// Days a release or asset this mirror deleted here stays in the release
    /// trash before its bytes are deleted for good, 0 for never; see
    /// [`Self::release_trash_retention`] for `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_trash_retention_days: Option<u32>,
    #[serde(default)]
    pub on_diverge: ConflictPolicy,
    #[serde(default)]
    pub sync_priority: SyncPriority,
    /// ref name -> why its `ref_status` entry is what it is. Only ever holds
    /// refs that also have a `ref_status` entry: every write that replaces a
    /// ref's status replaces its reason too, with the one written alongside
    /// it ([`set_ref_status_with_reason`]) or with none.
    #[serde(default)]
    pub ref_status_reasons: BTreeMap<String, RefStatusReason>,
    /// ref name -> last sha this mirror successfully synced for it — the
    /// three-way comparison's memory. Never cleared on a diverged/error ref:
    /// see [`RefSyncStatus`] for why that's tracked separately.
    #[serde(default)]
    pub last_synced: BTreeMap<String, String>,
    #[serde(default)]
    pub ref_status: BTreeMap<String, RefSyncStatus>,
    /// Why this mirror's last sync attempt failed as a whole, or `None` if
    /// it got far enough to report per-ref status. Distinct from
    /// [`RefSyncStatus::Error`], which only ever covers one ref: a sync can
    /// also fail before reaching any ref at all (a bad credential rejected
    /// at `ls-remote`, an unreachable host, a local mirror that won't open),
    /// and those used to surface nowhere — the push-triggered sync's stderr
    /// goes to `/dev/null`, so this field is the only place such a failure
    /// is visible.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Set when [`Self::last_error`] isn't a failure but something the sync
    /// left undone on purpose. Always written together with it
    /// ([`set_run_outcome`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_notice: Option<SyncNotice>,
    /// Track B, opt-in and off by default: bidirectional MR/MR sync against
    /// this same mirror's `remote_url`/`token` — no separate credential.
    /// Every `ExternalMirrorProvider` except `Other` has a real
    /// `forge::ForgeApi` impl (`crate::mr_sync::build_forge`); `Other` is a
    /// UI label for "some git host", not a specific REST API to target, so
    /// turning this on for one fails loudly on the next sync tick rather
    /// than silently doing nothing.
    #[serde(default)]
    pub sync_merge_requests: bool,
    /// Track A of the release plan (#510, M5), opt-in and off by default:
    /// bidirectional release-metadata sync against this mirror, same
    /// `remote_url`/`token` as the refs. Rejected for [`ExternalMirrorProvider::Other`]
    /// (no release API to target) at validation, like `sync_merge_requests`
    /// fails loudly at forge build time; the actual phase runs only in the
    /// periodic sweep and "sync now", never pre-serve (§9).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sync_releases: bool,
    /// tag -> per-release sync state for the UI, the mirror of [`Self::ref_status`]
    /// for the release phase. Key is the tag name as the release names it
    /// (not hex-encoded; the release-links collection is hex-encoded).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub release_status: BTreeMap<String, ReleaseSyncState>,
    /// tag -> asset name -> state, for the assets of a release that are not
    /// in sync (§9.3): an asset missing here is in sync or has nothing to
    /// sync. Kept apart from [`Self::release_status`] so a release whose
    /// metadata is in sync still says so while one of its assets waits, and
    /// sparse because a release may carry a thousand assets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub release_asset_status: BTreeMap<String, BTreeMap<String, ReleaseSyncState>>,
    /// ETag of the forge's release list as of the last release pass that
    /// left every release linked and in sync (§9.4). Only then does a 304
    /// prove there is no remote release the links don't already describe;
    /// any other pass leaves it as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_list_etag: Option<String>,
    /// local MR number -> failed attempts at opening it on the external
    /// side. Capped at [`MAX_MR_EXPORT_ATTEMPTS`] so an MR the forge keeps
    /// rejecting (its branch was never pushed there, a permission it lacks)
    /// stops costing a forge request every tick, forever.
    #[serde(default)]
    pub mr_export_failures: BTreeMap<u64, u32>,
    /// `since` for the next MR discovery listing: held at the oldest MR
    /// whose import failed, so a retry still sees it. Derived from the MR
    /// links' own cursors while empty (a mirror stored before this field),
    /// which alone let a failed MR fall behind a newer linked one forever.
    #[serde(default)]
    pub mr_discovery_cursor: String,
    /// Unix time until which the forge refuses this mirror's token for rate
    /// reasons: merge request and release syncs that nobody asked for send it
    /// nothing before then (`crate::rate_limit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limited_until: Option<u64>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

/// See [`ExternalMirror::release_status`]: the UI-facing state of one
/// release of this mirror. Kept separate from the release links so an
/// errored release never loses its link's last digests, the same split
/// [`RefSyncStatus`] has from `last_synced`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub enum ReleaseSyncState {
    #[default]
    InSync,
    /// Not synced and not syncable right now: the tag exists on one side
    /// only (§9.2's "tag not synced"), or the conflict level defers.
    Skipped(String),
    Error(String),
}

/// See [`ExternalMirror::mr_export_failures`].
pub const MAX_MR_EXPORT_ATTEMPTS: u32 = 5;

/// The absolute half of the default deletion cap (decision #278).
pub const DEFAULT_MAX_DELETIONS_PER_RUN: u32 = 5;

impl ExternalMirror {
    /// Whether a run that read `self` may still write by it now that the mirror
    /// is stored as `now`: nobody changed where it writes, as whom or what, nor
    /// disabled it. A mirror that was disabled already runs only when asked to.
    ///
    /// Every field is named, so that adding one has to say which kind it is.
    pub(crate) fn still_ordered_by(&self, now: &Self) -> bool {
        let Self {
            token,
            provider,
            direction,
            enabled,
            branch_patterns,
            tag_patterns,
            deletions,
            move_tags,
            max_deletions_per_run,
            on_diverge,
            sync_merge_requests,
            sync_releases,
            // Compared by `same_remote`.
            remote_url: _,
            remote_generation: _,
            // Change no write of a run under way.
            id: _,
            label: _,
            applied_retention_days: _,
            release_trash_retention_days: _,
            sync_priority: _,
            // What runs record themselves.
            deletions_ready: _,
            ref_status_reasons: _,
            last_synced: _,
            ref_status: _,
            last_error: _,
            last_notice: _,
            release_status: _,
            release_asset_status: _,
            release_list_etag: _,
            mr_export_failures: _,
            mr_discovery_cursor: _,
            rate_limited_until: _,
            created_at: _,
            updated_at: _,
        } = now;
        (*enabled || !self.enabled)
            && self.same_remote(now)
            && self.token == *token
            && self.provider == *provider
            && self.direction == *direction
            && self.branch_patterns == *branch_patterns
            && self.tag_patterns == *tag_patterns
            && self.deletions == *deletions
            && self.move_tags == *move_tags
            && self.max_deletions_per_run == *max_deletions_per_run
            && self.on_diverge == *on_diverge
            && self.sync_merge_requests == *sync_merge_requests
            && self.sync_releases == *sync_releases
    }

    /// Whether what was learnt from the remote of `self` holds for that of
    /// `other`, two versions of one mirror.
    pub(crate) fn same_remote(&self, other: &Self) -> bool {
        self.remote_url == other.remote_url && self.remote_generation == other.remote_generation
    }

    /// Where the links to the merge requests and releases of the current
    /// remote are kept, for [`list_mr_links`] and `release_link`: the mirror's
    /// id, and below it a prefix per later remote. A run still at the previous
    /// remote writes its links there, where nothing reads them again.
    pub fn remote_key(&self) -> String {
        match self.remote_generation.as_str() {
            "" => self.id.clone(),
            generation => format!("{}/remotes/{generation}", self.id),
        }
    }

    /// The name to show a person; see `validate::display_name`. Never
    /// stored: an edit form shows [`Self::label`] as it is.
    pub fn display_name(&self) -> String {
        crate::validate::display_name(&self.label, &self.remote_url, &self.id)
    }

    /// Most deletions one sync run may apply: `max_deletions_per_run` when
    /// set, otherwise [`DEFAULT_MAX_DELETIONS_PER_RUN`] or a tenth of the
    /// refs in `last_synced`, whichever is smaller (decision #278).
    ///
    /// The tenth rounds up, so a mirror with only a few synced refs can
    /// still delete one per run instead of none; with nothing synced there
    /// is nothing a deletion could be detected against, and the cap is 0.
    pub fn deletion_cap(&self) -> u32 {
        if let Some(cap) = self.max_deletions_per_run {
            return cap;
        }
        let tenth = u32::try_from(self.last_synced.len().div_ceil(10)).unwrap_or(u32::MAX);
        tenth.min(DEFAULT_MAX_DELETIONS_PER_RUN)
    }

    /// How long a record of a deletion this mirror applied is kept:
    /// `applied_retention_days`, or [`DEFAULT_APPLIED_RETENTION_DAYS`]. A
    /// run of the mirror purges the older records, and `gitquarry repack`
    /// keeps the objects of the younger ones.
    pub fn applied_retention(&self) -> std::time::Duration {
        let days = self.applied_retention_days.unwrap_or(DEFAULT_APPLIED_RETENTION_DAYS);
        std::time::Duration::from_secs(u64::from(days) * 24 * 60 * 60)
    }

    /// How long what this mirror moved to the release trash is kept there:
    /// `release_trash_retention_days`, or
    /// [`DEFAULT_RELEASE_TRASH_RETENTION_DAYS`]. `None` when it is 0: only a
    /// person purges it then. A run of the mirror purges what is older.
    pub fn release_trash_retention(&self) -> Option<std::time::Duration> {
        match self
            .release_trash_retention_days
            .unwrap_or(DEFAULT_RELEASE_TRASH_RETENTION_DAYS)
        {
            0 => None,
            days => Some(std::time::Duration::from_secs(u64::from(days) * 24 * 60 * 60)),
        }
    }
}

/// How long the record of an applied deletion is kept when
/// `applied_retention_days` is unset.
pub const DEFAULT_APPLIED_RETENTION_DAYS: u32 = 30;

/// Highest `applied_retention_days` accepted. Every record keeps its ref's
/// objects through `gitquarry repack`, storage that no ref reaches.
pub const MAX_APPLIED_RETENTION_DAYS: u32 = 365;

/// How long the release trash keeps what a mirror deleted when
/// `release_trash_retention_days` is unset.
pub const DEFAULT_RELEASE_TRASH_RETENTION_DAYS: u32 = 30;

/// Highest `release_trash_retention_days` accepted; 0 is how to keep the
/// trash for longer.
pub const MAX_RELEASE_TRASH_RETENTION_DAYS: u32 = 365;

/// Highest `max_deletions_per_run` accepted. The cap exists to stop a
/// misconfigured remote from wiping a repo in one run; a value past this is
/// no cap at all.
pub const MAX_DELETIONS_PER_RUN: u32 = 1000;

/// Checks every field a user can set before the mirror is stored.
///
/// `deletions` is valid with every direction: the direction already decides
/// which side a deletion may reach (`PushOnly` deletes only on the forge,
/// `PullOnly` only here), so `Confirm` or `Auto` never asks for a write the
/// direction forbids. An [`OnDiverge`] level does name the side it
/// overwrites, so each class is checked against the direction.
///
/// # Errors
///
/// The first field that fails, with a message fit for the settings form.
pub fn validate_external_mirror(mirror: &ExternalMirror) -> Result<()> {
    validate_mirror_url(&mirror.remote_url)?;
    validate_mirror_token(mirror.token.expose())?;
    validate_mirror_label(&mirror.label)?;
    validate_mirror_tag_patterns(&mirror.tag_patterns)?;
    if mirror.sync_releases && mirror.provider == ExternalMirrorProvider::Other {
        bail!(
            "release sync needs a forge with a release API: GitHub, GitLab or Codeberg (\"Other\" is a plain git host)"
        );
    }
    if let Some(cap) = mirror.max_deletions_per_run
        && !(1..=MAX_DELETIONS_PER_RUN).contains(&cap)
    {
        bail!(
            "deletions per run must be between 1 and {MAX_DELETIONS_PER_RUN} (to delete nothing, set deletions to off)"
        );
    }
    if let Some(days) = mirror.applied_retention_days
        && !(1..=MAX_APPLIED_RETENTION_DAYS).contains(&days)
    {
        bail!("deletion records must be kept between 1 and {MAX_APPLIED_RETENTION_DAYS} days");
    }
    if mirror
        .release_trash_retention_days
        .is_some_and(|days| days > MAX_RELEASE_TRASH_RETENTION_DAYS)
    {
        bail!(
            "the release trash must be kept between 1 and {MAX_RELEASE_TRASH_RETENTION_DAYS} days, or 0 to never purge it"
        );
    }
    if mirror.sync_priority.0 > SyncPriority::MAX {
        bail!("sync priority must be between 0 and {}", SyncPriority::MAX);
    }
    for (class, level) in mirror.on_diverge.classes() {
        let (allowed, needs) = match level {
            OnDiverge::Manual => (true, ""),
            OnDiverge::LocalWins => (mirror.direction.allows_push(), "a direction that pushes"),
            OnDiverge::RemoteWins => (mirror.direction.allows_pull(), "a direction that pulls"),
            OnDiverge::NewestWins => (
                mirror.direction == SyncDirection::Bidirectional,
                "a bidirectional mirror",
            ),
        };
        if !allowed {
            bail!("on divergence, {class} can't be resolved automatically this way: it needs {needs}");
        }
    }
    Ok(())
}

/// Random 64-bit hex id — a repo can have more than one external mirror,
/// even against the same provider, so the key can't be derived from
/// provider/url alone. Opaque, not a secret: fine to be short and
/// non-cryptographically-attributed.
pub fn generate_mirror_id() -> String {
    format!("{:016x}", rand::random::<u64>())
}

fn mirrors_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/mirrors")).without_history()
}

/// Forgets every copy of a deleted external mirror that s3db archived:
/// [`delete_external_mirror`] keeps the removed record, token included,
/// under `repos/<uid>/mirrors/.history/<id>/`, outside the `<id>/` prefix
/// `crate::domain::delete` purges.
///
/// # Errors
///
/// See [`forget_deleted_history`].
pub(crate) async fn forget_deleted_mirror_history(backend: &dyn Backend, uid: &Uid) -> Result<()> {
    forget_deleted_history(backend, &mirrors_collection(uid)).await
}

/// Ids of the deleted mirrors that still have a copy
/// [`forget_deleted_mirror_history`] would forget.
pub(crate) async fn mirrors_with_deleted_history(backend: &dyn Backend, uid: &Uid) -> Result<BTreeSet<String>> {
    let deleted = mirrors_collection(uid).list_deleted_names(backend).await?;
    Ok(deleted.into_iter().collect())
}

/// Creates (`expected_etag: None`) or updates (`expected_etag: Some(...)`,
/// CAS) one mirror. Two paths, not an upsert like
/// `PeerCredential::set_peer_credential`'s unconditional overwrite: the web
/// UI needs a stable identity per mirror across edits, so an edit must go
/// through the same CAS discipline as `storage::merge_requests::put_merge_request`
/// rather than silently clobbering concurrent changes.
pub async fn set_external_mirror(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror: &ExternalMirror,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    validate_external_mirror(mirror)?;
    mirrors_collection(uid)
        .put(backend, cipher, &mirror.id, mirror, expected_etag)
        .await
}

pub async fn get_external_mirror(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
) -> Result<(Option<ExternalMirror>, Option<String>)> {
    mirrors_collection(uid).get(backend, cipher, mirror_id).await
}

/// `seen` as stored now, past the read cache: another process may have just
/// changed it. `None` once it no longer orders what `seen` did
/// ([`ExternalMirror::still_ordered_by`]), or is deleted.
///
/// # Errors
///
/// The bucket can't be read; nothing says then that `seen` still stands.
pub(crate) async fn unchanged_since(
    ctx: &AppContext,
    uid: &Uid,
    seen: &ExternalMirror,
) -> Result<Option<ExternalMirror>> {
    let (now, _etag) = get_external_mirror(ctx.latest_backend().as_ref(), &ctx.cipher, uid, &seen.id).await?;
    Ok(now.filter(|now| seen.still_ordered_by(now)))
}

/// Every mirror configured for this repo. Mirror count per repo is
/// operator-curated and expected to stay small, so this fans out a tiny GET
/// per mirror on every call rather than maintaining a cache — same
/// tradeoff a small, operator-managed list makes worthwhile.
pub async fn list_external_mirrors(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<Vec<ExternalMirror>> {
    Ok(list_external_mirrors_with_etags(backend, cipher, uid)
        .await?
        .into_iter()
        .map(|(mirror, _etag)| mirror)
        .collect())
}

/// Same as [`list_external_mirrors`], but keeps each mirror's etag —
/// `webui::repo_settings::mirrors`' edit form needs it as the CAS guard for
/// `edit_mirror`, but nothing on the sync path (`crate::engine::sync_repo_mirrors`)
/// ever writes through this listing, so that one stays on the etag-free
/// variant instead of threading an unused value through its whole call
/// chain.
pub async fn list_external_mirrors_with_etags(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
) -> Result<Vec<(ExternalMirror, String)>> {
    let collection = mirrors_collection(uid);
    let ids = collection.list_names(backend).await?;
    let mut mirrors = Vec::with_capacity(ids.len());
    // `list_names` walks the whole prefix, so it also names what lives under
    // each mirror (`<id>/mr-links/…`, `<id>/pending-deletions/…`): read as a
    // mirror, such an entry is a blank one, and the bookkeeping s3db keeps
    // for a deleted entry there (`<id>/pending-deletions/.deleted/…`) isn't
    // even a valid name, which failed the whole listing.
    for id in ids.iter().filter(|id| !id.contains('/')) {
        if let (Some(mirror), Some(etag)) = collection.get::<ExternalMirror>(backend, cipher, id).await? {
            mirrors.push((mirror, etag));
        }
    }
    mirrors.sort_by(|(a, _), (b, _)| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    Ok(mirrors)
}

/// Deletes the mirror's own record, stored token included.
///
/// # Errors
///
/// The mirror is still configured, and a sync may still use its token.
pub async fn delete_external_mirror(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, mirror_id: &str) -> Result<()> {
    mirrors_collection(uid)
        .delete(backend, cipher, mirror_id)
        .await
        .context("couldn't delete the mirror, it is still configured")?;
    Ok(())
}

/// Links one local `gitquarry_core::storage::merge_requests::MergeRequestMeta`
/// to its counterpart on `mirror_id`'s external forge — Track B, keyed by
/// `local_number` (scoped under one remote of one specific mirror, not the
/// whole repo: a repo can have several `ExternalMirror`s, each with
/// independent, unrelated MR sync, and a number of one remote names another
/// merge request, or none, on the next one).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ExternalPrLink {
    #[serde(default)]
    pub local_number: u64,
    #[serde(default)]
    pub external_number: u64,
    /// Inbound anti-loop dedup: a remote comment id already imported once
    /// never gets imported again, even if a later `list_comments` still
    /// reports it (`docs/external-mirror-concept.md` §2.7, the MR-export
    /// track; a section named "Comentarios hacia adentro" was planned but
    /// never split out).
    #[serde(default)]
    pub synced_remote_comment_ids: std::collections::BTreeSet<u64>,
    /// Outbound anti-loop dedup — **not in the original design doc**: a
    /// local comment's `origin.is_none()` alone only says "this is mine to
    /// export", it never stops the same local comment from being exported
    /// again on the next tick (nothing about exporting it changes `origin`,
    /// nor should it — it's still genuinely local). Keyed by
    /// `storage::merge_requests::list_mr_comments_with_keys`' own per-comment
    /// key, the only stable per-comment identity this codebase has.
    #[serde(default)]
    pub synced_local_comment_keys: std::collections::BTreeSet<String>,
    /// The provider's own MR `updated_at` as of the last successful sync —
    /// both this mirror's `list_merge_requests(since)` cursor for future
    /// ticks, and the last-write-wins baseline for the title/description/
    /// open-closed field sync.
    #[serde(default)]
    pub remote_updated_cursor: String,
}

fn mr_links_collection(uid: &Uid, remote_key: &str) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/mirrors/{remote_key}/mr-links")).without_history()
}

/// `remote_key` is [`ExternalMirror::remote_key`], here and in the functions
/// below: the bare id of a mirror whose URL changed names its first remote.
pub async fn get_mr_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
    local_number: u64,
) -> Result<(Option<ExternalPrLink>, Option<String>)> {
    mr_links_collection(uid, remote_key)
        .get(backend, cipher, &local_number.to_string())
        .await
}

pub async fn put_mr_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
    link: &ExternalPrLink,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    mr_links_collection(uid, remote_key)
        .put(backend, cipher, &link.local_number.to_string(), link, expected_etag)
        .await
}

/// CAS get/modify/put retry loop over one MR link — the write half of a
/// [`crate::mr_sync`] pass, which accumulates anti-loop bookkeeping
/// (`synced_local_comment_keys`, `synced_remote_comment_ids`, the cursor)
/// as it goes and has to land *all* of it or export the same comments
/// again on the next tick.
///
/// A plain [`put_mr_link`] with the etag read at the start of that pass
/// dropped the whole set on a conflict, silently: the caller unwrapped the
/// `Result` and threw the `Cas` away. Re-reading and re-applying is also
/// the only correct merge here — every field this touches is either a set
/// insertion or a monotonic cursor, so applying it to whatever landed
/// meanwhile loses nothing.
pub async fn merge_mr_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
    local_number: u64,
    apply: impl Fn(&mut ExternalPrLink),
) -> Result<()> {
    let collection = mr_links_collection(uid, remote_key);
    let key = local_number.to_string();
    for attempt in 1..=UPDATE_MAX_RETRIES {
        let (link, etag) = collection.get::<ExternalPrLink>(backend, cipher, &key).await?;
        let Some(mut link) = link else {
            bail!("no such MR link: #{local_number} on mirror {remote_key}");
        };
        apply(&mut link);
        match collection.put(backend, cipher, &key, &link, etag.as_deref()).await? {
            Cas::Ok => return Ok(()),
            Cas::Conflict if attempt < UPDATE_MAX_RETRIES => {
                gitquarry_core::storage::cas_retry_backoff(attempt).await;
                continue;
            }
            Cas::Conflict => break,
        }
    }
    bail!(
        "too many CAS conflicts updating MR link #{local_number} on mirror '{remote_key}' (giving up after {UPDATE_MAX_RETRIES} attempts)"
    )
}

/// Every MR link to this one remote. Link count follows MR count on a
/// mirrored repo — small enough in practice for the same "fan out a tiny
/// GET per entry" tradeoff [`list_external_mirrors`] already makes.
pub async fn list_mr_links(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    remote_key: &str,
) -> Result<Vec<ExternalPrLink>> {
    let collection = mr_links_collection(uid, remote_key);
    let ids = collection.list_names(backend).await?;
    let mut links = Vec::with_capacity(ids.len());
    for id in ids {
        if let (Some(link), _) = collection.get::<ExternalPrLink>(backend, cipher, &id).await? {
            links.push(link);
        }
    }
    Ok(links)
}

/// CAS get/modify/put retry loop that records `sha` as the last-synced sha
/// for `ref_name` and marks it [`RefSyncStatus::InSync`]. For one ref on its
/// own: a sync writes all of its refs together (`ref_state::RefChanges`).
pub async fn update_last_synced(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
    ref_name: &str,
    sha: &str,
) -> Result<()> {
    update_mirror(backend, cipher, uid, mirror_id, ref_name, |mirror| {
        mirror.ref_status.insert(ref_name.to_string(), RefSyncStatus::InSync);
        mirror.ref_status_reasons.remove(ref_name);
        mirror.last_synced.insert(ref_name.to_string(), sha.to_string());
    })
    .await
}

/// Same CAS-retry shape as [`update_last_synced`], but only touches
/// `ref_status` — used when a ref diverges or a sync attempt errors, where
/// `last_synced` must be left exactly as it was (the last known-good sha,
/// never overwritten by a failed or skipped attempt). Drops any reason the
/// ref had; [`set_ref_status_with_reason`] writes one with the status.
pub async fn set_ref_status(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
    ref_name: &str,
    status: RefSyncStatus,
) -> Result<()> {
    set_ref_status_with_reason(backend, cipher, uid, mirror_id, ref_name, status, None).await
}

/// [`set_ref_status`] that stores `reason` in the same write, so a reason in
/// [`ExternalMirror::ref_status_reasons`] always explains the status it was
/// written with: `None` clears whatever reason the ref had before.
pub async fn set_ref_status_with_reason(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
    ref_name: &str,
    status: RefSyncStatus,
    reason: Option<RefStatusReason>,
) -> Result<()> {
    update_mirror(backend, cipher, uid, mirror_id, ref_name, move |mirror| {
        let status = stored_status(mirror, &status);
        mirror.ref_status.insert(ref_name.to_string(), status);
        match reason {
            Some(reason) => mirror.ref_status_reasons.insert(ref_name.to_string(), reason),
            None => mirror.ref_status_reasons.remove(ref_name),
        };
    })
    .await
}

/// `status` as it may be stored on `mirror`: the redaction and cap
/// [`set_mirror_error`] applies one level up, for the same reason. A per-ref
/// error carries the far side's own text too.
pub(crate) fn stored_status(mirror: &ExternalMirror, status: &RefSyncStatus) -> RefSyncStatus {
    match status {
        RefSyncStatus::Error(msg) => RefSyncStatus::Error(cap_error(&crate::git_remote::redact_secrets(
            msg,
            &[mirror.token.expose()],
        ))),
        RefSyncStatus::InSync | RefSyncStatus::Diverged => status.clone(),
    }
}

/// One more failed attempt at opening local MR `local_number` on the
/// external side, kept so the cap on [`ExternalMirror::mr_export_failures`]
/// can bite. Written as [`update_same_remote`] does.
pub(crate) async fn record_mr_export_failure(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    seen: &ExternalMirror,
    local_number: u64,
) -> Result<()> {
    update_same_remote(backend, cipher, uid, seen, &format!("MR #{local_number}"), |mirror| {
        *mirror.mr_export_failures.entry(local_number).or_default() += 1;
    })
    .await
}

/// See [`ExternalMirror::mr_discovery_cursor`]. Written as
/// [`update_same_remote`] does.
pub(crate) async fn set_mr_discovery_cursor(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    seen: &ExternalMirror,
    cursor: &str,
) -> Result<()> {
    update_same_remote(backend, cipher, uid, seen, "MR discovery cursor", |mirror| {
        mirror.mr_discovery_cursor = cursor.to_string();
    })
    .await
}

/// Records (`Some`) or clears (`None`) [`ExternalMirror::last_error`] —
/// same CAS-retry shape as [`update_mirror`], one level up: this is the
/// whole mirror's outcome, not one ref's.
///
/// `error` never reaches storage with a credential in it: every URL's
/// userinfo and every literal occurrence of the mirror's own stored token
/// are redacted first. This is the boundary where the text stops being a
/// transient log line and becomes bucket state rendered back into the
/// settings tab, so it holds even for a caller that didn't redact.
pub async fn set_mirror_error(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
    error: Option<String>,
) -> Result<()> {
    update_mirror_if(backend, cipher, uid, mirror_id, "error state", |mirror| {
        Ok(set_outcome(mirror, error.as_deref(), None))
    })
    .await
}

/// [`set_mirror_error`] for a run of `seen`, with the
/// [`ExternalMirror::last_notice`] that says `error` is no failure; `None` for
/// one that is.
///
/// Once the mirror stands for another remote only
/// [`SyncNotice::MirrorChanged`] is stored: any other outcome is of the one the
/// run was at.
///
/// # Errors
///
/// No such mirror, a bucket error, or a record that other writers kept
/// changing.
pub(crate) async fn set_run_outcome(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    seen: &ExternalMirror,
    error: Option<&str>,
    notice: Option<&SyncNotice>,
) -> Result<()> {
    let of_any_remote = notice == Some(&SyncNotice::MirrorChanged);
    update_mirror_if(backend, cipher, uid, &seen.id, "error state", |mirror| {
        Ok((of_any_remote || seen.same_remote(mirror)) && set_outcome(mirror, error, notice))
    })
    .await
}

/// Whether that changed `mirror`.
fn set_outcome(mirror: &mut ExternalMirror, error: Option<&str>, notice: Option<&SyncNotice>) -> bool {
    let error = error.map(|e| cap_error(&crate::git_remote::redact_secrets(e, &[mirror.token.expose()])));
    if mirror.last_error == error && mirror.last_notice.as_ref() == notice {
        return false;
    }
    mirror.last_error = error;
    mirror.last_notice = notice.cloned();
    true
}

/// `what` only names the touched entry in the give-up error.
pub(crate) async fn update_mirror(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
    what: &str,
    apply: impl Fn(&mut ExternalMirror),
) -> Result<()> {
    update_mirror_if(backend, cipher, uid, mirror_id, what, |mirror| {
        apply(mirror);
        Ok(true)
    })
    .await
}

/// [`update_mirror`] for what a run of `seen` learnt from its remote: writes
/// nothing once the mirror stands for another one.
pub(crate) async fn update_same_remote(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    seen: &ExternalMirror,
    what: &str,
    apply: impl Fn(&mut ExternalMirror),
) -> Result<()> {
    update_mirror_if(backend, cipher, uid, &seen.id, what, |mirror| {
        let same = seen.same_remote(mirror);
        if same {
            apply(mirror);
        }
        Ok(same)
    })
    .await
}

/// [`update_mirror`] that writes nothing when `apply` answers `false`. `apply`
/// runs again, on a fresh copy, after each conflict.
pub(crate) async fn update_mirror_if(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
    what: &str,
    mut apply: impl FnMut(&mut ExternalMirror) -> Result<bool>,
) -> Result<()> {
    let collection = mirrors_collection(uid);
    for attempt in 1..=UPDATE_MAX_RETRIES {
        let (mirror, etag) = collection.get::<ExternalMirror>(backend, cipher, mirror_id).await?;
        let Some(mut mirror) = mirror else {
            bail!("no such external mirror: {mirror_id}");
        };
        if !apply(&mut mirror)? {
            return Ok(());
        }
        match collection
            .put(backend, cipher, mirror_id, &mirror, etag.as_deref())
            .await?
        {
            Cas::Ok => return Ok(()),
            Cas::Conflict if attempt < UPDATE_MAX_RETRIES => {
                gitquarry_core::storage::cas_retry_backoff(attempt).await;
                continue;
            }
            Cas::Conflict => break,
        }
    }
    bail!("too many CAS conflicts updating mirror '{mirror_id}' {what} (giving up after {UPDATE_MAX_RETRIES} attempts)")
}
