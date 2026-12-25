//! Release assets (§9.3, plan M12 of #510): each asset of a release present
//! on both sides is compared on its own, three-way against the link's asset
//! map, and copied, replaced or deleted per asset.
//!
//! Compared apart from [`gitquarry_forge_clients::ReleaseFields::digest`]
//! rather than folded into it (§9.1 left the choice to this step): every
//! stored link's digests stay valid, an asset that fails or waits doesn't
//! turn its release's title and notes into a conflict, and the forge's
//! side of an asset is known by id and size when it reports no digest,
//! which a whole-release digest could not say.
//!
//! The content is verified both ways: a pushed asset is decrypted and
//! checked against [`AssetMeta::sha256`] before it is sent and against the
//! forge's digest after; a pulled one against the forge's digest while it
//! downloads, or, without one, its sha256 is computed and kept in the link
//! for later passes to compare. A pass moves at most
//! [`MAX_ASSET_TRANSFERS_PER_PASS`] assets and [`MAX_ASSET_BYTES_PER_PASS`]
//! bytes; the rest waits for the next one.

mod plan;
mod transfer;

pub use plan::AssetSkip;

use super::delete::{self, AssetVerdict, Candidate, Doomed};
use super::pass::{Target, redact};
use super::{ReleaseReport, ReleaseSide};
use crate::access::{ExternalMirror, ReleaseSyncState};
use crate::engine::SyncTrigger;
use crate::rate_limit::limited_until;
use crate::release_link::ExternalReleaseAsset;
use anyhow::Result;
use gitquarry_core::app::ResolvedRepo;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::remote::ReleaseMeta;
use gitquarry_forge_clients::{RemoteAsset, RemoteRelease};
use gitquarry_wire::time::unix_secs;
use plan::{AssetPlan, LocalView, RemoteView, plan_asset, remote_unchanged};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;
use tracing::warn;

/// Most assets one release pass uploads, downloads or downloads to compare.
pub const MAX_ASSET_TRANSFERS_PER_PASS: u32 = 32;
/// Most asset bytes one release pass moves: twice the largest asset, so
/// one of any size always fits a fresh pass.
pub const MAX_ASSET_BYTES_PER_PASS: u64 = 2 * gitquarry_forge_clients::MAX_ASSET_BYTES;
/// GitHub's limit of assets on one release.
pub const MAX_ASSETS_PER_RELEASE: usize = 1000;

/// Per-asset status entries one release keeps in the mirror object; the rest
/// are counted under [`OMITTED_KEY`]. The object is sealed, decrypted and
/// rewritten on every update, and a hostile forge can list far more assets
/// than any page shows.
pub const MAX_ASSET_STATUS_PER_RELEASE: usize = 100;

/// The same bound over every release of one mirror.
pub const MAX_ASSET_STATUS_TOTAL: usize = 5000;

/// Key of the summary entry. Empty is no valid asset name, so it never
/// collides with a real one.
pub const OMITTED_KEY: &str = "";

/// The state GitHub gives an asset whose bytes all arrived; anything else
/// (`starter`) is what a failed upload left behind.
const UPLOADED: &str = "uploaded";

pub(super) const CONFLICT_TEXT: &str = "asset changed on both sides since the last sync";
pub(super) const DELETE_CONFLICT_TEXT: &str = "asset deleted on one side and changed on the other since the last sync";
pub(super) const IMMUTABLE_TEXT: &str = "the forge refuses to add, replace or delete this asset (immutable)";

/// The wait after an asset's second consecutive failure, doubling up to a
/// day, as a release's does.
fn retry_delay(attempts: u32) -> Duration {
    const FIRST: Duration = Duration::from_secs(10 * 60);
    const MAX: Duration = Duration::from_secs(24 * 60 * 60);
    match attempts {
        0 | 1 => Duration::ZERO,
        n => FIRST.saturating_mul(1 << (n - 2).min(16)).min(MAX),
    }
}

pub(super) fn skip_text(skip: AssetSkip) -> &'static str {
    match skip {
        AssetSkip::TooLarge => "the asset is over 2 GiB; not syncable",
        AssetSkip::TooMany => "the forge's release already holds 1000 assets; not syncable",
        AssetSkip::InvalidName => "the asset's name is not a valid file name; not syncable",
        AssetSkip::OverQuota => "importing the asset would exceed the owner's storage quota",
        AssetSkip::Deferred => "this pass's transfer budget ran out; the next pass takes it up",
        AssetSkip::Direction(ReleaseSide::Remote) => "the mirror's direction does not push",
        AssetSkip::Direction(ReleaseSide::Local) => "the mirror's direction does not pull",
        AssetSkip::DeletedOn(ReleaseSide::Remote) => "deleted on the forge; this mirror does not delete it here",
        AssetSkip::DeletedOn(ReleaseSide::Local) => "deleted here; this mirror does not delete it on the forge",
        AssetSkip::DeletionNeedsConfirm => "deleted on one side; the deletion waits for approval in the mirror's queue",
        AssetSkip::DeletionCancelled => "deleted on one side; a user discarded the deletion in the mirror's queue",
        AssetSkip::DeletionBlocked => delete::BLOCKED_TEXT,
        AssetSkip::Immutable => IMMUTABLE_TEXT,
        AssetSkip::Signature => {
            "the forge's copy of this signature changed or was deleted; signatures are pushed only, never imported"
        }
        AssetSkip::NameTaken => "the name of a source archive this server generates; not imported",
        AssetSkip::NoBinaryAssets => "the forge's releases hold links, not files; assets are not synced",
    }
}

/// Where a local asset's bytes come from.
pub(super) enum LocalSource {
    /// A stored asset, sealed under this object name.
    Stored { object: String },
    /// A stored asset's armored signature, pushed as `<file>.asc`.
    Signature { text: String },
}

pub(super) struct LocalAsset {
    pub(super) name: String,
    pub(super) sha256: String,
    pub(super) size: u64,
    pub(super) source: LocalSource,
}

/// The assets of `meta` the sync compares, and the names it never touches:
/// the source archives `generate_source_archives` made for `repo` (§9.3,
/// decision 8). A signature becomes `<file>.asc` unless a stored asset
/// already has that name.
pub(super) fn local_assets(meta: &ReleaseMeta, repo: &str) -> (Vec<LocalAsset>, BTreeSet<String>) {
    let archives: BTreeSet<String> = ["tar.gz", "zip"]
        .iter()
        .map(|fmt| gitquarry_core::git::browse::archive_filename(repo, &meta.tag, fmt))
        .collect();
    let stored: BTreeSet<&str> = meta.assets.iter().map(|a| a.filename.as_str()).collect();
    let mut out = Vec::with_capacity(meta.assets.len());
    for asset in meta.assets.iter().filter(|a| !archives.contains(&a.filename)) {
        out.push(LocalAsset {
            name: asset.filename.clone(),
            sha256: asset.sha256.to_ascii_lowercase(),
            size: asset.size,
            source: LocalSource::Stored {
                object: asset.object_name().to_string(),
            },
        });
        if let Some(text) = &asset.signature {
            let name = format!("{}.asc", asset.filename);
            if !stored.contains(name.as_str()) {
                out.push(LocalAsset {
                    sha256: sha256_hex(text.as_bytes()),
                    size: text.len() as u64,
                    name,
                    source: LocalSource::Signature { text: text.clone() },
                });
            }
        }
    }
    (out, archives)
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The edge check on a name the forge lists before it becomes a key in
/// the mirror record and, on import, a local file name: both sides' rules,
/// and no trimming, so the name is the one the forge holds.
fn valid_name(name: &str) -> bool {
    gitquarry_forge_clients::check_asset_name(name).is_ok()
        && gitquarry_core::validate::validate_asset_filename(name).is_ok_and(|valid| valid == name)
}

fn synced_entry(remote_id: u64, sha256: &str, size: u64) -> ExternalReleaseAsset {
    ExternalReleaseAsset {
        remote_id: remote_id.to_string(),
        sha256: sha256.to_string(),
        size,
        ..ExternalReleaseAsset::default()
    }
}

fn clean_entry(entry: ExternalReleaseAsset) -> ExternalReleaseAsset {
    ExternalReleaseAsset {
        attempts: 0,
        last_error: None,
        retry_after: 0,
        ..entry
    }
}

/// The forge's assets after a 304: what the link's entries recorded, the
/// list being the one they were written from.
pub(super) fn remembered_assets(entries: &BTreeMap<String, ExternalReleaseAsset>) -> Vec<RemoteAsset> {
    entries
        .iter()
        .filter(|(_, e)| e.synced())
        .filter_map(|(name, e)| {
            Some(RemoteAsset {
                id: e.remote_id.parse().ok()?,
                name: name.clone(),
                size: e.size,
                sha256: Some(e.sha256.clone()),
                state: UPLOADED.to_string(),
            })
        })
        .collect()
}

/// Whether `entries` recorded everything the local release `meta` holds, so
/// deleting it loses no asset the last sync didn't leave on both sides. An
/// entry the release no longer has doesn't count: nothing is lost with it.
/// The source archives generated for `repo` are made again from the tag.
pub(super) fn local_all_synced(
    meta: &ReleaseMeta,
    repo: &str,
    entries: &BTreeMap<String, ExternalReleaseAsset>,
) -> bool {
    let (held, _archives) = local_assets(meta, repo);
    held.iter()
        .all(|a| entries.get(&a.name).is_some_and(|e| e.synced() && e.sha256 == a.sha256))
}

/// [`local_all_synced`] for the forge's side. A half-uploaded asset counts
/// as not synced (someone may be uploading it), and so does a link, which no
/// sync ever copies.
pub(super) fn remote_all_synced(release: &RemoteRelease, entries: &BTreeMap<String, ExternalReleaseAsset>) -> bool {
    release.links == 0
        && release.assets.iter().all(|a| {
            a.state == UPLOADED
                && entries
                    .get(&a.name)
                    .is_some_and(|e| remote_unchanged(&remote_view(a), e))
        })
}

fn local_view(asset: &LocalAsset) -> LocalView<'_> {
    LocalView {
        sha256: &asset.sha256,
        signature: matches!(asset.source, LocalSource::Signature { .. }),
    }
}

fn remote_view(asset: &RemoteAsset) -> RemoteView<'_> {
    RemoteView {
        id: asset.id,
        size: asset.size,
        sha256: asset.sha256.as_deref(),
    }
}

/// Whether the forge already refused to write this asset as immutable, which
/// no sweep asks again; only a manual sync does.
pub(super) fn refused_before(prior: Option<&ReleaseSyncState>, trigger: SyncTrigger) -> bool {
    !matches!(trigger, SyncTrigger::Manual)
        && matches!(prior, Some(ReleaseSyncState::Skipped(text)) if text == IMMUTABLE_TEXT)
}

enum Quota {
    Unread,
    Unlimited,
    /// Bytes the owner may still add.
    Left(u64),
}

/// What every release of one pass shares: the transfer budget, the owner's
/// quota as read once, and whether any write reached the forge.
pub(super) struct AssetPass {
    transfers_left: u32,
    bytes_left: u64,
    quota: Quota,
    owner: Option<OwnerRef>,
    pub(super) repo: String,
    pub(super) scratch: PathBuf,
    pub(super) wrote_forge: bool,
}

impl AssetPass {
    pub(super) async fn new(resolved: &ResolvedRepo) -> Result<AssetPass> {
        let (config, _etag) = resolved.remote.get_repo_config().await?;
        let repo = match config.full_name.as_str() {
            "" => resolved.uid.to_string(),
            name => name.to_string(),
        };
        Ok(AssetPass {
            transfers_left: MAX_ASSET_TRANSFERS_PER_PASS,
            bytes_left: MAX_ASSET_BYTES_PER_PASS,
            quota: Quota::Unread,
            owner: config.owner,
            repo,
            scratch: std::env::temp_dir(),
            wrote_forge: false,
        })
    }

    /// Takes one transfer of `size` bytes out of the budget, or says the
    /// budget can't cover it.
    pub(super) fn take(&mut self, size: u64) -> bool {
        if self.transfers_left == 0 || size > self.bytes_left {
            return false;
        }
        self.transfers_left -= 1;
        self.bytes_left -= size;
        true
    }

    /// Whether `size` more bytes stay within the owner's quota, counting
    /// what this pass already imported: `sum_owner_repo_bytes`, which counts
    /// live and trashed release assets, is read once per pass, so it misses
    /// the assets this pass stored after that read.
    pub(super) async fn quota_allows(&mut self, target: &Target<'_>, size: u64) -> Result<bool> {
        if let Quota::Unread = self.quota {
            let backend = target.ctx.backend();
            let cipher = &target.ctx.cipher;
            self.quota = match &self.owner {
                None => Quota::Unlimited,
                Some(owner) => {
                    match gitquarry_core::auth::access::quota_limit(backend.as_ref(), cipher, owner).await? {
                        None => Quota::Unlimited,
                        Some(limit) => {
                            let used = gitquarry_core::storage::settings::sum_owner_repo_bytes(
                                backend.as_ref(),
                                cipher,
                                owner,
                            )
                            .await?;
                            Quota::Left(limit.saturating_sub(used))
                        }
                    }
                }
            };
        }
        Ok(match self.quota {
            Quota::Left(left) => size <= left,
            Quota::Unread | Quota::Unlimited => true,
        })
    }

    pub(super) fn charge(&mut self, size: u64) {
        if let Quota::Left(left) = &mut self.quota {
            *left = left.saturating_sub(size);
        }
    }
}

/// How one asset's attempt ended, short of an error.
pub(super) enum Outcome {
    /// Both sides now hold the same content and the link says so. `written`
    /// names the side a transfer wrote, `None` when only the link changed.
    Synced(Option<ReleaseSide>),
    Skipped(AssetSkip),
    Conflict,
}

/// One release present on both sides, with its forge id.
pub(super) struct TagAssets<'a> {
    pub(super) release_id: u64,
    pub(super) local: Vec<LocalAsset>,
    /// Names [`local_assets`] keeps out of the sync.
    pub(super) excluded: BTreeSet<String>,
    pub(super) remote: &'a [RemoteAsset],
    pub(super) entries: &'a BTreeMap<String, ExternalReleaseAsset>,
    /// The asset states the mirror held for this tag before the pass.
    pub(super) prior: Option<&'a BTreeMap<String, ReleaseSyncState>>,
}

/// One asset name as a pass found it on each side and in the link.
struct Seen<'a> {
    name: &'a str,
    local: Option<&'a LocalAsset>,
    remote: Option<&'a RemoteAsset>,
    entry: Option<&'a ExternalReleaseAsset>,
    /// Its state before the pass.
    prior: Option<&'a ReleaseSyncState>,
}

impl Seen<'_> {
    /// What the asset, linked and gone from `deleted_on`, gets.
    fn judge(&self, mirror: &ExternalMirror, tag: &str, deleted_on: ReleaseSide, trigger: SyncTrigger) -> AssetVerdict {
        let unchanged = match (deleted_on, self.local, self.remote, self.entry) {
            (ReleaseSide::Remote, Some(l), _, Some(e)) => l.sha256 == e.sha256,
            (ReleaseSide::Local, _, Some(r), Some(e)) => remote_unchanged(&remote_view(r), e),
            _ => false,
        };
        let signature = self.local.is_some_and(|l| local_view(l).signature);
        match (deleted_on, signature) {
            (ReleaseSide::Remote, true) => AssetVerdict::Leave(AssetSkip::Signature),
            _ => delete::judge_asset(mirror, tag, deleted_on, unchanged, self.prior, trigger),
        }
    }

    fn doomed(&self) -> Option<Doomed> {
        match (self.local, self.remote) {
            (Some(l), None) => Some(Doomed::LocalAsset {
                sha256: l.sha256.clone(),
            }),
            (None, Some(r)) => Some(Doomed::RemoteAsset { id: r.id }),
            _ => None,
        }
    }
}

/// The deletions a sweep would find among one release's assets, moving
/// nothing: what [`sync_tag`] turns into candidates, for the preview.
pub(super) fn deletions(mirror: &ExternalMirror, tag: &str, tag_assets: &TagAssets<'_>, now: u64) -> Vec<Candidate> {
    let mut found = Vec::new();
    for (name, entry) in tag_assets.entries {
        if tag_assets.excluded.contains(name) || entry.retry_after > now {
            continue;
        }
        let seen = Seen {
            name,
            local: tag_assets.local.iter().find(|a| a.name == *name),
            remote: tag_assets
                .remote
                .iter()
                .find(|a| a.state == UPLOADED && a.name == *name),
            entry: Some(entry),
            prior: tag_assets.prior.and_then(|p| p.get(name)),
        };
        let plan = plan_asset(
            seen.local.map(local_view),
            seen.remote.map(remote_view),
            seen.entry,
            mirror.direction,
        );
        let AssetPlan::Deleted(deleted_on) = plan else {
            continue;
        };
        let queued = match seen.judge(mirror, tag, deleted_on, SyncTrigger::Sweep) {
            AssetVerdict::Delete => false,
            AssetVerdict::Queue => true,
            AssetVerdict::Conflict | AssetVerdict::Leave(_) => continue,
        };
        found.extend(
            seen.doomed()
                .map(|doomed| Candidate::new(tag, Some(seen.name), doomed, queued)),
        );
    }
    found
}

/// Syncs the assets of one release and returns their states (only the ones
/// not in sync). A deletion becomes a [`Candidate`] for the pass-wide cap.
/// A rate limit sets [`ReleaseReport::postponed`] and stops here.
pub(super) async fn sync_tag(
    target: &Target<'_>,
    pass: &mut AssetPass,
    tag_assets: TagAssets<'_>,
    trigger: SyncTrigger,
    report: &mut ReleaseReport,
    candidates: &mut Vec<Candidate>,
) -> BTreeMap<String, ReleaseSyncState> {
    let TagAssets {
        release_id,
        local,
        excluded,
        remote: listed,
        entries,
        prior,
    } = tag_assets;
    let tag = target.tag;
    let mirror = target.mirror;
    let now = unix_secs();
    let mut status = BTreeMap::new();

    let mut uploaded: BTreeMap<&str, &RemoteAsset> = listed
        .iter()
        .filter(|a| a.state == UPLOADED)
        .map(|a| (a.name.as_str(), a))
        .collect();
    let local_by_name: BTreeMap<&str, &LocalAsset> = local.iter().map(|a| (a.name.as_str(), a)).collect();

    // Assets this side already tracks stay in view even past the cap, or
    // their absence would read as a deletion on the forge.
    let mut unknown_kept = 0usize;
    let mut beyond_cap = 0usize;
    uploaded.retain(|name, _| {
        if local_by_name.contains_key(name) || entries.contains_key(*name) {
            return true;
        }
        unknown_kept += 1;
        let keep = unknown_kept <= MAX_ASSETS_PER_RELEASE;
        beyond_cap += usize::from(!keep);
        keep
    });
    if beyond_cap > 0 {
        warn!(repo = %target.resolved.uid, mirror = %target.mirror.id, tag, beyond_cap, "forge listed more assets than a release may hold; the rest are ignored");
    }
    let mut counted = beyond_cap;

    // A name only the forge has is network input headed for the mirror
    // record's status map: one no file could have is dropped, not stored.
    let mut ignored = 0usize;
    let mut names: BTreeSet<&str> = local_by_name.keys().copied().collect();
    names.extend(entries.keys().map(String::as_str));
    for &name in uploaded.keys() {
        if names.contains(name) || valid_name(name) {
            names.insert(name);
        } else {
            ignored += 1;
        }
    }
    if ignored > 0 {
        warn!(repo = %target.resolved.uid, mirror = %mirror.id, tag, ignored, "forge listed assets no file could be named");
    }

    for name in names {
        let entry = entries.get(name);
        let mut skip = |status: &mut BTreeMap<String, ReleaseSyncState>, skip: AssetSkip| {
            // These two repeat for every asset of a big release and say nothing
            // per asset that the report doesn't.
            if matches!(skip, AssetSkip::Deferred | AssetSkip::Direction(_)) {
                counted += 1;
            } else {
                status.insert(name.to_string(), ReleaseSyncState::Skipped(skip_text(skip).to_string()));
            }
            report.assets_skipped.push((tag.to_string(), name.to_string(), skip));
        };
        if excluded.contains(name) {
            if uploaded.contains_key(name) && entry.is_none_or(|e| !e.synced()) {
                skip(&mut status, AssetSkip::NameTaken);
            }
            continue;
        }
        if !matches!(trigger, SyncTrigger::Manual) && entry.is_some_and(|e| e.retry_after > now) {
            if let Some(prior) = prior.and_then(|p| p.get(name)) {
                status.insert(name.to_string(), prior.clone());
            }
            report.assets_backing_off.push((tag.to_string(), name.to_string()));
            continue;
        }
        let local = local_by_name.get(name).copied();
        let remote = uploaded.get(name).copied();
        let plan = plan_asset(local.map(local_view), remote.map(remote_view), entry, mirror.direction);
        let result = match plan {
            AssetPlan::InSync => {
                if entry.is_some_and(|e| e.attempts > 0 || e.last_error.is_some() || e.retry_after > 0) {
                    let e = entry.cloned().unwrap_or_default();
                    target.put_asset_entry(name, Some(clean_entry(e))).await.map(|()| None)
                } else {
                    Ok(None)
                }
            }
            AssetPlan::Link => match (local, remote) {
                (Some(l), Some(r)) => target
                    .put_asset_entry(name, Some(synced_entry(r.id, &l.sha256, r.size)))
                    .await
                    .map(|()| Some(Outcome::Synced(None))),
                _ => Ok(None),
            },
            AssetPlan::Upload { replace } => match local {
                Some(_) if refused_before(prior.and_then(|p| p.get(name)), trigger) => {
                    Ok(Some(Outcome::Skipped(AssetSkip::Immutable)))
                }
                Some(l) => {
                    let upload = transfer::Upload {
                        release_id,
                        replace,
                        starters: listed
                            .iter()
                            .filter(|a| a.name == name && a.state != UPLOADED)
                            .map(|a| a.id)
                            .collect(),
                        full: replace.is_none() && listed.len() >= MAX_ASSETS_PER_RELEASE,
                    };
                    transfer::upload(target, pass, l, upload).await.map(Some)
                }
                None => Ok(None),
            },
            AssetPlan::Download { replace } => match remote {
                Some(r) => transfer::download(target, pass, r, replace.then_some(local).flatten())
                    .await
                    .map(Some),
                None => Ok(None),
            },
            AssetPlan::Compare => match (local, remote) {
                (Some(l), Some(r)) => transfer::compare(target, pass, l, r).await.map(Some),
                _ => Ok(None),
            },
            AssetPlan::Conflict => Ok(Some(Outcome::Conflict)),
            AssetPlan::Skip(s) => Ok(Some(Outcome::Skipped(s))),
            AssetPlan::Deleted(deleted_on) => {
                let seen = Seen {
                    name,
                    local,
                    remote,
                    entry,
                    prior: prior.and_then(|p| p.get(name)),
                };
                let verdict = seen.judge(mirror, tag, deleted_on, trigger);
                match verdict {
                    AssetVerdict::Leave(s) => Ok(Some(Outcome::Skipped(s))),
                    AssetVerdict::Conflict => {
                        status.insert(
                            name.to_string(),
                            ReleaseSyncState::Skipped(DELETE_CONFLICT_TEXT.to_string()),
                        );
                        report.asset_conflicts.push((tag.to_string(), name.to_string()));
                        continue;
                    }
                    verdict @ (AssetVerdict::Delete | AssetVerdict::Queue) => {
                        let Some(doomed) = seen.doomed() else {
                            status.insert(name.to_string(), ReleaseSyncState::Error("nothing to delete".into()));
                            continue;
                        };
                        candidates.push(Candidate::new(
                            tag,
                            Some(name),
                            doomed,
                            matches!(verdict, AssetVerdict::Queue),
                        ));
                        continue;
                    }
                }
            }
            AssetPlan::Forget => target.put_asset_entry(name, None).await.map(|()| None),
        };
        match result {
            Ok(None) => {}
            Ok(Some(Outcome::Synced(written))) => {
                if let Some(side) = written {
                    report.assets_written.push((tag.to_string(), name.to_string(), side));
                }
            }
            Ok(Some(Outcome::Skipped(s))) => skip(&mut status, s),
            Ok(Some(Outcome::Conflict)) => {
                status.insert(name.to_string(), ReleaseSyncState::Skipped(CONFLICT_TEXT.to_string()));
                report.asset_conflicts.push((tag.to_string(), name.to_string()));
            }
            Err(e) => {
                if let Some(postponed) = limited_until(&e) {
                    report.postponed = Some(postponed);
                    break;
                }
                let error = redact(mirror, &e);
                warn!(repo = %target.resolved.uid, mirror = %mirror.id, tag, asset = name, %error, "release asset sync failed");
                target.record_asset_failure(name, &error, now).await;
                status.insert(name.to_string(), ReleaseSyncState::Error(error.clone()));
                report.errors.push((tag.to_string(), format!("asset {name}: {error}")));
            }
        }
    }
    cap_status(status, counted)
}

/// Keeps at most [`MAX_ASSET_STATUS_PER_RELEASE`] entries, errors and the
/// states the deletion logic reads back first, and records how many assets
/// went uncounted under [`OMITTED_KEY`].
fn cap_status(
    mut status: BTreeMap<String, ReleaseSyncState>,
    mut omitted: usize,
) -> BTreeMap<String, ReleaseSyncState> {
    if status.len() > MAX_ASSET_STATUS_PER_RELEASE {
        let sticky = |state: &ReleaseSyncState| match state {
            ReleaseSyncState::Skipped(text) => text == IMMUTABLE_TEXT || text == delete::BLOCKED_TEXT,
            ReleaseSyncState::Error(_) => true,
            ReleaseSyncState::InSync => false,
        };
        let mut keep: Vec<String> = status
            .iter()
            .filter(|(_, state)| sticky(state))
            .map(|(name, _)| name.clone())
            .collect();
        keep.extend(
            status
                .iter()
                .filter(|(_, state)| !sticky(state))
                .map(|(name, _)| name.clone()),
        );
        keep.truncate(MAX_ASSET_STATUS_PER_RELEASE);
        let before = status.len();
        status.retain(|name, _| keep.contains(name));
        omitted += before - status.len();
    }
    if omitted > 0 {
        status.insert(
            OMITTED_KEY.to_string(),
            ReleaseSyncState::Skipped(format!(
                "{omitted} more assets are waiting, held back by the direction, or not shown"
            )),
        );
    }
    status
}
