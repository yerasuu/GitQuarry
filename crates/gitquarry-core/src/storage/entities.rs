//! Type definitions only — [`ServerSettings`], [`Visibility`] (with its two
//! tier predicates), [`OwnerRef`], [`RepoConfig`] — plus [`RepoConfig`]'s own `#[derive(Entity)]` storage
//! shape (collection prefix, key field). Business logic (CRUD wrappers,
//! repo-name/owner/visible indexes) lives in [`super::settings`], which
//! re-exports everything here so existing `crate::storage::settings::RepoConfig`-
//! style paths keep working.
//!
//! `RepoConfig`'s own repo-name index stays hand-rolled in `settings.rs`
//! rather than a `#[entity(index)]` on `full_name`: the generated
//! `find_by_full_name` would fetch the whole `RepoConfig` on every resolve,
//! but the hottest path here (`resolve_repo_name`, called on every repo
//! lookup) only ever needs the uid — the derive's one-size index shape
//! would double the read cost of that path.

use super::uid::Uid;
use s3db::Entity;
use serde::{Deserialize, Serialize};

/// Server config (binds, mirrors dir) editable from the web UI and persisted
/// in the bucket itself. All fields are optional: if not set, the server
/// uses its hardcoded defaults or whatever was passed via CLI.
#[derive(Default, Serialize, Deserialize, Clone)]
pub struct ServerSettings {
    #[serde(default)]
    pub web_bind: Option<String>,
    #[serde(default)]
    pub ssh_bind: Option<String>,
    #[serde(default)]
    pub mirrors_dir: Option<String>,
    /// `crate::mirror::gc::parse_age` syntax (`"3d"`, `"12h"`, ...).
    #[serde(default)]
    pub mirrors_max_age: Option<String>,
    /// `crate::mirror::gc::parse_size` syntax (`"5G"`, `"512M"`, ...).
    #[serde(default)]
    pub mirrors_max_size: Option<String>,
    /// `crate::mirror::gc::parse_size` syntax (`"1G"`, ...). A mirror at or
    /// above this size is exempt from age-based eviction — re-deriving a
    /// large mirror from the bucket is real decrypt-and-reconstruct work,
    /// so going untouched for a while shouldn't throw it away for free. It
    /// still fully participates in the size-based pass, so
    /// `mirrors_max_size` is never bypassed.
    #[serde(default)]
    pub mirrors_large_repo_threshold: Option<String>,
    /// OIDC login for the web UI (admin pages + reading `private` repos as a
    /// matching [`crate::auth::entities::User`]). All four fields are required
    /// together — see [`gitquarry_auth_crypto::oidc::discover`] — or OIDC stays off and
    /// admin pages stay exactly as open as they are without this configured.
    #[serde(default)]
    pub oidc_issuer_url: Option<String>,
    #[serde(default)]
    pub oidc_client_id: Option<String>,
    #[serde(default)]
    pub oidc_client_secret: Option<String>,
    /// Public base URL the browser/IdP redirect back to (can differ from
    /// `--web-bind` behind a reverse proxy). The actual `redirect_uri`
    /// registered with the IdP is `{this}/_callback`.
    #[serde(default)]
    pub oidc_redirect_base_url: Option<String>,
    /// Extra hosts an external mirror (`gitquarry-mirror-external`) may
    /// point at, beyond the ones every build already allows — exact names
    /// or `*.` patterns.
    ///
    /// *Additional*, never a replacement: the public host of each forge
    /// this build has a client for is always allowed
    /// (`gitquarry_forge_clients::PUBLIC_FORGE_HOSTS`, unioned in by
    /// `gitquarry_mirror_external::validate::effective_allowed_hosts`), so a
    /// stock instance mirrors to GitHub/GitLab/Codeberg with nothing to
    /// configure and this field only ever names a self-hosted forge the
    /// instance also trusts.
    ///
    /// What it's for: mirroring makes *the server* open connections to a
    /// host chosen by whoever configures the mirror, from the server's own
    /// network position. Everything outside the built-in set plus this list
    /// is refused — which is what keeps that from reaching an internal
    /// address. Matching is on the name, never on a resolved address: the
    /// ref sync shells out to `git`, which resolves inside its own process,
    /// so an address check would be a TOCTOU with DNS rebinding behind it.
    #[serde(default, alias = "mirror_allowed_hosts")]
    pub mirror_extra_hosts: Vec<String>,
    /// Where scheduled backups go — `bucket:<name>` (a section of the local
    /// `gitquarry.toml`), `path:/abs/dir`, or `self`. Parsed by
    /// [`crate::backup::dest::Dest::parse`]; never credentials, since this
    /// object lives inside the very bucket being backed up (see that
    /// module's own doc comment).
    #[serde(default)]
    pub backup_dest: Option<String>,
    /// Whether the periodic backup job runs at all. Off by default: a
    /// backup writes to somewhere an operator hasn't necessarily chosen yet,
    /// so it starts only once someone says so.
    #[serde(default)]
    pub backup_enabled: bool,
    /// `crate::mirror::gc::parse_age` syntax (`"24h"`, `"7d"`, ...), same as
    /// [`Self::mirrors_max_age`]. `None` uses
    /// `crate::backup::schedule::DEFAULT_INTERVAL`.
    #[serde(default)]
    pub backup_interval: Option<String>,
    /// Per-class opt-outs. `None` means "whatever
    /// [`crate::backup::inventory::Selection::default`] says", which is
    /// everything except the derived classes — so an instance that never
    /// touches these gets a sensible backup, and a `false` here is always a
    /// deliberate choice someone made.
    #[serde(default)]
    pub backup_include_git: Option<bool>,
    #[serde(default)]
    pub backup_include_lfs: Option<bool>,
    #[serde(default)]
    pub backup_include_releases: Option<bool>,
    #[serde(default)]
    pub backup_include_avatars: Option<bool>,
    #[serde(default)]
    pub backup_include_entities: Option<bool>,
    #[serde(default)]
    pub backup_include_audit: Option<bool>,
    /// Caches and rebuildable indexes (`search-index/`, `commit-sig/`, the
    /// four indexes `backfill-repo-index` repopulates). Off unless set: a
    /// restore pairs with that command plus a re-index instead, which is
    /// much cheaper than carrying one cache object per commit on every run.
    #[serde(default)]
    pub backup_include_derived: Option<bool>,
    /// Whether each run also takes a re-sealed snapshot
    /// (`crate::backup::snapshot`) of the mutable config set. `None` means
    /// yes: it's the only half of the backup that keeps *history*, and it's
    /// small.
    #[serde(default)]
    pub backup_snapshot: Option<bool>,
    /// Whether that snapshot also carries git data, LFS objects and release
    /// files (each still subject to its `backup_include_*` switch). `None`
    /// means no: every snapshot re-seals a full copy of them under its own
    /// id, so with this on a backup grows by the whole blob set per kept
    /// snapshot, while the replica keeps each of these immutable objects
    /// once.
    #[serde(default)]
    pub backup_snapshot_blobs: Option<bool>,
    /// How many snapshots to keep. `None` keeps every one — deleting a
    /// snapshot destroys the only copy of what the live data used to be, so
    /// it doesn't happen unless an operator asks for it.
    #[serde(default)]
    pub backup_keep: Option<u32>,
    /// How many months of `.conf/audit/` to keep at the destination. `None`
    /// keeps all of them. The audit trail is the one class that grows without
    /// bound, which is why it gets a retention knob the other classes don't.
    #[serde(default)]
    pub backup_audit_keep_months: Option<u32>,
    /// How long a key deleted at the source survives at the replica before
    /// the (opt-in) prune pass removes it. `None` disables that pass
    /// entirely, which is the default: never propagating a deletion is what
    /// makes an accidental purge recoverable from the backup at all.
    #[serde(default)]
    pub backup_delete_grace_days: Option<u32>,
    /// Concurrent object copies per run. `None` uses
    /// `crate::backup::replica::DEFAULT_CONCURRENCY`.
    #[serde(default)]
    pub backup_concurrency: Option<u32>,
    /// The footer's "source" link — either an absolute `http(s)://` URL, or
    /// a `namespace/name` repo already hosted on this instance (rendered as
    /// `/namespace/name`). `None` hides the link entirely rather than
    /// guessing at one: this project's own repo layout (a fork's included)
    /// varies too much per deployment to default to anything real.
    #[serde(default)]
    pub source_link: Option<String>,
    /// The URL people reach this instance at (`https://git.example.com`).
    /// Passkeys are bound to its host (the WebAuthn relying-party id) and
    /// signed for its origin, so they stay off until this is set: deriving
    /// either from a request's own `Host` header would let any name the
    /// server answers to mint credentials for itself.
    #[serde(default)]
    pub public_url: Option<String>,
}

impl std::fmt::Debug for ServerSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive on purpose: a new field has to be judged here for whether it may be printed.
        let Self {
            web_bind,
            ssh_bind,
            mirrors_dir,
            mirrors_max_age,
            mirrors_max_size,
            mirrors_large_repo_threshold,
            oidc_issuer_url,
            oidc_client_id,
            oidc_client_secret,
            oidc_redirect_base_url,
            mirror_extra_hosts,
            backup_dest,
            backup_enabled,
            backup_interval,
            backup_include_git,
            backup_include_lfs,
            backup_include_releases,
            backup_include_avatars,
            backup_include_entities,
            backup_include_audit,
            backup_include_derived,
            backup_snapshot,
            backup_snapshot_blobs,
            backup_keep,
            backup_audit_keep_months,
            backup_delete_grace_days,
            backup_concurrency,
            source_link,
            public_url,
        } = self;
        f.debug_struct("ServerSettings")
            .field("web_bind", web_bind)
            .field("ssh_bind", ssh_bind)
            .field("mirrors_dir", mirrors_dir)
            .field("mirrors_max_age", mirrors_max_age)
            .field("mirrors_max_size", mirrors_max_size)
            .field("mirrors_large_repo_threshold", mirrors_large_repo_threshold)
            .field("oidc_issuer_url", oidc_issuer_url)
            .field("oidc_client_id", oidc_client_id)
            .field("oidc_client_secret", &oidc_client_secret.as_ref().map(|_| "***"))
            .field("oidc_redirect_base_url", oidc_redirect_base_url)
            .field("mirror_extra_hosts", mirror_extra_hosts)
            .field("backup_dest", backup_dest)
            .field("backup_enabled", backup_enabled)
            .field("backup_interval", backup_interval)
            .field("backup_include_git", backup_include_git)
            .field("backup_include_lfs", backup_include_lfs)
            .field("backup_include_releases", backup_include_releases)
            .field("backup_include_avatars", backup_include_avatars)
            .field("backup_include_entities", backup_include_entities)
            .field("backup_include_audit", backup_include_audit)
            .field("backup_include_derived", backup_include_derived)
            .field("backup_snapshot", backup_snapshot)
            .field("backup_snapshot_blobs", backup_snapshot_blobs)
            .field("backup_keep", backup_keep)
            .field("backup_audit_keep_months", backup_audit_keep_months)
            .field("backup_delete_grace_days", backup_delete_grace_days)
            .field("backup_concurrency", backup_concurrency)
            .field("source_link", source_link)
            .field("public_url", public_url)
            .finish()
    }
}

/// Pijul-Nest/Forgejo-style repo visibility. The two git protocol
/// transports (`crate::git::ssh`, `crate::git::http`) are untouched by any
/// of this — both already require an explicit per-repo
/// [`crate::auth::entities::Permission`] grant regardless of tier, so they're
/// already gated in the sense that matters there, with one asymmetry:
/// `ssh://` can't have a fully anonymous caller (opening a connection at
/// all needs a pubkey that resolves to a user), while `crate::git::http`
/// explicitly allows reading a `Public` or `Unlisted` repo (`info/refs`/
/// upload-pack, never a push) with no credentials at all — the same "public
/// repo clones with no login" behavior a browser gets on the web UI. What
/// differs by tier is only the web browsing UI (which has a login, unlike a
/// bare `ssh://` connection) and what gets listed:
/// - `Public`: no gate anywhere.
/// - `Limited`: on the web, visible to any logged-in user regardless of
///   whether they have a specific grant on this repo, hidden from anonymous
///   requests and the anonymous index.
/// - `Private`: on the web, visible only via `effective_permission_for_user`/
///   `is_admin`, same as before `Limited` existed.
/// - `Unlisted`: read like `Public` by anyone who has the URL, listed like
///   `Private`: kept out of `.conf/index/repo-visible`, the index, search,
///   other people's profiles and group pages, public favorites, and
///   federation (which only ever exposes `Public`). Not a secret, since a
///   repo path is guessable; it only keeps a repo from being advertised.
///
/// Stored lowercase in `RepoConfig`. A version that predates a variant
/// fails to decode the whole config (`unknown variant`), which every caller
/// treats as an error, never as the `Public` default.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    #[default]
    Public,
    Limited,
    Private,
    Unlisted,
}

impl Visibility {
    /// Whether the repo belongs in `.conf/index/repo-visible` and in a
    /// listing shown to someone with no grant on it. Every write of that
    /// index goes through this, so a tier change can't leave the index and
    /// the listings disagreeing about which tiers are listed.
    pub fn is_listed(self) -> bool {
        matches!(self, Self::Public | Self::Limited)
    }

    /// Whether reading the repo (web browsing, smart-HTTP clone/fetch)
    /// needs no credentials at all. Never covers a write.
    pub fn is_readable_by_link(self) -> bool {
        matches!(self, Self::Public | Self::Unlisted)
    }

    /// The most open tier that is listed, or readable by link, only if both
    /// `self` and `other` are. `Limited` and `Unlisted` each hide what the
    /// other shows, so between them that is `Private`.
    #[must_use]
    pub fn strictest(self, other: Self) -> Self {
        match (
            self.is_listed() && other.is_listed(),
            self.is_readable_by_link() && other.is_readable_by_link(),
        ) {
            (true, true) => Self::Public,
            (true, false) => Self::Limited,
            (false, true) => Self::Unlisted,
            (false, false) => Self::Private,
        }
    }
}

/// The name it is stored and answered under.
impl std::fmt::Display for Visibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Public => "public",
            Self::Limited => "limited",
            Self::Private => "private",
            Self::Unlisted => "unlisted",
        })
    }
}

/// Who a repo belongs to — a [`crate::auth::entities::User`] or
/// [`crate::auth::entities::Group`], named by uid rather than by the
/// namespace segment of the repo's own path (those two aren't guaranteed
/// to agree: an admin can transfer ownership via `webui::repo_settings::save_conf`
/// without moving the repo). Internally tagged (`{"kind":"user","uid":"..."}`)
/// rather than untagged/adjacently-tagged: matches this codebase's plain,
/// explicit JSON style elsewhere (no serde trickery anywhere else in the tree).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "uid", rename_all = "lowercase")]
pub enum OwnerRef {
    User(Uid),
    Group(Uid),
}

/// A repo's own config (unlike [`ServerSettings`], which is global to the
/// whole bucket). Lives at `<repo>/.conf/config.json`, alongside the rest of
/// that repo's objects.
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Entity)]
// Literal duplicates `super::REPOS_PREFIX` -- `#[entity(collection = ...)]`
// needs a string literal, can't reference a const.
#[entity(collection = "repos", suffix = "/.conf/config.json", without_history)]
pub struct RepoConfig {
    /// Stable id, minted once at repo creation (`AppContext::create_repo`)
    /// — the S3 storage prefix itself is `repos/<uid>/...`. See
    /// [`crate::storage::uid::Uid`]'s doc comment for why.
    #[serde(default)]
    #[entity(key)]
    pub uid: Uid,
    /// Canonical current path (`namespace/slug`) — the repo-name index key,
    /// the ssh/http clone path segment, and the S3-prefix-adjacent name.
    /// Always [`crate::validate::sanitize_path`]-clean; free-text naming
    /// lives in `display_name` below, derived into this via
    /// `domain::repo::slugify_repo_name`. Once the physical layout is
    /// uid-keyed this is the only place a repo's path lives — renaming/
    /// moving becomes rewriting this field plus the `repo-name` index,
    /// never relocating any git data.
    #[serde(default)]
    pub full_name: String,
    /// Free-text public name shown as the repo's page heading — any
    /// characters, unlike `full_name`. `None` for a repo that predates this
    /// field: `domain::repo::backfill_slug` fills it in (from the current
    /// `full_name`'s local segment) the first time that repo is loaded by a
    /// uid-based listing, since it can't be reached by path if `full_name`
    /// itself has since become invalid under `sanitize_path`'s charset.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// The user or group this repo belongs to — a uid, not a name, so a
    /// rename of that user/group (were one ever added) couldn't strand
    /// this. Display name is resolved via `auth::access::resolve_owner_display`.
    #[serde(default)]
    pub owner: Option<OwnerRef>,
    /// Defaults to `Public`: existing repos created before this field
    /// existed must stay exactly as visible as they already were, not
    /// suddenly vanish from the index on upgrade.
    #[serde(default)]
    pub visibility: Visibility,
    /// Rejects pushes at the pre-receive hook. Repo stays readable/cloneable.
    #[serde(default)]
    pub archived: bool,
    /// Unix seconds of when `domain::repo::delete` soft-deleted this repo,
    /// `None` while live. A repo with this set is invisible everywhere (git
    /// ssh/http, `.conf/index/repo-visible`) except its own settings page,
    /// which shows a restore action instead of the normal form set —
    /// `domain::repo::restore` clears this back to `None`. Past
    /// `domain::repo::DELETE_GRACE_SECS`, the background sweep
    /// (`mirror::deleted_repo_sweep`) calls `domain::repo::purge`, which does
    /// the actual irreversible wipe this field used to trigger directly.
    #[serde(default)]
    pub deleted_at: Option<u64>,
    /// Unix seconds of when `domain::repo::purge_over` claimed this repo for
    /// its wipe, written by CAS at the etag the purge was planned against
    /// before any object goes. While set, `domain::repo::restore` refuses,
    /// so a restore racing a purge loses instead of landing on a repo whose
    /// data is about to vanish. Stays set if the wipe fails half-way; only
    /// running the purge again finishes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge_started_at: Option<u64>,
    /// Unix seconds of when this repo was created, forked, made from a
    /// template or seeded from a peer (`domain::repo::create`/`fork`/
    /// `create_from_template`, `domain::remote_fork::seed_from_remote`);
    /// nothing changes it afterwards, and a backup restore keeps the stored
    /// value. `None` for a repo that predates this field: nothing backfills
    /// it, since no stored fact says when that was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    /// Unix seconds of the last write of this config, stamped by
    /// `storage::settings::put_repo_config` on every write: settings edits
    /// as well as the bookkeeping ones (push stamp, byte counters, fork and
    /// star counts). `None` until the first write after this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    /// Unix seconds of the last successful manifest write — set by
    /// `storage::settings::touch_last_push`, called from both
    /// `mirror::hook::run_pre_receive_hook` (a real push) and
    /// `gitquarry-mirror-external`'s sync engine (a pull landing new refs):
    /// either one is "this repo's content changed", not just a human push.
    /// `None` for a repo nothing has ever pushed to. Best-effort like
    /// [`Self::pack_bytes`] — a write that loses a CAS race here just means
    /// the home page's "updated" stamp is briefly stale, never wrong in a
    /// way that matters.
    #[serde(default)]
    pub last_push: Option<u64>,
    /// Commit count for the same push [`Self::last_push`] stamps — how many
    /// new commits `git rev-list --count` found in that push's `old..new`
    /// range (or just `new` for a branch that didn't exist before). Set
    /// alongside `last_push`, same best-effort tolerance, same two callers.
    /// Purely for the home page's "N commits pushed to `<branch>`" activity
    /// line — nothing else reads it, so a stale/missing value there is the
    /// entire blast radius.
    #[serde(default)]
    pub last_push_commits: Option<u32>,
    /// Short name (`refs/heads/` stripped) of the branch [`Self::last_push`]
    /// landed on — any branch, not only the default one (the default wins
    /// when one push moves several). Stored rather than re-derived so the
    /// home page's activity line doesn't need its own `Manifest` fetch just
    /// to name it.
    #[serde(default)]
    pub last_push_branch: Option<String>,
    /// Best-effort running total of this repo's own `.pack` bytes —
    /// incremented alongside each successful pack upload
    /// (`mirror::hook::run_pre_receive_hook`), never decremented from there.
    /// Unlike [`Self::lfs_bytes`], this one *does* get corrected exactly:
    /// `gitquarry repack <repo> --apply` already computes the real on-disk
    /// pack total (`maintenance::repack::pack_stats`) to report its own
    /// before/after, and overwrites this field with that real number —
    /// drift self-heals downward the next time someone repacks. Summed with
    /// `lfs_bytes` per owner by `auth::access::quota::check`; see that
    /// module's own doc comment for why this is a soft "already over"
    /// gate, not a byte-exact ledger.
    #[serde(default)]
    pub pack_bytes: u64,
    /// Best-effort running total of this repo's own LFS object bytes —
    /// incremented once per genuinely *new* oid (`git::http`'s LFS upload
    /// handler checks `Remote::lfs_object_exists` first, so a client
    /// re-uploading a hash it already pushed elsewhere never double-counts
    /// it here). Drift comes from an upload counted before the write
    /// actually landed, or an object removed out of band;
    /// `gitquarry repos reconcile-usage --apply` sets it back to what the
    /// bucket holds (`maintenance::lfs::lfs_stats`).
    #[serde(default)]
    pub lfs_bytes: u64,
    /// Usernames who must have approved (their latest review verdict is
    /// `ReviewVerdict::Approved`) before `domain::merge_request::merge` lets
    /// an MR land — on top of, never instead of, whatever a `CODEOWNERS`
    /// file at the target branch's root additionally requires for the
    /// specific paths an MR touches (see
    /// `domain::merge_request::missing_required_reviewers`). Empty means no
    /// repo-wide requirement (the default): an MR just needs no pending
    /// `ChangesRequested`, same as before this field existed.
    #[serde(default)]
    pub required_reviewers: std::collections::BTreeSet<String>,
    /// The account each of [`Self::required_reviewers`] was when it was asked
    /// for: whoever takes the name of a deleted one can't approve in its place.
    /// A name missing here was saved before this was stored, and is whoever
    /// holds it until the list is saved again.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub required_reviewer_uids: std::collections::BTreeMap<String, Uid>,
    /// Marks this repo as available to create new repos *from* — offered
    /// at `/_new` as a "start from this template" option to anyone who can
    /// view it. Unlike `domain::repo::fork`, `domain::repo::create_from_template`
    /// (the same underlying `Remote::copy_contents_to` duplication) sets no
    /// `forked_from` link and doesn't bump `fork_count`: the new repo is
    /// its own independent history from the start, same "generated from
    /// template" distinction GitHub itself draws from a real fork. `false`
    /// by default, and always `false` on the newly-created copy — a
    /// template-derived repo isn't itself a template unless someone
    /// explicitly marks it one afterward.
    #[serde(default)]
    pub is_template: bool,
    /// Branch short names (no `refs/heads/` prefix). Enforced at the
    /// pre-receive hook: no force-push, no delete, and only an owner (repo
    /// owner / group owner / admin, though never by an admin's token) may
    /// push directly at all — see `mirror::RefActor`.
    #[serde(default)]
    pub protected_branches: std::collections::BTreeSet<String>,
    /// Same idea as `protected_branches` but for tags, and stricter: a tag
    /// is never fast-forwarded, so any move (not just a non-ancestor one)
    /// is rejected once protected, not just a delete.
    #[serde(default)]
    pub protected_tags: std::collections::BTreeSet<String>,
    /// Branch short names (no `refs/heads/` prefix, same shape as
    /// `protected_branches`, an independent set — a branch can be one,
    /// both, or neither) where every newly-pushed commit must carry a GPG
    /// signature that verifies against a registered account's own
    /// `auth::entities::User::gpg_keys` — never merely "any valid
    /// signature" (`%G?` alone can't prove *which* gitquarry account it
    /// belongs to, if any). Enforced at the pre-receive hook via
    /// `domain::commit_signature::verified_signer`, same "resolved once,
    /// cached by sha" path a commit's "verified signature (username)" badge
    /// already uses to render.
    #[serde(default)]
    pub require_signed_commits: std::collections::BTreeSet<String>,
    /// Rejects pushes at the pre-receive hook that introduce a blob over
    /// this size and not already converted to an LFS pointer client-side
    /// (`crate::mirror::gc::parse_size` syntax, e.g. `"50M"`). `None` (the
    /// default) leaves the feature off for this repo — some repos have
    /// legitimate large binaries, others don't, so this is opt-in per repo
    /// rather than a server-wide default. Enforcement itself lives in
    /// `mirror::hook`, not here.
    #[serde(default)]
    pub lfs_max_blob_size: Option<String>,
    /// Free-text labels for discovery/categorization (`rust`, `cli`, ...) —
    /// purely cosmetic, no bearing on permissions/visibility. Normalized to
    /// lowercase `[a-z0-9-]` at the settings form so a topic is always safe
    /// to drop straight into a `?q=` link without extra escaping there.
    #[serde(default)]
    pub topics: std::collections::BTreeSet<String>,
    /// Uid of the repo this one was forked from, set once at fork time (see
    /// `webui::fork`) and never edited afterward — unlike `owner`, there's no
    /// settings-form field for this, a fork's lineage isn't something to
    /// reassign after the fact. Resolving it to a display name (see
    /// `webui::repo::summary::render_summary`) fetches that repo's own live
    /// `RepoConfig`, which both recovers its current name after any number
    /// of renames and detects deletion (the fetch just comes back empty) —
    /// the fix for the dangling "forked from" link a plain name string used
    /// to leave with no existence check at all.
    #[serde(default)]
    pub forked_from: Option<Uid>,
    /// Set instead of `forked_from` when the source repo lives on a linked
    /// peer instance (federation layer 2, `docs/federation-concept.md`) —
    /// there's no local `Uid` for a repo this bucket never created. Additive
    /// field, `#[serde(default)]`: every `RepoConfig` written before this
    /// existed just deserializes with `None` here, same as any other field
    /// added over time on this struct.
    #[serde(default)]
    pub forked_from_peer: Option<PeerOrigin>,
    /// How many repos have this one as their `forked_from`. Maintained
    /// incrementally (best-effort CAS bump on the source repo each time
    /// `webui::fork` creates a new fork — see there) rather than computed by
    /// scanning every repo in the bucket on every summary-page render,
    /// which is what this replaced. Same "doesn't need to stay in sync
    /// with reality" tolerance as `User::starred`/star counts elsewhere: a
    /// lost race under concurrent forks just undercounts by one, self-heals
    /// on the next successful fork.
    #[serde(default)]
    pub fork_count: u32,
    /// How many users have this repo in their `User::starred`. Maintained
    /// incrementally (best-effort CAS bump alongside the star/unstar itself
    /// — see `auth::web::favorites`) rather than computed by scanning every user
    /// on every repo-list/profile/summary render, which is what this
    /// replaced. Same "doesn't need to stay in sync with reality" tolerance
    /// as `fork_count`: a lost race under concurrent star/unstar just drifts
    /// by one, self-heals on the next successful toggle.
    #[serde(default)]
    pub star_count: u32,
    /// How many users have this repo in their `User::watched`. Same
    /// incremental-best-effort maintenance as `star_count` — see
    /// `domain::repo::toggle_watch`.
    #[serde(default)]
    pub watcher_count: u32,
    /// The repo's dominant language by byte count, cached here rather than
    /// computed live on every index-page load (that would mean a full tree
    /// walk — `git::browse::language_stats` — for every visible repo, every
    /// time anyone loads `/`, unlike the summary page's own call which only
    /// ever runs for the one repo being viewed). `None` until the repo's
    /// next push: best-effort, updated detached after a successful
    /// `receive-pack` (`git::ssh`/`git::http`) alongside the mirror re-sync
    /// already happening there, same "never blocks the push response, a
    /// lost race just waits for the next push" tolerance `star_count`/
    /// `watcher_count`/`fork_count` above already have.
    #[serde(default)]
    pub primary_language: Option<String>,
    /// This repo's issue-label vocabulary — a small, whole-repo list edited
    /// via the settings page (`webui::repo_settings::labels`), same
    /// full-replace-on-save UX as `topics`. Unlike `topics` (a bare
    /// `BTreeSet<String>`), a label also carries a color, so it's a `Vec` of
    /// its own small struct rather than reusing that shape.
    #[serde(default)]
    pub labels: Vec<Label>,
    /// The repo's issue workflow, in display order, edited via
    /// `webui::repo_settings::workflow`. Empty means the repo never edited
    /// it and uses [`gitquarry_wire::tracker::default_workflow_states`]; a
    /// saved list always holds at least one terminal and one non-terminal
    /// state, so it is never empty. Not written while empty, so a repo that
    /// never customized it stays exactly what an older release wrote.
    /// Read it through [`RepoConfig::effective_workflow_states`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workflow_states: Vec<WorkflowState>,
    /// The priorities an issue can carry, highest first, edited via
    /// `webui::repo_settings::issue_fields`. Same empty-means-default and
    /// not-written-while-empty discipline as [`Self::workflow_states`]
    /// ([`gitquarry_wire::tracker::default_issue_priorities`]); read it
    /// through [`RepoConfig::effective_issue_priorities`]. A release without
    /// this field reads a config that has it fine, but drops it on its next
    /// write of the config, which puts the repo back on the defaults.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issue_priorities: Vec<IssueChoice>,
    /// As [`Self::issue_priorities`], for issue kinds (order is display
    /// order only); defaults are [`gitquarry_wire::tracker::default_issue_kinds`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issue_kinds: Vec<IssueChoice>,
    /// Which merges close the issues a merged MR's text names (`closes #N`),
    /// applied by `domain::merge_request::merge`. Not written while it is the
    /// default, so a repo that never chose stays what an older release wrote;
    /// a release without this field reads a config that has it fine, but
    /// drops it on its next write of the config, which puts the repo back on
    /// [`CloseIssuesOn::DefaultBranch`].
    #[serde(default, skip_serializing_if = "CloseIssuesOn::is_default_branch")]
    pub close_issues_on: CloseIssuesOn,
}

/// kb #168: the default follows GitHub, where a merge into a feature or
/// release branch leaves the issue open until the work reaches the default
/// branch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseIssuesOn {
    #[default]
    DefaultBranch,
    AnyBranch,
}

impl CloseIssuesOn {
    pub fn is_default_branch(&self) -> bool {
        *self == Self::DefaultBranch
    }

    /// `default_ref` is `Manifest::head` before the merge; a repo with none
    /// has no default branch for a merge to reach, so nothing closes under
    /// [`Self::DefaultBranch`].
    pub fn closes_on(self, target_ref: &str, default_ref: Option<&str>) -> bool {
        match self {
            Self::AnyBranch => true,
            Self::DefaultBranch => default_ref == Some(target_ref),
        }
    }
}

impl RepoConfig {
    pub fn effective_workflow_states(&self) -> std::borrow::Cow<'_, [WorkflowState]> {
        if self.workflow_states.is_empty() {
            std::borrow::Cow::Owned(gitquarry_wire::tracker::default_workflow_states())
        } else {
            std::borrow::Cow::Borrowed(&self.workflow_states)
        }
    }

    pub fn effective_issue_priorities(&self) -> std::borrow::Cow<'_, [IssueChoice]> {
        if self.issue_priorities.is_empty() {
            std::borrow::Cow::Owned(gitquarry_wire::tracker::default_issue_priorities())
        } else {
            std::borrow::Cow::Borrowed(&self.issue_priorities)
        }
    }

    pub fn effective_issue_kinds(&self) -> std::borrow::Cow<'_, [IssueChoice]> {
        if self.issue_kinds.is_empty() {
            std::borrow::Cow::Owned(gitquarry_wire::tracker::default_issue_kinds())
        } else {
            std::borrow::Cow::Borrowed(&self.issue_kinds)
        }
    }
}

pub use gitquarry_wire::tracker::{IssueChoice, WorkflowState};

/// One entry in a repo's issue-label vocabulary. `color` is always
/// `#rrggbb` (validated by `validate::validate_hex_color` at the settings
/// form) so it can be dropped straight into a label pill's
/// `style="background:..."` without further checking there.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct Label {
    pub name: String,
    pub color: String,
}

/// Where a peer-forked repo came from — the peer's `Peer::name` (not its
/// `web_base_url`: the peer might get re-linked at a different URL later,
/// the name is the stable label) plus the repo's full name on that peer at
/// fork time. Display-only, same as a plain `forked_from` link: never
/// re-resolved live, never a basis for any permission decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerOrigin {
    pub peer: String,
    pub repo: String,
}
