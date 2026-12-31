//! Brings a repo's packs back under names of their own.
//!
//! A repack lists the packs it will delete, fences the refs and only then reads
//! them ([`crate::maintenance::repack`]). What is uploaded later under a name
//! of that list goes with the old packs, and with it the objects that only the
//! restored refs need. So a pack is written under a name that no such list can
//! have, and is sealed again for it, since the key is the AAD.
//!
//! A new name each time would add a copy of the repo with every restore. A name
//! therefore starts with a hash of the one it was copied from, by which the
//! next restore finds the copy, and [`Reuse`] says which copies are safe to
//! count on.

use crate::backup::never_back::Sealed;
use crate::backup::snapshot;
use crate::crypto::{Cipher, CompressionStrategy};
use crate::storage::Backend;
use crate::storage::remote::PackCatalog;
use anyhow::{Context, Result, anyhow};
use futures::stream::{self, StreamExt};
use gitquarry_wire::without_contents;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Lower than for other objects: a pack being sealed again takes three times
/// its size of scratch space.
const CONCURRENCY: usize = 2;

pub(super) const PACK_WITHOUT_IDX: &str = "not restored: its .idx couldn't be, and git can't read a pack without it";

/// Which of the live copies of a pack a restore may leave in place of a new one.
pub(super) enum Reuse {
    /// Any. For a repo whose live refs already are the backup's, of which a
    /// repack keeps every object whatever packs it deletes, or that has no live
    /// refs, without which a repack deletes nothing.
    Any,
    /// Only one written by a restore that found the live refs at this etag. A
    /// repack that listed it gives the refs another etag afterwards, and then
    /// this restore can't store its own.
    SinceRefs(String),
}

/// The packs of one repo at both sides.
pub(super) struct Packs<'a> {
    pub(super) backup: Sealed<'a>,
    /// Before the live key in the backup's: a snapshot's directory with its
    /// trailing `/`, or nothing for a replica.
    pub(super) backup_prefix: &'a str,
    pub(super) live: Sealed<'a>,
    pub(super) uid: &'a str,
    pub(super) dry_run: bool,
}

/// What [`Packs::restore`] wrote, or in a dry run would write.
#[derive(Default)]
pub(super) struct RestoredPacks {
    pub(super) objects: u64,
    pub(super) bytes: u64,
    /// Packs of the backup that are live and intact, and so weren't written.
    pub(super) kept: u64,
    /// `key: error`, by the key the object had when it was backed up. The refs
    /// of the backup must not be stored if there is any.
    pub(super) failures: Vec<String>,
    /// From the names in the backup to the live ones, where they differ.
    pub(super) renamed: HashMap<String, String>,
}

/// The sizes of a pack's files.
struct Files {
    pack: u64,
    idx: Option<u64>,
}

/// A live name to write a pack under, and which of its files.
struct Target {
    name: String,
    pack: bool,
    idx: bool,
}

struct RestoredPack {
    objects: u64,
    bytes: u64,
    name: String,
}

/// Whether `key` is a file that [`Packs::restore`] takes care of. The packs of a
/// publish mirror are not: only a whole epoch of them is ever deleted.
pub(super) fn is_repo_pack(key: &str) -> bool {
    key.strip_prefix("repos/")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(_uid, tail)| tail.strip_prefix("objects/pack/"))
        .is_some_and(|file| !file.contains('/') && (file.ends_with(".pack") || file.ends_with(".idx")))
}

impl Packs<'_> {
    /// Restores every pack that the backup holds of the repo. The live refs must
    /// have been read before this call, and the ones stored afterwards only by a
    /// compare-and-swap on what was read.
    ///
    /// Never deletes a live pack. A damaged live copy is written over, since any
    /// sync of the repo reads every `.pack` there is.
    ///
    /// # Errors
    ///
    /// Either side couldn't be listed. Anything else is in
    /// [`RestoredPacks::failures`].
    pub(super) async fn restore(&self, reuse: &Reuse) -> Result<RestoredPacks> {
        let held = list(self.backup.backend, &format!("{}{}", self.backup_prefix, self.dir()))
            .await
            .context("listing the packs of the backup")?;
        let live = list(self.live.backend, &self.dir())
            .await
            .context("listing the live packs")?;
        let mut restored = RestoredPacks::default();
        let (held, live) = (&held, &live);
        let mut packs = stream::iter(copies_together(held))
            .map(|(original, names)| async move {
                let outcome = self.restore_pack(original, &names, held, live, reuse).await;
                (names, outcome)
            })
            .buffer_unordered(CONCURRENCY)
            .boxed();
        while let Some((names, outcome)) = packs.next().await {
            match outcome {
                Ok(pack) => {
                    restored.objects += pack.objects;
                    restored.bytes += pack.bytes;
                    restored.kept += u64::from(pack.objects == 0);
                    let renamed = names.into_iter().filter(|name| **name != pack.name);
                    restored
                        .renamed
                        .extend(renamed.map(|name| (name.clone(), pack.name.clone())));
                }
                Err(failures) => restored.failures.extend(failures),
            }
        }
        Ok(restored)
    }

    fn dir(&self) -> String {
        format!("repos/{}/objects/pack/", self.uid)
    }

    fn key(&self, name: &str, ext: &str) -> String {
        format!("{}{name}.{ext}", self.dir())
    }

    /// `names` are those that the backup holds the pack `original` under, that
    /// one first.
    async fn restore_pack(
        &self,
        original: &str,
        names: &[&String],
        held: &BTreeMap<String, Files>,
        live: &BTreeMap<String, Files>,
        reuse: &Reuse,
    ) -> Result<RestoredPack, Vec<String>> {
        let marks: Vec<String> = names.iter().map(|name| mark(name)).collect();
        let is_copy = |name: &String| names.contains(&name) || marks.iter().any(|mark| name.starts_with(mark));
        let mut targets = Vec::new();
        for (name, files) in live.iter().filter(|(name, _)| is_copy(name)) {
            targets.push(Target {
                name: name.clone(),
                pack: !self.is_intact(name, "pack", files.pack).await,
                idx: match files.idx {
                    Some(size) => !self.is_intact(name, "idx", size).await,
                    None => true,
                },
            });
        }
        let same_name = targets.iter().find(|target| target.name == original);
        let name = match (reuse, same_name.or(targets.first())) {
            (Reuse::SinceRefs(etag), _) => copy_name(original, etag),
            (Reuse::Any, Some(copy)) => copy.name.clone(),
            (Reuse::Any, None) => copy_name(original, &format!("{:032x}", rand::random::<u128>())),
        };
        if !targets.iter().any(|target| target.name == name) {
            targets.push(Target {
                name: name.clone(),
                pack: true,
                idx: true,
            });
        }
        targets.retain(|target| target.pack || target.idx);
        if targets.is_empty() {
            return Ok(RestoredPack {
                objects: 0,
                bytes: 0,
                name,
            });
        }
        let mut failures = Vec::new();
        for source in names {
            match self.write(source, held, live, &targets).await {
                Ok((objects, bytes)) => return Ok(RestoredPack { objects, bytes, name }),
                Err(failed) => failures.extend(failed),
            }
        }
        Err(failures)
    }

    async fn is_intact(&self, name: &str, ext: &str, size: u64) -> bool {
        let key = self.key(name, ext);
        let opened = snapshot::verify_one(self.live.backend, self.live.cipher, &key, size).await;
        if let Err(e) = &opened {
            tracing::warn!(target: "gitquarry_core::backup", key, error = %without_contents(e), "a live pack file is damaged");
        }
        opened.is_ok()
    }

    /// Writes `targets` from the pack `source` of the backup, and returns how
    /// many objects and bytes that was. Each `.pack` goes before its `.idx`, as
    /// in any upload, and none before the `.idx` is known to open.
    async fn write(
        &self,
        source: &str,
        held: &BTreeMap<String, Files>,
        live: &BTreeMap<String, Files>,
        targets: &[Target],
    ) -> Result<(u64, u64), Vec<String>> {
        let [pack_key, idx_key] = ["pack", "idx"].map(|ext| self.key(source, ext));
        let failed = |key: &str, e: &anyhow::Error| format!("{key}: {}", without_contents(e));
        let without_idx = || failed(&pack_key, &anyhow!(PACK_WITHOUT_IDX));
        let Some(files) = held.get(source) else {
            return Err(vec![without_idx()]);
        };
        let held_pack = format!("{}{pack_key}", self.backup_prefix);
        // A backup may lack an `.idx` that the live bucket still has.
        let (idx_from, held_idx, idx_size) = match (files.idx, live.get(source).and_then(|files| files.idx)) {
            (Some(size), _) => (&self.backup, format!("{}{idx_key}", self.backup_prefix), size),
            (None, Some(size)) => (&self.live, idx_key.clone(), size),
            (None, None) => return Err(vec![without_idx()]),
        };
        if let Err(e) = snapshot::verify_one(idx_from.backend, idx_from.cipher, &held_idx, idx_size).await {
            return Err(vec![failed(&idx_key, &e), without_idx()]);
        }
        if self.dry_run {
            snapshot::verify_one(self.backup.backend, self.backup.cipher, &held_pack, files.pack)
                .await
                .map_err(|e| vec![failed(&pack_key, &e)])?;
        }
        let (mut objects, mut bytes) = (0, 0);
        for target in targets {
            for (is_wanted, from, held_key, ext, size) in [
                (target.pack, &self.backup, &held_pack, "pack", files.pack),
                (target.idx, idx_from, &held_idx, "idx", idx_size),
            ] {
                if !is_wanted {
                    continue;
                }
                objects += 1;
                if self.dry_run {
                    bytes += size;
                    continue;
                }
                bytes += snapshot::restore_one(
                    from.backend,
                    from.cipher,
                    self.live.backend,
                    self.live.cipher,
                    held_key,
                    &self.key(&target.name, ext),
                    size,
                )
                .await
                .map_err(|e| vec![failed(&self.key(source, ext), &e)])?;
            }
        }
        Ok((objects, bytes))
    }
}

/// The packs directly under `dir`, by base name.
async fn list(backend: &dyn Backend, dir: &str) -> Result<BTreeMap<String, Files>> {
    let sizes: HashMap<String, u64> = backend
        .list_prefix(dir)
        .await?
        .into_iter()
        .filter_map(|(key, size)| Some((key.strip_prefix(dir)?.to_string(), size)))
        .collect();
    let packs = sizes.iter().filter_map(|(file, &pack)| {
        let name = file.strip_suffix(".pack").filter(|name| !name.contains('/'))?;
        let idx = sizes.get(&format!("{name}.idx")).copied();
        Some((name.to_string(), Files { pack, idx }))
    });
    Ok(packs.collect())
}

/// The packs of a backup, each with its own name first and then those of the
/// copies that restores made of it and a later backup took: restoring those too
/// would double the repo with every round of backup and restore.
fn copies_together(held: &BTreeMap<String, Files>) -> BTreeMap<&String, Vec<&String>> {
    let marks: HashMap<String, &String> = held.keys().map(|name| (mark(name), name)).collect();
    let original = |name: &String| marks.get(name.get(..MARK_LEN)?).copied();
    let mut packs: BTreeMap<&String, Vec<&String>> = BTreeMap::new();
    for name in held.keys() {
        let mut first = name;
        // A copy of a copy; bounded in case of names that point at each other.
        for _ in 0..held.len() {
            let Some(from) = original(first) else { break };
            first = from;
        }
        let names = packs.entry(first).or_insert_with(|| vec![first]);
        if name != first {
            names.push(name);
        }
    }
    packs
}

const HASH_START: usize = "pack-".len();
/// 80 bits: enough that no name starts like a copy of another by accident.
const MARK_LEN: usize = HASH_START + 20;

fn hash(parts: [&str; 2]) -> String {
    let digest = Sha256::digest(parts.join("\0").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// How the name of every copy of the pack `name` starts.
fn mark(name: &str) -> String {
    let mut mark = format!("pack-{}", hash(["restored", name]));
    mark.truncate(MARK_LEN);
    mark
}

/// The name of the copy of pack `name` that belongs to `occasion`. As long as
/// `name`'s own if that is a hash, since a stored pack's object format is read
/// off the length of its name.
fn copy_name(name: &str, occasion: &str) -> String {
    const SHA1: usize = HASH_START + 40;
    const SHA256: usize = HASH_START + 64;
    let mut copy = format!("{}{}", mark(name), hash([name, occasion]));
    copy.truncate(if name.len() == SHA256 { SHA256 } else { SHA1 });
    copy
}

/// The catalog `plain`, stored at `key`, with the names that its packs have now.
/// `None` if it can stay as it is.
///
/// # Errors
///
/// Packs were renamed and it isn't a catalog that this binary reads.
pub(super) fn rename_in_catalog(
    key: &str,
    plain: &[u8],
    renamed: &HashMap<String, String>,
) -> Result<Option<PackCatalog>> {
    if renamed.is_empty() {
        return Ok(None);
    }
    let mut catalog = PackCatalog::decode(key, plain)?;
    let names = catalog.packs.iter().map(|pack| &pack.name);
    let retired = catalog.retired.iter().map(|pack| &pack.name);
    if !names.chain(retired).any(|name| renamed.contains_key(name)) {
        return Ok(None);
    }
    let rename = |name: &mut String| {
        if let Some(now) = renamed.get(name) {
            name.clone_from(now);
        }
    };
    // Two copies of a pack are one now, and what is live in one entry must not
    // be up for deletion in another.
    let mut seen = HashSet::new();
    catalog.packs.iter_mut().for_each(|pack| rename(&mut pack.name));
    catalog.packs.retain(|pack| seen.insert(pack.name.clone()));
    catalog.retired.iter_mut().for_each(|pack| rename(&mut pack.name));
    catalog.retired.retain(|pack| seen.insert(pack.name.clone()));
    catalog.generation += 1;
    Ok(Some(catalog))
}

/// `catalog` as it is stored at `key`.
pub(super) fn seal_catalog(cipher: &Cipher, key: &str, catalog: &PackCatalog) -> Result<Vec<u8>> {
    let plain = rmp_serde::to_vec_named(catalog).context("encoding the pack catalog")?;
    cipher.seal(key, &plain, CompressionStrategy::None)
}
