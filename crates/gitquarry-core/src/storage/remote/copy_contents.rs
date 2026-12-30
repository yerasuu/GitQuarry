//! The copy of a repo's objects that a fork or a repo made from a template starts as.

use super::repo_store::PACK_PREFIX;
use super::{
    MANIFEST_SUFFIX, Manifest, PACK_CATALOG_SUFFIX, RELEASES_PREFIX, REPO_CONFIG_SUFFIX, Remote, seal_and_upload,
};
use crate::crypto::{Cipher, CompressionStrategy};
use crate::storage::{all_deleted, is_stored, list_all_keys};
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use std::collections::BTreeSet;
use std::sync::OnceLock;

/// How many objects [`Remote::copy_contents_to`] re-encrypts at once. Bounded,
/// not all-at-once: a repo with thousands of small objects (many old packs)
/// shouldn't open that many simultaneous connections to the backend.
const COPY_CONCURRENCY: usize = 8;
/// Each one past the first follows a repack that deleted packs during the one before.
const COPY_MAX_ATTEMPTS: u32 = 4;

impl Remote {
    /// Copies the objects under this repo's prefix to `dest`'s prefix,
    /// preserving each object's suffix (`objects/pack/x.pack` stays
    /// `objects/pack/x.pack`, just under the new prefix). Downloads, decrypts,
    /// re-encrypts, and re-uploads each one —
    /// NOT a server-side copy: [`crate::crypto::Cipher::seal`]/
    /// [`crate::crypto::Cipher::seal_stream`] both bind each object's
    /// ciphertext to its own key as AAD (specifically so
    /// ciphertext can't be replayed under a different key), so a raw
    /// same-bytes copy under a new prefix would leave every object
    /// undecryptable at its new key forever — `open` failing with "data
    /// was modified/moved from a different key" is that mismatch, not a
    /// corrupt bucket. Doesn't touch the source.
    ///
    /// Returns the manifest that `dest`'s packs are complete for, the only one
    /// the caller may store there: the source may be pushed to and repacked
    /// during the copy, and then neither one read before nor one read after
    /// has to match what was copied. Storing it is left to the caller, and so
    /// is `config.json`: they are what makes `dest` a repo and whose it is.
    ///
    /// The packs always go. Of the rest, only the objects whose suffix
    /// `inherited` accepts reach `dest`. A release asset deleted during the copy
    /// is left out.
    ///
    /// Writes `packs.json` last (decision #588), so `dest` never holds a
    /// catalog without its packs.
    ///
    /// # Errors
    ///
    /// This repo has no manifest or was purged meanwhile, an object couldn't be
    /// copied, or repacks kept replacing the packs. What `dest` holds by then
    /// is for the caller to remove; nothing more is written to it.
    pub async fn copy_contents_to(&self, dest: &Remote, inherited: impl Fn(&str) -> bool) -> Result<Manifest> {
        let manifest = self.copy_packs_to(dest).await?;

        // Listed after that manifest was read, so with every LFS object it needs.
        let root = self.key("");
        let packs = format!("{PACK_PREFIX}/");
        let mut suffixes: Vec<String> = list_all_keys(self.backend.as_ref(), &root)
            .await?
            .into_iter()
            .filter_map(|key| key.strip_prefix(&root).map(str::to_string))
            .filter(|suffix| {
                // Some S3 consoles create a zero-byte "folder" placeholder
                // when browsing/creating a path (key ends in `/`, at any
                // depth). gitquarry never writes one, and at least one
                // provider rejects a `PutObject` whose key ends in `/`.
                !suffix.is_empty()
                    && !suffix.ends_with('/')
                    && !suffix.starts_with(&packs)
                    && !matches!(suffix.as_str(), MANIFEST_SUFFIX | REPO_CONFIG_SUFFIX)
                    && inherited(suffix)
            })
            .collect();
        let catalog: Vec<String> = suffixes
            .extract_if(.., |suffix| suffix == PACK_CATALOG_SUFFIX)
            .collect();
        for stage in [suffixes, catalog] {
            self.copy_objects(dest, stage, &mut BTreeSet::new()).await?;
        }

        // A purge claims the repo before it deletes anything, so one that took
        // an object from under this copy is seen here. What it hadn't deleted
        // yet would otherwise pass for the whole repo.
        if self.discard_if_purged(&BTreeSet::new()).await? {
            bail!("the repo was purged while it was being copied");
        }
        Ok(manifest)
    }

    /// The git half of [`Self::copy_contents_to`]. `dest` ends with the packs of
    /// one moment of this repo: those copied before a repack replaced them go
    /// again, as they may hold what a force push took out of the repo.
    async fn copy_packs_to(&self, dest: &Remote) -> Result<Manifest> {
        let mut tried = BTreeSet::new();
        let mut copied = BTreeSet::new();
        let mut attempt = 1;
        let (mut manifest, mut files) = self.store().settled_packs().await?;
        loop {
            let missing = files.difference(&copied).cloned().collect();
            tried.extend(files.iter().cloned());
            let Err(e) = self.copy_objects(dest, missing, &mut copied).await else {
                break;
            };
            if attempt == COPY_MAX_ATTEMPTS {
                return Err(e);
            }
            attempt += 1;
            (manifest, files) = self.store().settled_packs().await?;
            let was_deleted = |file: &String| !copied.contains(file) && !files.contains(file);
            // A repack leaves packs behind if a ref needs any.
            let is_lost = files.is_empty() && !manifest.refs.is_empty();
            if is_lost || !tried.iter().any(was_deleted) {
                return Err(e);
            }
        }
        let replaced: Vec<String> = tried.difference(&files).map(|file| dest.key(file)).collect();
        if !replaced.is_empty() {
            dest.backend
                .delete_many(&replaced)
                .await
                .and_then(all_deleted)
                .context("deleting the copies of packs that a repack replaced meanwhile")?;
        }
        Ok(manifest)
    }

    /// Copies the objects at `suffixes` and adds to `copied` those that made it.
    ///
    /// # Errors
    ///
    /// The first failure, after which no other copy is started. Those under way
    /// end before this returns: an upload dropped half-way can still land after
    /// the caller has removed what was copied.
    async fn copy_objects(&self, dest: &Remote, suffixes: Vec<String>, copied: &mut BTreeSet<String>) -> Result<()> {
        let failure = OnceLock::new();
        let mut copies = stream::iter(suffixes)
            .map(|suffix| {
                let failure = &failure;
                async move {
                    if failure.get().is_some() {
                        return None;
                    }
                    match self.copy_object(dest, &suffix).await {
                        Ok(()) => Some(suffix),
                        Err(e) => {
                            // Only the first one is reported.
                            let _ = failure.set(e);
                            None
                        }
                    }
                }
            })
            .buffer_unordered(COPY_CONCURRENCY)
            .boxed();
        while let Some(done) = copies.next().await {
            copied.extend(done);
        }
        drop(copies);
        failure.into_inner().map_or(Ok(()), Err)
    }

    async fn copy_object(&self, dest: &Remote, suffix: &str) -> Result<()> {
        let src_key = self.key(suffix);
        let copy = self.reencrypt_object(&src_key, dest, &dest.key(suffix)).await;
        if copy.is_err()
            && suffix
                .strip_prefix(RELEASES_PREFIX)
                .is_some_and(|rest| rest.starts_with('/'))
            && !is_stored(self.backend.as_ref(), &src_key).await?
        {
            // `put_copied_releases` lists only the assets that are there.
            return Ok(());
        }
        copy
    }

    /// Downloads `src_key` (this repo's own — decrypted with `self.cipher`,
    /// `src_key` as AAD) and re-uploads it to `dest_key` on `dest`
    /// (re-encrypted with `dest.cipher`, `dest_key` as AAD — in practice
    /// always the same [`crate::crypto::Cipher`] instance, since one
    /// process only ever has one, but going through `dest`'s own field
    /// rather than `self`'s keeps this correct if that ever stops being
    /// true).
    ///
    /// Every object of a copy goes through here — not just
    /// packs/LFS/release-assets (sealed with [`Cipher::seal_stream`]), but
    /// also every small JSON entity (sealed with
    /// the plain, single-shot [`Cipher::seal`]) — and the two formats
    /// aren't interchangeable: `open_stream`ing a plain-`seal`ed object (or
    /// vice versa) fails outright ("not a gitquarry stream"), it doesn't
    /// silently produce garbage. [`Cipher::is_stream_sealed`] picks the
    /// matching pair per-object from its own first few bytes. The
    /// initial download still goes through a scratch tempfile either way
    /// (via `Backend::get_stream`), so a multi-gigabyte pack never gets
    /// fully buffered just to peek its header.
    async fn reencrypt_object(&self, src_key: &str, dest: &Remote, dest_key: &str) -> Result<()> {
        let ciphertext_tmp = tempfile::Builder::new()
            .prefix(".gitquarry-tmp-")
            .tempfile()
            .context("creating temp file for re-encryption")?
            .into_temp_path();
        self.backend.get_stream(src_key, &ciphertext_tmp).await?;

        let mut header = [0u8; 8];
        let header_len = {
            use tokio::io::AsyncReadExt;
            let mut f = tokio::fs::File::open(&ciphertext_tmp)
                .await
                .with_context(|| format!("reopening downloaded {src_key}"))?;
            f.read(&mut header)
                .await
                .with_context(|| format!("peeking downloaded {src_key}"))?
        };

        if Cipher::is_stream_sealed(&header[..header_len]) {
            let plaintext_tmp = tempfile::Builder::new()
                .prefix(".gitquarry-tmp-")
                .tempfile()
                .context("creating temp file for re-encryption")?
                .into_temp_path();
            self.cipher
                .open_stream(src_key, &ciphertext_tmp, &plaintext_tmp)
                .await?;
            seal_and_upload(dest.backend.as_ref(), dest_key, &dest.cipher, &plaintext_tmp).await?;
        } else {
            let sealed = tokio::fs::read(&ciphertext_tmp)
                .await
                .with_context(|| format!("reading downloaded {src_key}"))?;
            let plaintext = self.cipher.open(src_key, &sealed)?;
            let resealed = dest.cipher.seal(dest_key, &plaintext, CompressionStrategy::None)?;
            // `Conflict`: an earlier attempt at this copy already left it there.
            let _ = dest.backend.put_cas(dest_key, resealed, None).await?;
        }
        Ok(())
    }
}
