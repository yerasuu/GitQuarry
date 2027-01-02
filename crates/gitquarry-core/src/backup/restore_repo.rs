//! Brings one repo back from a backup: the common case of a repo purged by
//! mistake, without writing anything of the rest of the instance.
//!
//! Each half of a backup supplies what only it holds:
//!
//! - The replica ([`super::replica`]) holds the repo's git data, LFS objects
//!   and release files at their own keys, sealed under this bucket's own data
//!   key, so they go back as the same ciphertext. Each one is still opened under
//!   its key before it is written, since a copy that skips the AEAD check would
//!   publish a corrupt replica object and the repo would only fail later, on the
//!   first clone. The packs are the exception: they are sealed again under new
//!   names, or a repack running meanwhile could delete them
//!   ([`super::restore_packs`]).
//! - A snapshot ([`super::snapshot`]) holds the repo's entities
//!   (`.conf/config.json`, merge requests, LFS locks, mirror configs) as they
//!   were at that run, and is re-sealed back under each live key. The replica
//!   carries them too, but only as of the last run, so it is the fallback
//!   when no snapshot holds the repo at all (snapshots switched off).
//!
//! A snapshot taken with `backup_snapshot_blobs` also holds the repo's git
//! data, LFS objects and release files; they are still taken from the
//! replica, so the packs and the `refs.json` naming them always come from
//! the same copy. Restoring the whole snapshot (`snapshot::restore`) is how
//! to take them from the snapshot instead.
//!
//! `refs.json` is read before anything is written and written last, and only
//! when every other object made it (kb note #30): refs pointing at a pack not
//! yet copied is a repo every clone fails on, while packs without refs are
//! just unreachable data the next run finds again. The pack catalog
//! `packs.json` follows the same rule one step earlier (decision #588): read
//! and checked up front, written after the packs, with the names they got, and
//! before `refs.json`.
//!
//! The redirects from the repo's former names come last, from the same place as
//! the entities ([`super::restore_redirects`]): they aren't under the repo's
//! prefix, and the repo works without them.
//!
//! What it leaves alone: permission grants live on the users and groups
//! (`User::repos`), which a purge never touches; the repo's name claim and
//! its owner/visible/permission indexes are derived, and rebuilding them is
//! `gitquarry backfill-repo-index`'s job (kb decision #7). Nothing is ever
//! deleted from the live bucket.

use crate::backup::authenticate;
use crate::backup::inventory::{self, Class};
use crate::backup::never_back::{self, Sealed};
use crate::backup::pager::KeyPages;
use crate::backup::replica::DEFAULT_CONCURRENCY;
use crate::backup::restore_config::{ConfigRestore, Deletion, RestoredVisibility};
use crate::backup::restore_guards::RestoredGuards;
use crate::backup::restore_issues::{self, IssueRestore, RestoredIssue};
use crate::backup::restore_mirrors::{self, RestoredMirror};
use crate::backup::restore_outbound::{self, OutboundKind, RestoredOutbound};
use crate::backup::restore_packs::{self, PACK_WITHOUT_IDX, Packs, Reuse};
use crate::backup::restore_publish;
use crate::backup::restore_redirects::{self, Held};
use crate::backup::stricter::StricterRestore;
use crate::backup::{restore_blobs, restore_missing, snapshot};
use crate::crypto::Cipher;
use crate::migrations;
use crate::storage::entities::RepoConfig;
use crate::storage::remote::{MANIFEST_SUFFIX, Manifest, PACK_CATALOG_SUFFIX, PackCatalog};
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, INDEX_PREFIX, REPOS_PREFIX, get_json, settings};
use crate::validate::validate_lfs_oid;
use anyhow::{Context, Result, bail};
use futures::future;
use futures::stream::{self, Stream, StreamExt, TryStreamExt};
use gitquarry_wire::without_contents;
use s3db::Entity;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use tempfile::TempPath;

/// Same cut-off as the replica's: above it an object streams through a
/// scratch file instead of memory.
const INLINE_MAX_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Reads and checks everything, writes nothing.
    DryRun,
    /// Restores, unless that would change a live ref: [`RefsDiffer`], or
    /// [`ReposDiffer`](super::restore_refs::ReposDiffer) for a whole snapshot.
    Apply,
    /// Restores and puts the live refs back to the backup's, whatever they are.
    ApplyOverRefs,
    /// Restores a whole snapshot, except the git data of each repo with a live
    /// ref that isn't the snapshot's. [`restore_repo`] takes it as `Apply`.
    ApplyKeepRefs,
}

/// [`Mode::Apply`] refused, with nothing written, because these live refs
/// aren't the backup's: they hold work or deletions made since, which the
/// restore would undo.
#[derive(Debug)]
pub struct RefsDiffer(pub Vec<String>);

impl std::fmt::Display for RefsDiffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the live repo's refs differ from the backup's: {}",
            self.0.join(", ")
        )
    }
}

impl std::error::Error for RefsDiffer {}

/// Where a restore takes the repo's entity keys from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntitySource {
    Snapshot(String),
    /// No snapshot holds the repo's config: the replica's copy, i.e. the
    /// state at the last backup run.
    Replica,
}

/// What [`restore_repo`] wrote, or under [`Mode::DryRun`] would write.
#[derive(Debug)]
pub struct RepoRestoreReport {
    pub entities_from: EntitySource,
    /// The snapshot in `entities_from` is incomplete, so entities of the repo
    /// may be missing from it.
    pub snapshot_incomplete: bool,
    /// Incomplete snapshots, newest first, that hold a later config of the
    /// repo than the complete one that was used instead.
    pub passed_over: Vec<String>,
    /// Packs, `packs.json`, LFS objects, release files and unclassified keys
    /// copied from the replica. `refs.json` is not counted here.
    pub replica_objects: u64,
    pub replica_bytes: u64,
    /// LFS objects left as they are: the live bucket already holds them intact.
    pub lfs_kept: u64,
    /// Packs not written, for the same reason.
    pub packs_kept: u64,
    pub entity_objects: u64,
    /// `false` when the replica holds no `refs.json` for the repo (it was
    /// never pushed to), or when it was withheld because of `failures`.
    pub refs_restored: bool,
    /// Refs that the restore moves back, drops or brings back, because the live
    /// repo and the backup don't have them at the same commit; `HEAD` if the
    /// default branch differs. Empty when there is no live `refs.json` or it
    /// can't be read, which is a reason to restore it.
    pub refs_changed: Vec<String>,
    /// The backed-up config carried `deleted_at`: the repo was soft-deleted
    /// before its purge, and the restore clears it so the repo serves again.
    pub undeleted: bool,
    /// `key: error` per object that couldn't be restored. Non-empty means
    /// `refs.json` was not written and the repo isn't usable yet; running
    /// the restore again retries everything.
    pub failures: Vec<String>,
    /// LFS objects and release assets that the restored repo names and that
    /// neither the replica nor the live bucket holds. Not failures: running the
    /// restore again wouldn't find them. Empty when there are `failures`.
    pub missing: Vec<String>,
    /// Why `missing` may be short, one line per check that couldn't be made.
    pub unchecked: Vec<String>,
    /// The repo's former names that redirect to it again. Not the ones that
    /// something else has taken or left since. Empty when there are `failures`.
    ///
    /// Under [`EntitySource::Replica`] one may have ended before the repo was
    /// purged: the replica keeps what the source deletes, and only a run made
    /// while something else held the name takes the redirect off it.
    pub redirects: Vec<String>,
    /// One line per redirect that couldn't be read or written. The repo is
    /// restored all the same; one that can't be read in the backup may be
    /// another repo's.
    pub redirect_failures: Vec<String>,
    /// The issues that are or may be confidential now and that the backup would have
    /// published, and what becomes of each.
    pub issues: Vec<RestoredIssue>,
    /// Set if the backup would have left the repo more open than it is now.
    pub visibility: Option<RestoredVisibility>,
    /// Set if the repo doesn't get back the owner or the looser rules that the backup
    /// has.
    pub guards: Option<RestoredGuards>,
    /// The publish mirrors that don't come back as the backup has them, so as not to
    /// publish more than they do now, and what becomes of each.
    pub mirrors: Vec<RestoredMirror>,
    /// The webhooks that don't come back as the backup has them, and what becomes of
    /// each.
    pub webhooks: Vec<RestoredOutbound>,
    /// The same of the external mirrors.
    pub external_mirrors: Vec<RestoredOutbound>,
}

/// What [`restore_repo`] has to say of an entity that it didn't simply write back.
enum Told {
    Mirror(RestoredMirror),
    Webhook(RestoredOutbound),
    ExternalMirror(RestoredOutbound),
}

/// The keys of one repo, built once from its uid.
struct RepoKeys {
    prefix: String,
    config: String,
    refs: String,
    catalog: String,
    /// `.conf/index/mirrors-enabled/<uid>.json` lives outside the repo
    /// prefix and has no rebuild path (`backup::inventory` classifies it as
    /// an entity); without it a restored repo's enabled mirrors never sync.
    mirrors_index: String,
}

impl RepoKeys {
    fn new(uid: &Uid) -> Result<Self> {
        let prefix = format!("{REPOS_PREFIX}/{uid}/");
        Ok(RepoKeys {
            config: RepoConfig::COLLECTION.key(uid.as_str())?,
            refs: format!("{prefix}{MANIFEST_SUFFIX}"),
            catalog: format!("{prefix}{PACK_CATALOG_SUFFIX}"),
            mirrors_index: format!("{INDEX_PREFIX}/mirrors-enabled/{uid}.json"),
            prefix,
        })
    }
}

/// Restores repo `uid` into `live` from the backup at `backup` (a replica
/// destination, which also holds the snapshots). `snapshot_id` picks the
/// snapshot the entities come from; `None` takes the newest complete one
/// holding the repo's config, else the newest incomplete one that does, else
/// the replica's own copy.
///
/// The caller must have validated `uid` (`validate::validate_repo_uid`).
/// Overwrites the repo's live objects, except an LFS object that is live and
/// intact, who may read an issue that is confidential now
/// ([`RepoRestoreReport::issues`]) and whom the repo is closed to
/// ([`RepoRestoreReport::visibility`]), its owner and protections
/// ([`RepoRestoreReport::guards`]) and a publish mirror that publishes less now
/// ([`RepoRestoreReport::mirrors`]) or a webhook or external mirror
/// ([`RepoRestoreReport::webhooks`], [`RepoRestoreReport::external_mirrors`]), and only if its live refs are the backup's or in
/// [`Mode::ApplyOverRefs`]. The packs come back under new names, unless the live
/// ones are intact and the live refs are the backup's; those of the live repo
/// that the restored refs don't need stay until the next repack.
///
/// Afterwards it looks for what the restored repo names and nobody holds
/// ([`RepoRestoreReport::missing`]), which takes a second download of the
/// replica's packs into a temporary directory.
///
/// # Errors
///
/// Before anything is written: the backup and `live` don't share their
/// `.conf/encryption.json` (the replica's ciphertext wouldn't open here),
/// the backup holds no config for the repo, or its config or `refs.json`
/// doesn't decrypt under `cipher`, or its `packs.json` doesn't decrypt or is
/// of a format this binary doesn't read. A decrypt failure is never worked
/// around. In [`Mode::Apply`] and [`Mode::ApplyKeepRefs`], also a [`RefsDiffer`],
/// and a replica whose reader floor is above this binary's data revision.
/// After writing started: a failed listing, a failure clearing
/// `deleted_at`, or a live `refs.json` that changed since the restore began,
/// which is then left as it is. A single object's failure, including a replica object that
/// doesn't decrypt under its own key, is reported in
/// [`RepoRestoreReport::failures`] instead, and withholds `refs.json`. So does a
/// `.pack` left out because its `.idx` neither was restored nor is live.
pub async fn restore_repo(
    backup: &Arc<dyn Backend>,
    live: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    snapshot_id: Option<&str>,
    mode: Mode,
) -> Result<RepoRestoreReport> {
    let dry_run = mode == Mode::DryRun;
    ensure_same_data_key(backup.as_ref(), live.as_ref()).await?;
    let keys = RepoKeys::new(uid)?;
    let source = entity_source(backup, cipher, &keys.config, snapshot_id).await?;
    let source_prefix = match &source.from {
        EntitySource::Snapshot(id) => format!("{}/", snapshot::snapshot_prefix(id)?),
        EntitySource::Replica => String::new(),
    };

    let (config, config_etag) =
        get_json::<RepoConfig>(backup.as_ref(), &format!("{source_prefix}{}", keys.config), cipher)
            .await
            .context("decrypting the repo's backed-up config")?;
    if config_etag.is_none() {
        bail!("the backup holds no config for repo {uid}: nothing to restore");
    }
    let (refs_sealed, refs_etag) = backup
        .get(&keys.refs)
        .await
        .context("reading the replica's refs.json")?;
    let backed_up = match refs_etag {
        Some(_) => Some(decode_refs(cipher, &keys.refs, &refs_sealed).context("decrypting the replica's refs.json")?),
        None => None,
    };
    let refs = backed_up.is_some().then_some(refs_sealed);
    let (live_sealed, live_refs_etag) = live.get(&keys.refs).await.context("reading the live refs.json")?;
    let compared = match (&backed_up, &live_refs_etag) {
        (Some(backed_up), Some(_)) => match decode_refs(cipher, &keys.refs, &live_sealed) {
            Ok(current) => Some(differing(&current, backed_up)),
            Err(e) => {
                tracing::warn!(target: "gitquarry_core::backup", %uid, error = %e, "the live refs.json is damaged");
                None
            }
        },
        _ => None,
    };
    let reuse = match &live_refs_etag {
        Some(etag) if compared.as_ref().is_none_or(|differing| !differing.is_empty()) => Reuse::SinceRefs(etag.clone()),
        _ => Reuse::Any,
    };
    let refs_changed = compared.unwrap_or_default();
    if matches!(mode, Mode::Apply | Mode::ApplyKeepRefs) && !refs_changed.is_empty() {
        return Err(RefsDiffer(refs_changed).into());
    }
    let catalog = read_catalog(backup.as_ref(), cipher, &keys.catalog).await?;

    let mut report = RepoRestoreReport {
        entities_from: source.from,
        snapshot_incomplete: source.incomplete,
        passed_over: source.passed_over,
        replica_objects: 0,
        replica_bytes: 0,
        lfs_kept: 0,
        packs_kept: 0,
        entity_objects: 0,
        refs_restored: false,
        refs_changed,
        undeleted: config.deleted_at.is_some(),
        failures: Vec::new(),
        missing: Vec::new(),
        unchecked: Vec::new(),
        redirects: Vec::new(),
        redirect_failures: Vec::new(),
        issues: Vec::new(),
        visibility: None,
        guards: None,
        mirrors: Vec::new(),
        webhooks: Vec::new(),
        external_mirrors: Vec::new(),
    };

    let to = Sealed {
        backend: live.as_ref(),
        cipher,
    };
    let replica = Sealed {
        backend: backup.as_ref(),
        cipher,
    };
    let may_be_confidential =
        restore_issues::may_hold_confidential(to).await || restore_issues::may_hold_confidential(replica).await;
    if !dry_run {
        inherit_reader_floor(backup.as_ref(), live.as_ref(), cipher).await?;
    }

    let packs = Packs {
        backup: replica,
        backup_prefix: "",
        live: to,
        uid: uid.as_str(),
        dry_run,
    };
    let packs = packs.restore(&reuse).await?;
    report.replica_objects += packs.objects;
    report.replica_bytes += packs.bytes;
    report.packs_kept = packs.kept;
    report.failures.extend(packs.failures);

    let mut restored_idx: HashSet<String> = HashSet::new();
    // The copies overlap, and a `.pack` may only follow its own `.idx`.
    for packs in [false, true] {
        let blobs = keys_under(backup, &keys.prefix).try_filter(|(key, _)| {
            future::ready(
                *key != keys.refs
                    && *key != keys.catalog
                    && !restore_packs::is_repo_pack(key)
                    && idx_of_pack(key).is_some() == packs
                    && matches!(
                        inventory::classify(key),
                        Class::Git | Class::Lfs | Class::Releases | Class::Unknown
                    ),
            )
        });
        let mut copied_idx = Vec::new();
        {
            let restored_idx = &restored_idx;
            let mut copies = std::pin::pin!(
                blobs
                    .map_ok(|(key, size)| async move {
                        let outcome = match (lfs_oid(&key), idx_of_pack(&key)) {
                            (Some(oid), _) => {
                                restore_lfs(backup.as_ref(), live.as_ref(), dry_run, cipher, &key, oid).await
                            }
                            (None, Some(idx))
                                if !restored_idx.contains(&idx)
                                    && !restore_blobs::stored(live.as_ref(), &idx).await? =>
                            {
                                Err(anyhow::anyhow!(PACK_WITHOUT_IDX))
                            }
                            (None, _) => {
                                let dest = (!dry_run).then_some(live.as_ref());
                                copy_raw(backup.as_ref(), dest, cipher, &key, size).await.map(Some)
                            }
                        };
                        Ok::<_, anyhow::Error>((key, outcome))
                    })
                    .try_buffer_unordered(DEFAULT_CONCURRENCY)
            );
            while let Some((key, outcome)) = copies.try_next().await? {
                match outcome {
                    Ok(Some(bytes)) => {
                        report.replica_objects += 1;
                        report.replica_bytes += bytes;
                        if key.ends_with(".idx") {
                            copied_idx.push(key);
                        }
                    }
                    Ok(None) => report.lfs_kept += 1,
                    Err(e) => report.failures.push(format!("{key}: {}", without_contents(&e))),
                }
            }
        }
        restored_idx.extend(copied_idx);
    }

    let from_snapshot = !source_prefix.is_empty();
    let source_prefix = source_prefix.as_str();
    let of_config = ConfigRestore {
        backup: replica,
        prefix: source_prefix,
        live: to,
        // `undelete` takes it off once the rest is there.
        deletion: Deletion::Keep,
        dry_run,
    };
    // Before what the repo may have held while it was more closed.
    let full_name = match of_config.restore(uid).await {
        Ok(config) => {
            report.entity_objects += 1;
            report.visibility = config.visibility;
            report.guards = config.guards;
            config.full_name
        }
        Err(e) => {
            report.failures.push(format!(
                "{}: {}; {}",
                keys.config,
                without_contents(&e),
                snapshot::CONFIG_FAILED
            ));
            return Ok(report);
        }
    };
    let of_repo = IssueRestore {
        backup,
        cipher,
        prefix: source_prefix,
        live: to,
        uid: uid.as_str(),
        may_be_confidential,
        dry_run,
    };
    let mut issues = of_repo.restore().await?;
    report.entity_objects += issues.objects;
    report.failures.append(&mut issues.failures);
    report.issues.append(&mut issues.issues);
    let (issues, of_repo, repo_prefix) = (&issues, &of_repo, keys.prefix.as_str());
    let stricter = &StricterRestore {
        backup: replica,
        prefix: source_prefix,
        live: to,
        dry_run,
    };
    let config_key = keys.config.as_str();
    let mut entities = std::pin::pin!(
        keys_under(backup, &format!("{source_prefix}{}", keys.prefix))
            .chain(keys_under(backup, &format!("{source_prefix}{}", keys.mirrors_index)))
            .try_filter_map(|(key, size)| {
                let live_key = key
                    .strip_prefix(source_prefix)
                    .filter(|live_key| inventory::classify(live_key) == Class::Entities && *live_key != config_key)
                    .filter(|live_key| {
                        !live_key
                            .strip_prefix(repo_prefix)
                            .is_some_and(|tail| issues.settles(tail))
                    })
                    .filter(|live_key| !restore_outbound::is_old_copy(live_key))
                    .filter(|live_key| restore_publish::mirror_of(live_key).is_none())
                    .map(str::to_string);
                future::ready(Ok(live_key.map(|live_key| (key, live_key, size))))
            })
            .map_ok(|(key, live_key, size)| async move {
                let dest = (!dry_run).then_some(live.as_ref());
                if restore_mirrors::is_mirror(&live_key) {
                    let (outcome, told) = match restore_mirrors::restore(stricter, &live_key).await {
                        Ok(mirror) => (Ok(size), mirror.map(Told::Mirror)),
                        Err(e) => (Err(e), None),
                    };
                    return Ok((live_key, outcome, told));
                }
                if restore_outbound::is_outbound(&live_key) {
                    let (outcome, told) = match restore_outbound::restore(stricter, &live_key).await {
                        Ok((OutboundKind::Webhook, told)) => (Ok(size), told.map(Told::Webhook)),
                        Ok((OutboundKind::Mirror, told)) => (Ok(size), told.map(Told::ExternalMirror)),
                        Err(e) => (Err(e), None),
                    };
                    return Ok((live_key, outcome, told));
                }
                let miscounted = live_key.strip_prefix(repo_prefix).filter(|tail| issues.miscounts(tail));
                if let (Some(tail), Some(_)) = (miscounted, dest) {
                    let outcome = of_repo.restore_milestone(tail, issues).await;
                    return Ok((live_key, outcome, None));
                }
                let outcome = match (from_snapshot, dest) {
                    (true, Some(live)) => {
                        snapshot::restore_one(backup.as_ref(), cipher, live, cipher, &key, &live_key, size).await
                    }
                    (true, None) => snapshot::verify_one(backup.as_ref(), cipher, &key, size).await,
                    (false, Some(live)) if never_back::applies_to(&live_key) => {
                        let [from, to] = [backup.as_ref(), live].map(|backend| Sealed { backend, cipher });
                        never_back::restore(from, &live_key, to, &live_key).await.map(|()| size)
                    }
                    (false, dest) => copy_raw(backup.as_ref(), dest, cipher, &live_key, size).await,
                };
                Ok::<_, anyhow::Error>((live_key, outcome, None))
            })
            .try_buffer_unordered(DEFAULT_CONCURRENCY)
    );
    let mut publishing = HashSet::new();
    while let Some((live_key, outcome, told)) = entities.try_next().await? {
        match told {
            Some(Told::Mirror(mirror)) => report.mirrors.push(mirror),
            Some(Told::Webhook(webhook)) => report.webhooks.push(webhook),
            Some(Told::ExternalMirror(mirror)) => report.external_mirrors.push(mirror),
            None => {}
        }
        match outcome {
            Ok(_) => {
                report.entity_objects += 1;
                publishing.extend(restore_mirrors::id_of(&live_key).map(str::to_string));
            }
            Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
        }
    }
    restore_published(backup, stricter, &keys.prefix, &publishing, &mut report).await?;

    if !report.failures.is_empty() {
        return Ok(report);
    }
    let catalog = match catalog {
        Some((sealed, plain)) => Some(
            match restore_packs::rename_in_catalog(&keys.catalog, &plain, &packs.renamed)? {
                Some(renamed) => restore_packs::seal_catalog(cipher, &keys.catalog, &renamed)?,
                None => sealed,
            },
        ),
        None => None,
    };
    let held = Held {
        backup,
        prefix: source_prefix,
        cipher,
    };
    if dry_run {
        if let Some(bytes) = &catalog {
            report.replica_objects += 1;
            report.replica_bytes += bytes.len() as u64;
        }
        report.refs_restored = refs.is_some();
        let redirects = restore_redirects::bring_back(&held, live.as_ref(), uid, &full_name, true).await;
        report.redirects = redirects.restored;
        report.redirect_failures = redirects.failures;
        look_for_missing(backup, live, cipher, &keys.prefix, &mut report).await;
        return Ok(report);
    }
    if report.undeleted {
        undelete(live.as_ref(), cipher, uid).await?;
    }
    if refs.is_some() {
        let (_, etag) = live.get(&keys.refs).await.context("reading the live refs.json")?;
        if etag != live_refs_etag {
            bail!("{REFS_CHANGED}");
        }
    }
    if let Some(bytes) = catalog {
        report.replica_bytes += overwrite(live.as_ref(), &keys.catalog, bytes)
            .await
            .context("writing packs.json")?;
        report.replica_objects += 1;
    }
    if let Some(bytes) = refs {
        put_refs(live.as_ref(), &keys.refs, bytes, live_refs_etag.as_deref()).await?;
        report.refs_restored = true;
    }
    let redirects = restore_redirects::bring_back(&held, live.as_ref(), uid, &full_name, false).await;
    report.redirects = redirects.restored;
    report.redirect_failures = redirects.failures;
    look_for_missing(backup, live, cipher, &keys.prefix, &mut report).await;
    Ok(report)
}

/// Brings back what the publish mirrors `of` remember of their public side, as the
/// replica has it. The snapshot may have less of it, and has to add only what the
/// replica lacks.
async fn restore_published(
    backup: &Arc<dyn Backend>,
    from_source: &StricterRestore<'_>,
    repo_prefix: &str,
    of: &HashSet<String>,
    report: &mut RepoRestoreReport,
) -> Result<()> {
    if of.is_empty() {
        return Ok(());
    }
    let from_replica = StricterRestore {
        prefix: "",
        ..*from_source
    };
    let mut settled = HashSet::new();
    for from in [&from_replica, from_source] {
        for state in restore_publish::PREFIXES {
            let keys = keys_under(backup, &format!("{}{repo_prefix}{state}", from.prefix))
                .map_ok(|(key, _size)| key.strip_prefix(from.prefix).map(str::to_string));
            let mut restored = std::pin::pin!(
                keys.try_filter_map(|live_key| {
                    let of_these = live_key
                        .filter(|key| restore_publish::mirror_of(key).is_some_and(|id| of.contains(id)))
                        .filter(|key| settled.insert(key.clone()));
                    future::ready(Ok(of_these))
                })
                .map_ok(|live_key| async move {
                    let outcome = restore_publish::restore(from, &live_key).await;
                    Ok::<_, anyhow::Error>((live_key, outcome))
                })
                .try_buffer_unordered(DEFAULT_CONCURRENCY)
            );
            while let Some((live_key, outcome)) = restored.try_next().await? {
                match outcome {
                    Ok(written) => report.entity_objects += u64::from(written),
                    Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
                }
            }
        }
    }
    Ok(())
}

/// The key of the `.idx` that goes with the pack at `key`, `None` if `key` isn't
/// a `.pack`. For a publish mirror's packs, as a repo's own go through
/// [`super::restore_packs`].
pub(super) fn idx_of_pack(key: &str) -> Option<String> {
    let base = key.strip_suffix(".pack").filter(|key| key.contains("/objects/pack/"))?;
    Some(format!("{base}.idx"))
}

pub(super) const REFS_CHANGED: &str = "someone pushed to the repo while it was being restored, so its refs.json was left as it \
                            is; run the restore again to see what it would undo";

pub(super) fn decode_refs(cipher: &Cipher, key: &str, sealed: &[u8]) -> Result<Manifest> {
    let plain = cipher.open(key, sealed)?;
    rmp_serde::from_slice(&plain).with_context(|| format!("{key} is invalid"))
}

pub(super) fn differing(live: &Manifest, backed_up: &Manifest) -> Vec<String> {
    let head = (live.head != backed_up.head).then(|| "HEAD".to_string());
    let refs: BTreeSet<&String> = live.refs.keys().chain(backed_up.refs.keys()).collect();
    let refs = refs
        .into_iter()
        .filter(|name| live.refs.get(*name) != backed_up.refs.get(*name));
    head.into_iter().chain(refs.cloned()).collect()
}

/// Writes the backed-up `refs.json` over the live one only if that is still
/// the one read before the restore: unlike the other objects, a newer one
/// holds pushes that the operator hasn't been told about.
pub(super) async fn put_refs(live: &dyn Backend, key: &str, bytes: Vec<u8>, expected_etag: Option<&str>) -> Result<()> {
    let written = live
        .put_cas(key, bytes.clone(), expected_etag)
        .await
        .context("writing refs.json")?;
    // A write that landed but whose answer was lost is sent again by the S3
    // client and comes back as a conflict with itself.
    if written == Cas::Conflict && live.get(key).await.context("reading the live refs.json")?.0 != bytes {
        bail!("{REFS_CHANGED}");
    }
    Ok(())
}

/// Fills in [`RepoRestoreReport::missing`]. The repo is restored by now, so a
/// check that can't be made is a line for the operator, never an error.
async fn look_for_missing(
    backup: &Arc<dyn Backend>,
    live: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    repo_prefix: &str,
    report: &mut RepoRestoreReport,
) {
    match restore_missing::release_assets(backup, live.as_ref(), cipher, repo_prefix).await {
        Ok(missing) => report.missing.extend(missing),
        Err(e) => report
            .unchecked
            .push(format!("release assets: {}", without_contents(&e))),
    }
    if !report.refs_restored {
        return;
    }
    match restore_missing::lfs_objects(backup, live, cipher, repo_prefix).await {
        Ok(missing) => report.missing.extend(missing),
        Err(e) => report.unchecked.push(format!(
            "git history and the LFS objects it points to: {}",
            without_contents(&e)
        )),
    }
}

/// The oid of an LFS object's key, `repos/<uid>/lfs/<oid>`.
fn lfs_oid(key: &str) -> Option<&str> {
    let (_uid, tail) = key.strip_prefix("repos/")?.split_once('/')?;
    tail.strip_prefix("lfs/").filter(|oid| validate_lfs_oid(oid).is_ok())
}

/// Restores one LFS object unless the live one already hashes to `oid`: a
/// replica object can open under its key and still hold something else, and it
/// must not take the place of good content. Returns the bytes written, `None`
/// when the live object stays.
///
/// # Errors
///
/// The live object can't be read, or the replica's one doesn't decrypt or
/// doesn't hash to `oid`. Nothing is written then.
async fn restore_lfs(
    backup: &dyn Backend,
    live: &dyn Backend,
    dry_run: bool,
    cipher: &Cipher,
    key: &str,
    oid: &str,
) -> Result<Option<u64>> {
    if restore_blobs::stored(live, key).await? {
        let current = scratch_file()?;
        live.get_stream(key, &current)
            .await
            .context("reading the live object")?;
        match restore_blobs::verify(cipher, key, oid, &current).await {
            Ok(()) => return Ok(None),
            Err(e) => {
                tracing::warn!(target: "gitquarry_core::backup", key, error = %e, "the live LFS object is damaged");
            }
        }
    }
    let sealed = scratch_file()?;
    backup
        .get_stream(key, &sealed)
        .await
        .context("reading the backup object")?;
    restore_blobs::verify(cipher, key, oid, &sealed).await?;
    let bytes = tokio::fs::metadata(&sealed)
        .await
        .context("measuring the backup object")?
        .len();
    if !dry_run {
        live.put_stream(key, &sealed).await.context("writing the live object")?;
    }
    Ok(Some(bytes))
}

/// The live bucket may never have held what the replica gives back, so it needs
/// the replica's reader floor too. To be called before anything of the replica is
/// written to it.
///
/// # Errors
///
/// The replica's data version can't be read or asks for a later release, or the
/// live one can't be written.
pub(super) async fn inherit_reader_floor(replica: &dyn Backend, live: &dyn Backend, cipher: &Cipher) -> Result<()> {
    let held = migrations::stored_version(replica, cipher)
        .await
        .context("reading the replica's data version")?;
    migrations::raise_reader_floor(live, cipher, held.min_reader).await
}

/// The replica's `packs.json`, sealed as it stands and opened, or `None` when
/// the repo has none. Decoded only to refuse a catalog this binary can't read before
/// anything is written, rather than restoring one the restored repo then
/// fails on.
async fn read_catalog(backup: &dyn Backend, cipher: &Cipher, key: &str) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let (sealed, etag) = backup.get(key).await.context("reading the replica's packs.json")?;
    if etag.is_none() {
        return Ok(None);
    }
    let plain = cipher
        .open(key, &sealed)
        .context("decrypting the replica's packs.json")?;
    PackCatalog::decode(key, &plain)?;
    Ok(Some((sealed, plain)))
}

/// Read-only twin of `replica::ensure_same_data_key`, which would install
/// the config into an empty bucket: a dry run must not write, and a restore
/// into a bucket with another data key must fail before writing anything.
async fn ensure_same_data_key(backup: &dyn Backend, live: &dyn Backend) -> Result<()> {
    let key = s3db::bootstrap::ENCRYPTION_META_KEY;
    let (backup_conf, backup_etag) = backup
        .get(key)
        .await
        .with_context(|| format!("reading {key} from the backup"))?;
    let (live_conf, live_etag) = live
        .get(key)
        .await
        .with_context(|| format!("reading {key} from the live bucket"))?;
    if backup_etag.is_none() || live_etag.is_none() || backup_conf != live_conf {
        bail!(
            "the backup and the live bucket don't carry the same {key}, so the replica's objects \
             can't be opened here: a repo can only be restored from a replica of this same bucket"
        );
    }
    Ok(())
}

struct ChosenSource {
    from: EntitySource,
    /// [`RepoRestoreReport::snapshot_incomplete`].
    incomplete: bool,
    /// [`RepoRestoreReport::passed_over`].
    passed_over: Vec<String>,
}

async fn entity_source(
    backup: &Arc<dyn Backend>,
    cipher: &Cipher,
    config_key: &str,
    snapshot_id: Option<&str>,
) -> Result<ChosenSource> {
    let manifests = snapshot::list(backup, cipher).await?;
    if let Some(id) = snapshot_id {
        let key = format!("{}/{config_key}", snapshot::snapshot_prefix(id)?);
        let (_, etag) = backup.get(&key).await.context("reading the snapshot")?;
        if etag.is_none() {
            bail!("snapshot '{id}' holds no config for this repo");
        }
        return Ok(ChosenSource {
            from: EntitySource::Snapshot(id.to_string()),
            // One without a readable manifest never finished.
            incomplete: !manifests.iter().any(|manifest| manifest.id == id && manifest.complete),
            passed_over: Vec::new(),
        });
    }
    let mut incomplete = Vec::new();
    for manifest in manifests {
        let key = format!("{}/{config_key}", snapshot::snapshot_prefix(&manifest.id)?);
        let (_, etag) = backup.get(&key).await.context("reading the snapshot")?;
        if etag.is_none() {
            continue;
        }
        if manifest.complete {
            return Ok(ChosenSource {
                from: EntitySource::Snapshot(manifest.id),
                incomplete: false,
                passed_over: incomplete,
            });
        }
        incomplete.push(manifest.id);
    }
    let newest = incomplete.into_iter().next();
    Ok(ChosenSource {
        incomplete: newest.is_some(),
        from: newest.map_or(EntitySource::Replica, EntitySource::Snapshot),
        passed_over: Vec::new(),
    })
}

fn keys_under(backend: &Arc<dyn Backend>, prefix: &str) -> impl Stream<Item = Result<(String, u64)>> + use<> {
    stream::try_unfold(KeyPages::new(Arc::clone(backend), prefix), |mut pages| async move {
        Ok(pages.next().await?.map(|entry| (entry, pages)))
    })
}

/// A purged repo was soft-deleted first (`domain::repo::purge` refuses
/// otherwise), so any backup taken in its grace window carries `deleted_at`,
/// and git ssh/http refuse to serve a repo with it set.
async fn undelete(live: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<()> {
    let (current, etag) = settings::get_repo_config(live, uid.as_str(), cipher)
        .await
        .context("reading the restored repo config")?;
    let config = RepoConfig {
        deleted_at: None,
        // A backup taken mid-purge carries the claim; kept, it would make
        // any later soft delete of the restored repo impossible to undo.
        purge_started_at: None,
        ..current
    };
    match settings::put_repo_config(live, uid.as_str(), &config, etag.as_deref(), cipher)
        .await
        .context("clearing deleted_at on the restored repo config")?
    {
        Cas::Ok => {}
        Cas::Conflict => bail!("the repo config changed while it was being restored; run the restore again"),
    }
    settings::set_deleted_index(live, cipher, uid, false).await;
    Ok(())
}

/// Copies one object at its own key, ciphertext as-is, after opening it
/// under that key. Returns the bytes written. An object that doesn't open is
/// never written, so the live copy (if any) stays as it was. With no `dest`
/// (a dry run) it only opens the object and returns what would be written.
async fn copy_raw(src: &dyn Backend, dest: Option<&dyn Backend>, cipher: &Cipher, key: &str, size: u64) -> Result<u64> {
    if size > INLINE_MAX_BYTES {
        let tmp = scratch_file()?;
        src.get_stream(key, &tmp).await.context("reading the backup object")?;
        authenticate::file(cipher, key, &tmp).await?;
        let Some(dest) = dest else {
            return Ok(tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(size));
        };
        dest.put_stream(key, &tmp).await.context("writing the live object")?;
        return Ok(tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(size));
    }
    let (bytes, etag) = src.get(key).await.context("reading the backup object")?;
    if etag.is_none() {
        bail!("vanished from the backup mid-restore");
    }
    authenticate::bytes(cipher, key, &bytes).await?;
    match dest {
        Some(dest) => overwrite(dest, key, bytes).await,
        None => Ok(bytes.len() as u64),
    }
}

fn scratch_file() -> Result<TempPath> {
    Ok(tempfile::Builder::new()
        .prefix(".gitquarry-restore-")
        .tempfile()
        .context("creating a scratch file for the copy")?
        .into_temp_path())
}

/// Unconditional overwrite through CAS, so losing a write race is retried
/// instead of silently leaving the object un-restored.
pub(super) async fn overwrite(dest: &dyn Backend, key: &str, bytes: Vec<u8>) -> Result<u64> {
    let written = bytes.len() as u64;
    let (_, mut etag) = dest.get(key).await.context("reading the live object")?;
    for _ in 0..3 {
        match dest
            .put_cas(key, bytes.clone(), etag.as_deref())
            .await
            .context("writing the live object")?
        {
            Cas::Ok => return Ok(written),
            Cas::Conflict => etag = dest.get(key).await.context("reading the live object")?.1,
        }
    }
    bail!("too many write conflicts restoring it (gave up after 3 attempts)")
}
