//! Which class every object in the bucket belongs to — the one place that
//! knows what a whole-instance backup has to carry, so a new collection
//! can't silently stop being backed up somewhere else in the tree.
//!
//! Classification is by key *shape*, not by a hand-maintained list of every
//! `Collection` in the workspace: a list like that goes stale the moment
//! someone adds a per-repo collection and forgets this file, and the failure
//! mode is silent (the object just never gets copied). Matching on the shape
//! means a new key under an already-known prefix lands in the right class
//! for free, and anything genuinely new lands in [`Class::Unknown`] — which
//! is **copied and reported**, never skipped. Fail-safe in the direction
//! that loses no data: an operator sees "N objects of unknown class" in the
//! run report and can come classify them, instead of discovering at restore
//! time that a whole feature's data was never in the backup.

/// What a key is, for backup purposes. Order of the variants is meaningless;
/// what matters is [`classify`]'s ordering of the checks that produce them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Class {
    /// `.conf/encryption.json` — the salt plus the wrapped data key
    /// (`s3db::bootstrap`). Not a normal class: it's the *ordered
    /// prerequisite* of a replica copy. It must be the first object written
    /// to a virgin destination, because `s3db::encryption_conf::
    /// ensure_safe_to_initialize` refuses to bootstrap a fresh encryption
    /// config into a bucket that already has objects in it — write it last
    /// and the destination is bricked. Copied verbatim, unlike everything
    /// else: it's the one object that isn't sealed under the data key,
    /// because it's what holds that key.
    Bootstrap,
    /// `refs.json`, the pack catalog `packs.json` and `objects/pack/*` — a
    /// repo's git data. Retired packs stay under `objects/pack/` (the
    /// catalog marks them, `storage::remote::PackCatalog::retired`) and are
    /// carried like live ones: a restore of an older `refs.json` may need
    /// them.
    Git,
    /// `lfs/<oid>` and `gitquarry-artifacts`' `artifacts/blobs/<sha256>` —
    /// content-addressed, so never rewritten. Artifact blobs share the LFS
    /// toggle rather than getting a class of their own because they are the
    /// same kind of object (large, sha256-named, deduplicated, referenced
    /// from small mutable metadata elsewhere) and a class of its own would
    /// mean a new `Selection` field and `backup_include_*` setting.
    Lfs,
    /// `releases/<tag>/**` — assets immutable under a fixed tag, `meta.json`
    /// mutable — and `release-trash/*` (`storage::remote::TrashedRelease`),
    /// whose records name assets kept under `releases/`, so the two travel
    /// together under one toggle.
    Releases,
    /// Top-level `avatars/` (see `app::AppContext::avatar_remote`) — a
    /// sibling of `repos/`, not nested under any repo.
    Avatars,
    /// Small mutable JSON: server settings, host/signing keys, users,
    /// groups, PATs, repo configs, MR threads, mirror configs, webhooks, artifact
    /// package metadata (`artifacts/pkg/**`), artifact quota
    /// accounting (`artifacts/quota/**`), and every index with no
    /// rebuild path (see [`classify_index`]).
    Entities,
    /// `.conf/audit/<month>/*` — append-only and unbounded, which is why it
    /// gets its own retention instead of the replica's never-prune rule —
    /// and each API token's copy of its own events,
    /// `.conf/index/pat-audit/<token_uid>/*` (`storage::token_audit`), which
    /// that retention does not reach: revoking the token archives it.
    Audit,
    /// Caches and indexes that can be regenerated from the classes above:
    /// per-repo search and issue indexes, the commit-signature cache, and
    /// the four indexes `gitquarry backfill-repo-index` repopulates. Skippable by
    /// configuration — the two that actually cost anything at scale are
    /// `search-index/` (per repo, grows with the tree) and `commit-sig/`
    /// (one object per commit ever verified).
    Derived,
    /// Transient or self-referential: s3db's own transaction/WAL keys,
    /// snapshot leases, `/_api/v1` idempotency keys, webhook deliveries and
    /// their queues, and the backup system's own output. Copying these
    /// would at best be pointless and at worst make a backup back up its
    /// own previous backups.
    Never,
    /// Matched nothing. Copied anyway and counted in the run report — see
    /// this module's own doc comment for why that's the safe direction.
    Unknown,
}

impl Class {
    /// Every class that can actually appear in a run report, in a stable
    /// order the settings page renders in. [`Class::Never`] is left out:
    /// nothing is ever copied under it, so a report row for it would always
    /// read zero.
    pub const REPORTABLE: [Class; 8] = [
        Class::Bootstrap,
        Class::Git,
        Class::Lfs,
        Class::Releases,
        Class::Avatars,
        Class::Entities,
        Class::Audit,
        Class::Derived,
    ];

    /// Stable machine name — the key a [`crate::backup::report::BackupRun`]'s
    /// per-class counters are stored under, so it must not change once
    /// written: a rename would orphan every stored report's counters.
    pub fn label(self) -> &'static str {
        match self {
            Class::Bootstrap => "bootstrap",
            Class::Git => "git",
            Class::Lfs => "lfs",
            Class::Releases => "releases",
            Class::Avatars => "avatars",
            Class::Entities => "entities",
            Class::Audit => "audit",
            Class::Derived => "derived",
            Class::Never => "never",
            Class::Unknown => "unknown",
        }
    }
}

/// Indexes `gitquarry backfill-repo-index` can rebuild from the entities
/// they point at. Deliberately *only* these four: the command's own usage
/// text names exactly them, and every other index under `.conf/index/`
/// (`namespace`, `pubkey`, `secondary-email`, `pat-owner`, `pat-created`, `passkey-owner`,
/// `mirrors-enabled`, `repo-deleted`, `repo-redirect`) has no rebuild path at all — an instance restored without
/// `pubkey`/`namespace` can't authenticate anyone, which is a correctness
/// problem, not a cost tradeoff. Those stay [`Class::Entities`], and they're
/// small enough that carrying them always costs nothing worth measuring.
const REBUILDABLE_INDEXES: [&str; 4] = ["repo-name/", "repo-owner/", "repo-visible/", "repo-permission/"];

/// The class of one storage key. Total: every key gets a class, and the
/// fallback is [`Class::Unknown`] (copied) rather than a silent skip.
pub fn classify(key: &str) -> Class {
    // A zero-byte "folder" placeholder some S3 consoles create when
    // browsing a path. gitquarry never writes one, at least one provider
    // rejects a `PutObject` whose key ends in `/`, and it holds nothing —
    // same reasoning `storage::remote::Remote::copy_contents_to` already drops
    // them on.
    if key.is_empty() || key.ends_with('/') {
        return Class::Never;
    }
    if key == s3db::bootstrap::ENCRYPTION_META_KEY {
        return Class::Bootstrap;
    }
    if let Some(rest) = key.strip_prefix(".conf/") {
        return classify_conf(rest);
    }
    if let Some(rest) = key.strip_prefix("repos/") {
        return classify_repo(rest);
    }
    if key.strip_prefix("avatars/").is_some_and(|rest| !rest.is_empty()) {
        return Class::Avatars;
    }
    if let Some(rest) = key.strip_prefix("artifacts/") {
        return classify_artifacts(rest);
    }
    Class::Unknown
}

/// `rest` is everything after `artifacts/`, the `gitquarry-artifacts`
/// namespace (`storage::{blob, package}` there).
fn classify_artifacts(rest: &str) -> Class {
    if rest.strip_prefix("blobs/").is_some_and(|sha| !sha.is_empty()) {
        return Class::Lfs;
    }
    // Package, tag and version records under `pkg/<format>/…`, and any
    // `<collection>.index/` sibling s3db mints beside them. Nothing rebuilds
    // them: they are the only record of which blob belongs to which
    // version, so losing them orphans every blob.
    if rest.starts_with("pkg/") {
        return Class::Entities;
    }
    // Per-owner usage counters and per-blob charge records, and any `.index/` sibling s3db mints
    // (`gitquarry_artifacts::storage::quota`): small and rewritten in place,
    // and nothing recomputes them, so a restore without them resets every
    // owner's quota accounting.
    if rest.starts_with("quota/") {
        return Class::Entities;
    }
    Class::Unknown
}

/// `rest` is everything after `repos/`, i.e. `<uid>/<tail>`.
fn classify_repo(rest: &str) -> Class {
    // The uid segment itself carries no class information — every repo has
    // the same internal layout, so only the tail matters.
    let Some((_uid, tail)) = rest.split_once('/') else {
        return Class::Unknown;
    };
    if tail == crate::storage::remote::MANIFEST_SUFFIX
        || tail == crate::storage::remote::PACK_CATALOG_SUFFIX
        || tail.starts_with("objects/pack/")
    {
        return Class::Git;
    }
    // `lfs/` before `lfs-locks/` reads like an ordering trap but isn't:
    // `starts_with("lfs/")` can't match `lfs-locks/...`. Both are listed
    // explicitly anyway, so neither depends on the other's position.
    if tail.starts_with("lfs/") {
        return Class::Lfs;
    }
    if tail.starts_with("releases/") || tail.starts_with("release-trash/") {
        return Class::Releases;
    }
    // A publish mirror's own bare repo, its private-to-public mapping and
    // the inverse of that mapping, per epoch
    // (`gitquarry_mirror_external::publish::{mapping, inverse}`). Carried
    // rather than called derived: a rewrite is deterministic, but the
    // private commits it was computed from can be force-pushed away, and
    // then the mapping is the only record of what the public side holds.
    if let Some(publish) = tail.strip_prefix("publish/") {
        return if publish.contains("/objects/pack/") {
            Class::Git
        } else {
            Class::Entities
        };
    }
    if tail == ".conf/config.json"
        || tail.starts_with("lfs-locks/")
        || tail.starts_with("lfs-lock-paths/")
        || tail.starts_with("merges/")
        || tail.starts_with("mirrors/")
        || tail.starts_with("publish-mirrors/")
        || tail.starts_with("publish-log/")
        // Webhooks hold their signing secrets, sealed like the mirror
        // tokens above, and nothing could rebuild them.
        || tail.starts_with("webhooks/")
        || tail == "board"
        || tail.starts_with("board/")
        || tail == "milestones"
        || tail.starts_with("milestones/")
        || tail == "issues"
        || tail.starts_with("issues/")
        || tail.starts_with("issue-links/")
        || tail.starts_with("issue-questions/")
        || tail.starts_with("issue-time/")
    {
        return Class::Entities;
    }
    // `gitquarry-tracker`'s issue index (`storage::issue_index`): rebuilt
    // from the issues by the first view that finds it missing or unbuilt.
    if tail.starts_with("search-index/") || tail.starts_with("issue-index/") {
        return Class::Derived;
    }
    // Webhook deliveries and their queue (`webhooks::delivery`): operational
    // state, not data. Nothing could rebuild them, so they aren't derived,
    // and a restore that brought them back would resend old events to
    // receivers that already got them.
    if tail.starts_with("webhook-deliveries/") || tail.starts_with("webhook-queue/") {
        return Class::Never;
    }
    Class::Unknown
}

/// Under `.conf/`, written and deleted by s3db to see whether the endpoint honours
/// conditional writes and deletes. One is left if the process died in between or
/// may not delete.
const PROBES: &str = "s3-delete-probe/";

pub(super) fn is_probe(key: &str) -> bool {
    key.strip_prefix(".conf/").is_some_and(|rest| rest.starts_with(PROBES))
}

/// `rest` is everything after `.conf/`.
fn classify_conf(rest: &str) -> Class {
    if matches!(
        rest,
        "global.json"
            | "ssh_host_key.json"
            | "ssh_host_key_mldsa44_ed25519.json"
            | "signing_key.json"
            | "data-version.json"
    ) {
        return Class::Entities;
    }
    // s3db's record of the objects it sealed again, by the bytes stored: a
    // delete that was interrupted needs it to tell the object it was for, also
    // in a replica, which holds those same bytes.
    if rest.starts_with("reencrypted/")
        || rest.starts_with("users/")
        || rest.starts_with("groups/")
        || rest.starts_with("pat/")
        || rest.starts_with("passkeys/")
        || rest.starts_with("inbox/")
    {
        return Class::Entities;
    }
    // `gitquarry-federation`'s own entities (`Peer`/`AccessToken`) and its
    // hand-rolled `peer-tokens/<uid>` claim index — federation has no
    // storage crate of its own, everything it persists lives under core's
    // `.conf/` namespace, same as every other optional module.
    if rest.starts_with("peers") || rest.starts_with("tokens") || rest.starts_with("peer-tokens/") {
        return Class::Entities;
    }
    if rest.starts_with("audit/") {
        return Class::Audit;
    }
    if rest.starts_with("commit-sig/") {
        return Class::Derived;
    }
    if let Some(index_rest) = rest.strip_prefix("index/") {
        return classify_index(index_rest);
    }
    if rest.starts_with("backups/")
        || rest.starts_with("backup-runs/")
        // The destination-side orphan ledger (`crate::backup::prune`). It
        // only ever exists at a backup destination, but a replica promoted
        // to a live bucket and backed up onward would otherwise carry it as
        // real data.
        || rest.starts_with("backup-orphans/")
        // Says that the bucket holding it is a replica
        // (`crate::backup::replica_mark`), which is never true of a copy of
        // that bucket by being copied: each destination gets its own.
        || rest == "replica.json"
        // Notes on what this bucket itself holds
        // (`crate::domain::unfinished_creation`, `UnlistedNote`).
        || rest.starts_with("unfinished-creations/")
        || rest.starts_with("unlisted-assets/")
        // Which server is running what right now (`crate::lease`): true of
        // the bucket it was written in only, and for two minutes.
        || rest.starts_with("leases/")
        || rest.starts_with("snapshots/")
        || rest.starts_with("txn/")
        || rest.starts_with("wal/")
        || rest.starts_with(PROBES)
        // `/_api/v1` idempotency keys (`crate::api::idempotency`) expire in
        // a day; a restore that brought them back would only revive copies
        // of old answers, and losing them costs at most a day of retries
        // being told apart.
        || rest.starts_with("api-idempotency/")
    {
        return Class::Never;
    }
    // `<collection>.index/` — the sibling prefix `#[entity(index)]` mints
    // for a derived lookup (e.g. `.conf/users.index/uid/<uid>.json`). No
    // rebuild command exists for any of them, and they're pointer-sized.
    if rest.split('/').next().is_some_and(|seg| seg.ends_with(".index")) {
        return Class::Entities;
    }
    Class::Unknown
}

/// `rest` is everything after `.conf/index/`.
fn classify_index(rest: &str) -> Class {
    if matches!(rest, "password-login-count.json" | "signing-epoch.json") {
        return Class::Entities;
    }
    // The repos with queued webhook deliveries: never copied, like the
    // queues it points at (see [`classify_repo`]).
    if rest.starts_with("webhook-queues/") {
        return Class::Never;
    }
    // Which instances no ban covers, as federation last worked it out from its
    // peers. A copy could disagree with the peers copied at another moment;
    // without one, federation reads them again.
    if rest.starts_with("instance-bans/") {
        return Class::Never;
    }
    // The repo creations this bucket's servers have under way.
    if rest.starts_with("repo-creations/") {
        return Class::Never;
    }
    if rest.starts_with("pat-audit/") {
        return Class::Audit;
    }
    if REBUILDABLE_INDEXES.iter().any(|prefix| rest.starts_with(prefix)) {
        return Class::Derived;
    }
    // Not in the rebuildable set: carried. An index nobody can regenerate
    // is data, whatever it looks like — see [`REBUILDABLE_INDEXES`].
    Class::Entities
}

/// Whether `key` names an object that, once written, is never rewritten in
/// place — which is what makes "already at the destination, same size" a
/// sound reason to skip it.
///
/// Deliberately per *key*, not per class: `Class::Git` covers both
/// `objects/pack/*` (every upload gets a name of its own, so a same-named
/// pack is the same pack) and `refs.json` and `packs.json` (rewritten by every
/// push and repack).
/// Getting this wrong in the permissive direction is the worst bug this
/// system can have — a mutable object wrongly called immutable stops being
/// copied the moment its size happens to match, and the replica goes
/// silently stale — so anything not positively known to be immutable is
/// treated as mutable and re-copied every run.
pub fn is_immutable(key: &str) -> bool {
    if let Some(rest) = key.strip_prefix("repos/") {
        let Some((_uid, tail)) = rest.split_once('/') else {
            return false;
        };
        // Packs and their indexes are named `pack-<id>`; LFS objects by
        // their own oid; release assets are frozen under an immutable tag.
        return tail.starts_with("objects/pack/")
            || tail.starts_with("lfs/")
            || (tail.starts_with("releases/") && !tail.ends_with("/meta.json"));
    }
    // Named by the sha256 of their plaintext, and
    // `gitquarry_artifacts::storage::blob::upload_blob` skips the write when
    // the key already exists.
    if key.starts_with("artifacts/blobs/") {
        return true;
    }
    // Audit entries are create-only, one key per event
    // (`storage::audit::record`, `storage::token_audit::record`) — never
    // read-modify-written like every other `.conf/` object.
    key.starts_with(".conf/audit/") || key.starts_with(".conf/index/pat-audit/")
}

/// Whether `key` is a `gitquarry-artifacts` version record, which names the
/// blobs of its files: `artifacts/pkg/<format>/<name>/versions/<version>`. No
/// package can be named `meta` or `tags`, the collections beside it.
pub(crate) fn is_package_version(key: &str) -> bool {
    key.strip_prefix("artifacts/pkg/")
        .and_then(|rest| rest.rsplit_once('/'))
        .is_some_and(|(collection, _version)| collection.ends_with("/versions"))
}

/// `key` without its `meta.json` when it is a release's metadata,
/// `repos/<uid>/releases/<tag>/meta.json`.
///
/// `releases/<tag>/assets/meta.json` is left out: it may be an asset of
/// `<tag>`, of any size, stored under its own filename before assets had unique
/// object names (`storage::remote::Remote::list_release_tags`), and only
/// `<tag>`'s own metadata tells. A release of a tag ending in `/assets` is
/// taken for one.
pub(crate) fn release_dir(key: &str) -> Option<&str> {
    let (_uid, tail) = key.strip_prefix("repos/")?.split_once('/')?;
    let tag = tail.strip_prefix("releases/")?.strip_suffix("/meta.json")?;
    if tag.ends_with("/assets") {
        return None;
    }
    key.strip_suffix("meta.json")
}

/// The directory of the objects that the one at `key` names, with its trailing
/// `/`: the packs for a repo's `refs.json` and `packs.json`, the assets for a
/// release's metadata. A package version has none, since its blobs are shared
/// by the whole bucket.
pub(crate) fn named_dir(key: &str) -> Option<String> {
    if let Some(release) = release_dir(key) {
        return Some(format!("{release}assets/"));
    }
    let (uid, tail) = key.strip_prefix("repos/")?.split_once('/')?;
    matches!(
        tail,
        crate::storage::remote::MANIFEST_SUFFIX | crate::storage::remote::PACK_CATALOG_SUFFIX
    )
    .then(|| format!("repos/{uid}/objects/pack/"))
}

/// Whether the object at `key` is useless without others it names, and so has
/// to be read before them and written after them; see [`super::heads`].
pub(crate) fn names_other_objects(key: &str) -> bool {
    named_dir(key).is_some() || is_package_version(key)
}

/// Which classes a run copies, derived from `ServerSettings`' own
/// `backup_include_*` fields at the call site rather than read from them
/// here: this crate's backup modules take a `Selection`, so a CLI run
/// (`gitquarry backup`) can pass a selection that never went through
/// settings at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub git: bool,
    pub lfs: bool,
    pub releases: bool,
    pub avatars: bool,
    pub entities: bool,
    pub audit: bool,
    pub derived: bool,
}

impl Default for Selection {
    /// Everything except [`Class::Derived`] — the defaults the settings page
    /// itself starts from, so a bucket that never configured a backup and a
    /// bare `gitquarry backup` agree on what "a backup" means.
    fn default() -> Self {
        Selection {
            git: true,
            lfs: true,
            releases: true,
            avatars: true,
            entities: true,
            audit: true,
            derived: false,
        }
    }
}

impl Selection {
    /// The selection an instance's own settings ask for. Every unset field
    /// falls back to [`Selection::default`]'s answer for that class, so a
    /// bucket whose `global.json` predates these fields backs up exactly
    /// what a freshly-configured one would.
    pub fn from_settings(settings: &crate::storage::entities::ServerSettings) -> Self {
        let d = Selection::default();
        Selection {
            git: settings.backup_include_git.unwrap_or(d.git),
            lfs: settings.backup_include_lfs.unwrap_or(d.lfs),
            releases: settings.backup_include_releases.unwrap_or(d.releases),
            avatars: settings.backup_include_avatars.unwrap_or(d.avatars),
            entities: settings.backup_include_entities.unwrap_or(d.entities),
            audit: settings.backup_include_audit.unwrap_or(d.audit),
            derived: settings.backup_include_derived.unwrap_or(d.derived),
        }
    }

    /// Only the classes needed to bring an instance back up, nothing that
    /// grows without bound — what `--minimal` on the CLI passes.
    pub fn minimal() -> Self {
        Selection {
            git: true,
            lfs: true,
            releases: true,
            avatars: true,
            entities: true,
            audit: false,
            derived: false,
        }
    }

    /// Whether a replica kept up to date with this selection can lose `key`
    /// once the source has: only if everything that may name it is copied too.
    /// The destination's copy of a class left out stays as it was when it was
    /// last copied, still naming what the source has deleted since.
    pub fn may_prune(&self, key: &str) -> bool {
        let class = classify(key);
        self.includes(class)
            && match class {
                // LFS objects are named from a repo's history, package blobs
                // from the package records, and the packs of a publish mirror
                // from its own refs, which are entities.
                Class::Git | Class::Lfs => self.git && self.entities,
                _ => true,
            }
    }

    pub fn includes(&self, class: Class) -> bool {
        match class {
            // Never optional: without it the destination can't be opened at
            // all, and it must be written before anything else.
            Class::Bootstrap => true,
            Class::Git => self.git,
            Class::Lfs => self.lfs,
            Class::Releases => self.releases,
            Class::Avatars => self.avatars,
            Class::Entities => self.entities,
            Class::Audit => self.audit,
            Class::Derived => self.derived,
            Class::Never => false,
            // See the module doc: unclassified data is carried, not dropped.
            Class::Unknown => true,
        }
    }
}
