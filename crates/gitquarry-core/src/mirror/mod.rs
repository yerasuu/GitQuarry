//! Local bare mirror lifecycle: create it, install its `pre-receive` hook,
//! sync it against S3, and evict it once it's cold (see [`gc`]). Shared by
//! [`crate::app::AppContext::open_mirror`] (every transport goes through it
//! before touching a mirror) and every network server directly —
//! [`crate::git::ssh`] and [`crate::git::http`] launch `git upload-pack`/
//! `receive-pack` via [`spawn_git_subcommand`] the same way. [`hook`] (the
//! `pre-receive` hook this module's mirrors run through) is a separate
//! concern re-exported here for callers that reach it as
//! `mirror::run_pre_receive_hook`.

pub mod deleted_repo_sweep;
pub mod gc;
mod git_refusal;
mod hook;
mod hygiene;
pub mod peer;
pub mod policy;
mod push_commands;
pub mod recent;
mod ref_actor;

pub(crate) use git_refusal::{Landing, nested_ref};
pub use hook::{HOOK_CLIENT_TARGET, run_pre_receive_hook};
pub(crate) use hook::{PushTarget, RefUpdate, Refusal, Repository, check_push, receive, upload_new_objects};
pub(crate) use push_commands::{Commands, PushCommands};
pub(crate) use ref_actor::Protection;
pub use ref_actor::RefActor;

use crate::app::{AppContext, Mirror, ResolvedRepo};
use crate::git;
use crate::git::http::Credential;
use crate::git::remote_output::RemoteFlood;
use crate::storage::remote::Manifest;
use anyhow::{Context, Result};
use std::path::Path;
use std::process::Stdio;
use tokio::process::{Child, Command};

/// The hook point `gitquarry-mirror-external`'s sync engine plugs into —
/// core can't depend on that crate directly (it depends on core, for
/// `AppContext`/`storage`/`git`; the reverse would cycle), so this trait is
/// the seam: core defines *where* a sync needs to happen and *when*,
/// `gitquarry-server` (which already depends on both) wires the real
/// implementation into [`AppContext::mirror_sync`] at startup. `None` (no
/// binary/deploy wired it up, or the feature is compiled out) just means
/// nothing runs here — same "`None` = feature fully off" pattern
/// `AppContext.tracker` already establishes.
///
/// `#[async_trait]`/`dyn`-boxed rather than a generic: core has no concrete
/// type to name here at all — whether this is wired, and to what, is a
/// `gitquarry-server`-startup decision core never sees.
#[async_trait::async_trait]
pub trait MirrorSyncHook: Send + Sync {
    /// Called right before serving a clone/fetch (`upload-pack`) — see
    /// [`sync_external_before_serving`], including why a push is
    /// deliberately not one of the triggers.
    /// Implementations must never propagate an error or block
    /// indefinitely: a slow/unreachable external forge must never turn
    /// into a hung or failed git operation, the single most
    /// latency-sensitive path in core (`docs/external-mirror-concept.md`'s
    /// "never blocks basic git functions" invariant — enforcing the actual
    /// bound, e.g. a timeout, is this implementation's job now, not core's).
    async fn sync_before_serving(&self, ctx: &AppContext, resolved: &ResolvedRepo);

    /// Called by [`AppContext::open_mirror`], also on behalf of
    /// [`AppContext::keep_unsaved_refs`], for whoever is about to write to the
    /// repo, with `bare_repo` just brought to `synced_to` and its exclusive
    /// lock held. Versions that moved the served mirror before the manifest left
    /// refs in it that the bucket doesn't have, and they are only told apart
    /// until the next manifest write, which drops them: this is the last moment
    /// to keep them.
    ///
    /// Must not open the repo's mirror nor reach a forge, and logs its failures:
    /// the write goes on either way.
    async fn keep_unsaved_refs(
        &self,
        ctx: &AppContext,
        resolved: &ResolvedRepo,
        bare_repo: &Path,
        synced_to: &Manifest,
    );
}

/// Lets `#[derive(Debug)]` on [`AppContext`] cover its
/// `Option<Arc<dyn MirrorSyncHook>>` field without the trait itself needing
/// a `Debug` supertrait every implementation would have to satisfy.
impl std::fmt::Debug for dyn MirrorSyncHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<mirror sync hook>")
    }
}

/// Calls [`AppContext::mirror_sync`]'s hook, if any is wired, right before
/// serving a clone/fetch (`upload-pack`) — both [`crate::git::ssh`] and
/// [`crate::git::http`] call this immediately before their own
/// [`AppContext::open_mirror`] call, so a client sees the freshest state the
/// wired-in sync can produce.
///
/// Reads only: a push is deliberately *not* a trigger. Pulling from the
/// external side and then accepting the push means the pull may have moved
/// the branch first, leaving the pre-receive hook to reject the client's
/// push as stale — a sync nobody asked for breaking a valid push. Whatever
/// the push lands goes out on the next sweep regardless.
///
/// Skips entirely (zero overhead, not even the virtual call) when either no
/// hook is wired at all, or this repo has no enabled external mirror —
/// checked via the same indexed hint the periodic sweep's own repo
/// discovery uses, so the overwhelming majority of repos (no external
/// mirror configured) pay nothing beyond one indexed lookup.
pub async fn sync_external_before_serving(ctx: &AppContext, resolved: &ResolvedRepo) {
    let Some(hook) = &ctx.mirror_sync else {
        return;
    };
    if !crate::storage::settings::has_enabled_mirror(ctx.backend().as_ref(), &ctx.cipher, &resolved.uid).await {
        return;
    }
    hook.sync_before_serving(ctx, resolved).await;
}

/// Creates the local bare mirror if missing and installs the `pre-receive`
/// hook that syncs every push against S3 (with `exe_path` pointed to by
/// absolute path, so the hook doesn't depend on the binary being in PATH).
///
/// `format` is awaited only when the mirror has to be created, so a caller
/// can hand over a lookup that costs a bucket round trip
/// ([`stored_object_format`]) without paying it on every open. A mirror
/// already on disk keeps the format it was created in.
pub async fn ensure_bare_repo(
    bare_repo: &Path,
    exe_path: &Path,
    format: impl Future<Output = Result<git::ObjectFormat>>,
) -> Result<()> {
    if !bare_repo.join("HEAD").is_file() {
        git::init_bare(bare_repo, format.await?).await?;
    }
    git::disable_auto_maintenance(bare_repo).await?;

    let hooks_dir = bare_repo.join("hooks");
    tokio::fs::create_dir_all(&hooks_dir)
        .await
        .with_context(|| format!("creating {}", hooks_dir.display()))?;

    let hook_path = hooks_dir.join("pre-receive");
    let script = format!(
        "#!/bin/sh\nexec {} pre-receive-hook\n",
        shell_quote(&exe_path.to_string_lossy())
    );
    install_hook(&hook_path, script.into_bytes()).await
}

/// 0700: the hook runs our binary, we don't want another user on the system
/// to be able to rewrite it.
const HOOK_MODE: u32 = 0o700;

/// Every open of a mirror lands here, from several tasks at once and, in a
/// binary upgrade, from two binaries whose `exe_path` differs. Writing in
/// place would let a `git receive-pack` run an empty or truncated script and
/// reject the push, so the script goes to a temp file in the same directory,
/// gets its mode, and is renamed over the hook: `rename(2)` swaps the name
/// atomically, and a shell already reading the old script keeps the inode it
/// opened. Skipped when the hook already says the same thing, so
/// steady-state opens don't churn the file.
async fn install_hook(hook_path: &Path, script: Vec<u8>) -> Result<()> {
    if hook_is_current(hook_path, &script).await {
        return Ok(());
    }
    let hook_path = hook_path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = hook_path.parent().context("hook path has no parent directory")?;
        let mut tmp = tempfile::Builder::new()
            .prefix(".pre-receive.")
            .tempfile_in(dir)
            .with_context(|| format!("creating a temp file in {}", dir.display()))?;
        tmp.write_all(&script)
            .with_context(|| format!("writing {}", tmp.path().display()))?;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(HOOK_MODE))
            .with_context(|| format!("setting permissions on {}", tmp.path().display()))?;
        tmp.persist(&hook_path)
            .with_context(|| format!("replacing {}", hook_path.display()))?;
        Ok(())
    })
    .await
    .context("hook install task panicked")?
}

async fn hook_is_current(hook_path: &Path, script: &[u8]) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(current) = tokio::fs::read(hook_path).await else {
        return false;
    };
    let mode_ok = tokio::fs::metadata(hook_path)
        .await
        .is_ok_and(|m| m.permissions().mode() & 0o777 == HOOK_MODE);
    if !mode_ok {
        return false;
    }
    current == script
}

/// POSIX sh-style single-quoting, to put an arbitrary path into the hook
/// script without a `'` or a space breaking (or injecting into) the command.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The format the bucket's copy of a repo is in, read off its data: the
/// ids `refs.json` points at, or failing those (every ref deleted) the name
/// of a stored pack, which git derives from the pack's own hash. A repo with
/// neither has nothing a format could conflict with and gets SHA-1.
///
/// Derived rather than stored next to the refs: every object id in the
/// manifest already records it, and a separate field would be dropped by
/// any older binary that rewrites `refs.json` on a push, leaving a SHA-256
/// repo to be materialised as SHA-1 after its next eviction.
///
/// # Errors
///
/// The bucket can't be read, or holds ids of mixed or unknown length: a
/// repository holds one format only, so that is damage, not a format to
/// pick between.
pub async fn stored_object_format(remote: &crate::storage::remote::Remote) -> Result<git::ObjectFormat> {
    let (manifest, _etag) = remote.store().get_manifest().await?;
    let mut formats = manifest.refs.values().map(|oid| {
        git::ObjectFormat::of_oid(oid).with_context(|| format!("refs.json holds an object id of unknown length: {oid}"))
    });
    if let Some(first) = formats.next() {
        let first = first?;
        for format in formats {
            if format? != first {
                anyhow::bail!("refs.json mixes {first} and other object ids");
            }
        }
        return Ok(first);
    }
    let Some(pack) = remote.store().list_pack_names().await?.into_iter().next() else {
        return Ok(git::ObjectFormat::Sha1);
    };
    pack.strip_prefix("pack-")
        .and_then(git::ObjectFormat::of_oid)
        .with_context(|| format!("stored pack {pack} has a name of unknown length"))
}

/// Name of the marker file inside a mirror recording the manifest etag it
/// was last fully synced to — see [`sync_bare_repo_from_s3`]'s fast path —
/// after a `<sha> <name>` line per ref git refused in that sync. In one file, so
/// that a binary that knows only the etag never leaves the refs of another sync
/// behind; and the etag last, so that a write cut short matches none.
const SYNC_MARKER: &str = ".gitquarry-synced-etag";

/// Each sync past the first follows a write of the manifest during the one before.
const SYNC_MAX_ATTEMPTS: u32 = 4;

struct SyncMarker {
    etag: String,
    refused: Vec<git::RefusedRef>,
}

impl SyncMarker {
    async fn read(bare_repo: &Path) -> std::io::Result<Self> {
        let text = tokio::fs::read_to_string(bare_repo.join(SYNC_MARKER)).await?;
        let (refused, etag) = text.trim_end().rsplit_once('\n').unwrap_or(("", text.trim_end()));
        Ok(SyncMarker {
            etag: etag.trim().to_string(),
            // Not `lines`, which would take a final `\r` off a name.
            refused: refused
                .split('\n')
                .filter_map(|line| line.split_once(' '))
                .map(|(sha, name)| git::RefusedRef {
                    name: name.to_string(),
                    sha: sha.to_string(),
                })
                .collect(),
        })
    }

    async fn write(&self, bare_repo: &Path) -> std::io::Result<()> {
        let mut text = String::new();
        for git::RefusedRef { name, sha } in &self.refused {
            text.push_str(&format!("{sha} {name}\n"));
        }
        text.push_str(&self.etag);
        tokio::fs::write(bare_repo.join(SYNC_MARKER), text).await
    }
}

/// The refs of the manifest that git refused in the last sync of `bare_repo`:
/// the mirror has them at an older object or not at all, which doesn't mean that
/// anybody moved or deleted them. Only accurate while the caller holds the lock
/// it synced the mirror under.
///
/// # Errors
///
/// The record exists and can't be read.
pub async fn refused_refs(bare_repo: &Path) -> Result<Vec<git::RefusedRef>> {
    match SyncMarker::read(bare_repo).await {
        Ok(marker) => Ok(marker.refused),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading the sync marker of {}", bare_repo.display())),
    }
}

/// `true` when `bare_repo` already matches the manifest the bucket holds —
/// exactly the condition [`sync_bare_repo_from_s3`]'s fast path checks, but
/// asked *before* taking a write lock, so a reader that needs no sync never
/// takes one at all (`app::AppContext::open_mirror_read`).
///
/// `false` for a mirror that doesn't exist yet, for a bucket whose driver
/// gives no etag, and for any read error on the marker: all of them mean
/// "can't prove it's current", and the only cost of being wrong that way is
/// taking the exclusive path that was the sole path before.
pub async fn is_synced(remote: &crate::storage::remote::Remote, bare_repo: &Path) -> Result<bool> {
    let etag = remote.store().get_manifest_etag().await?;
    let Some(etag) = etag else {
        return Ok(false);
    };
    Ok(SyncMarker::read(bare_repo).await.is_ok_and(|m| m.etag == etag))
}

/// Downloads missing packs and makes the local mirror's refs/HEAD match the
/// S3 manifest exactly (creates, moves, and deletes as needed), except the refs
/// it returns: those the manifest has and git refuses to write. Whoever deletes
/// or reports by what the mirror's refs reach has to account for them.
///
/// This runs on every `info/refs`, `upload-pack` *and* every webui page
/// view of a repo (`AppContext::open_mirror`), not just a push, so for a
/// repo nobody has pushed to since the last time it was opened, the fast
/// path below matters more than the batching in the rest of this function:
/// it skips the S3 `list_pack_names` call (never cached by
/// `s3db::CachedBackend`, which only caches point `get`s) and the ref diff
/// entirely, leaving only the manifest `get` -- itself usually a memory hit
/// off that same cache -- between a browse/clone and local-disk speed.
pub async fn sync_bare_repo_from_s3(
    remote: &crate::storage::remote::Remote,
    bare_repo: &Path,
) -> Result<Vec<git::RefusedRef>> {
    let (_manifest, refused) = sync_to_manifest(remote, bare_repo).await?;
    Ok(refused)
}

/// [`sync_bare_repo_from_s3`], with the manifest it brought the mirror to.
///
/// The manifest first read may be an old one, from the read cache or because
/// another process wrote it since. Once a ref of it has moved, a repack drops
/// the object it named, and no sync to that manifest can succeed any more. So a
/// failure counts only against the manifest the bucket still holds.
async fn sync_to_manifest(
    remote: &crate::storage::remote::Remote,
    bare_repo: &Path,
) -> Result<(Manifest, Vec<git::RefusedRef>)> {
    let (mut manifest, mut etag) = remote.get_manifest().await?;
    let mut attempt = 1;
    loop {
        let failure = match sync_to(remote, bare_repo, &manifest, etag.clone()).await {
            Ok(refused) => return Ok((manifest, refused)),
            Err(e) => e,
        };
        if attempt == SYNC_MAX_ATTEMPTS {
            return Err(failure);
        }
        let Ok((latest, latest_etag)) = remote.get_latest_manifest().await else {
            return Err(failure);
        };
        // Without an etag the repo is gone, and an empty manifest would empty
        // the mirror.
        if latest_etag.is_none() || latest_etag == etag {
            return Err(failure);
        }
        (manifest, etag) = (latest, latest_etag);
        attempt += 1;
    }
}

/// Brings the mirror to `manifest`, read with `etag`, and returns the refs git
/// refused.
async fn sync_to(
    remote: &crate::storage::remote::Remote,
    bare_repo: &Path,
    manifest: &Manifest,
    etag: Option<String>,
) -> Result<Vec<git::RefusedRef>> {
    // Packs are always uploaded before the manifest CAS that references
    // them (`mirror::hook`'s push path uploads, then calls `put_manifest`),
    // so an unchanged etag guarantees the packs and refs below are already
    // exactly what this mirror has. The marker lives as a file *inside*
    // `bare_repo`, not an in-process cache keyed by uid: `mirror::gc`'s
    // eviction sweep deletes this whole directory when it evicts a cold
    // mirror, and it can't do that without taking this file down with it --
    // an in-process cache disconnected from the mirror's real on-disk state
    // could otherwise skip a sync into a mirror eviction had just emptied.
    if let Some(etag) = etag.as_deref()
        && let Ok(marker) = SyncMarker::read(bare_repo).await
        && marker.etag == etag
    {
        return Ok(marker.refused);
    }

    // Every ref write a killed git left unfinished has the marker behind the
    // manifest, so the fast path above never skips a mirror that needs this.
    git::stale_locks::clear(bare_repo).await;

    let remote_packs = remote.store().download_missing_packs(bare_repo).await?;

    // Diffed against the manifest before writing anything, and applied in
    // one batched `git update-ref --stdin` call: this sync runs on every
    // `info/refs` and `upload-pack` (not just a push), so without the diff
    // every one of those would rewrite every ref via its own subprocess
    // even when nothing had actually changed since the last sync.
    let local_refs = git::list_refs_with_oids(bare_repo).await?;
    let updates: Vec<(String, String)> = manifest
        .refs
        .iter()
        .filter(|(name, sha)| local_refs.get(*name).map(String::as_str) != Some(sha.as_str()))
        .map(|(name, sha)| (name.clone(), sha.clone()))
        .collect();
    let deletes: Vec<String> = local_refs
        .keys()
        .filter(|name| !manifest.refs.contains_key(*name))
        .cloned()
        .collect();
    let refused = git::apply_ref_changes(bare_repo, &updates, &deletes).await?;
    if let Some(head) = &manifest.head
        && manifest.refs.contains_key(head)
    {
        git::set_head(bare_repo, head).await?;
    }

    // After the refs: every object they name is in a listed pack, also those of
    // the refused ones, so dropping the rest loses nothing. Unless the manifest
    // was written since it was read: a repack may have dropped by then what a ref
    // of this one names, and the local pack is the last to have it. The sync to
    // the newer manifest drops that pack.
    let listed: std::collections::HashSet<String> = remote_packs.into_iter().collect();
    if !git::local_pack_names(bare_repo).await?.is_subset(&listed) && remote.get_latest_manifest().await?.1 == etag {
        hygiene::prune_unlisted_packs(bare_repo, &listed).await?;
    }

    // Best-effort: a failure to write the marker just means the next call
    // takes the slow path again instead of wrongly skipping a real sync. Not
    // with refused refs, which `refused_refs` would then not know about.
    if let Some(etag) = etag {
        let marker = SyncMarker { etag, refused };
        let written = marker.write(bare_repo).await;
        if !marker.refused.is_empty() {
            written.with_context(|| format!("writing the sync marker of {}", bare_repo.display()))?;
        }
        return Ok(marker.refused);
    }

    Ok(refused)
}

/// Name of the file the `pre-receive` hook leaves inside a mirror when its
/// push gave the repo a new HEAD — see [`resync_after_push`].
const PUSHED_HEAD: &str = ".gitquarry-pushed-head";

/// Called by the hook once its `refs.json` CAS landed with a HEAD the
/// manifest didn't have before. A plain file, not `git symbolic-ref`: the
/// hook runs inside receive-pack's quarantine, where git refuses ref updates.
pub(crate) async fn record_pushed_head(bare_repo: &Path, head: &str) -> Result<()> {
    let path = bare_repo.join(PUSHED_HEAD);
    tokio::fs::write(&path, head)
        .await
        .with_context(|| format!("writing {}", path.display()))
}

/// Hands `bare_repo` the HEAD [`receive`] recorded in `quarantine`, a
/// [`git::tree_edit::quarantine`] of it that it ran in, for
/// [`resync_after_push`] to apply.
pub(crate) async fn take_pushed_head(quarantine: &Path, bare_repo: &Path) -> Result<()> {
    match tokio::fs::rename(quarantine.join(PUSHED_HEAD), bare_repo.join(PUSHED_HEAD)).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("moving the pushed HEAD into {}", bare_repo.display())),
    }
}

/// [`sync_bare_repo_from_s3`] for the server process right after a
/// `receive-pack` it ran, plus the HEAD the hook recorded. The hook wrote
/// `refs.json` from its own process, so this process's backend cache can
/// still hold the manifest from before the push, and even one newer than the
/// mirror was synced to, if something read the bucket meanwhile: a sync that
/// went by it would take back the refs git has just moved. This one asks the
/// bucket, and leaves the answer in the cache for the syncs after it.
pub(crate) async fn resync_after_push(remote: &crate::storage::remote::Remote, bare_repo: &Path) -> Result<()> {
    // The recorded HEAD is applied even when the sync fails: it comes from
    // the mirror, not the bucket, and the push it belongs to already landed.
    let synced = async {
        let (manifest, etag) = remote.get_latest_manifest().await?;
        sync_to(remote, bare_repo, &manifest, etag).await
    }
    .await;
    apply_pushed_head(bare_repo).await?;
    synced?;
    Ok(())
}

async fn apply_pushed_head(bare_repo: &Path) -> Result<()> {
    let path = bare_repo.join(PUSHED_HEAD);
    let head = match tokio::fs::read_to_string(&path).await {
        Ok(head) => head,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    tokio::fs::remove_file(&path)
        .await
        .with_context(|| format!("removing {}", path.display()))?;
    // receive-pack can still fail to move the ref locally after the hook
    // accepted it; HEAD must not end up naming a ref the mirror lacks.
    if git::browse::resolve_commit(bare_repo, head.trim()).await?.is_some() {
        git::set_head(bare_repo, head.trim()).await?;
    }
    Ok(())
}

/// Syncs a peer-repo mirror via a real `git fetch` against the peer's own
/// URL, instead of S3 — federation layer 2 (`docs/federation-concept.md`),
/// [`sync_bare_repo_from_s3`]'s counterpart for
/// [`crate::app::AppContext::open_remote_mirror`]. Thin wrapper: all the
/// actual git plumbing (`--prune`, HEAD-symref discovery) lives in
/// [`git::fetch_remote_url`].
pub async fn sync_bare_repo_from_remote_url(bare_repo: &Path, peer: &crate::peer_guard::CheckedPeerUrl) -> Result<()> {
    git::fetch_remote_url(bare_repo, peer, &git::PeerFetchLimits::default()).await
}

/// How a local bare mirror gets its refs/packs made current — the one seam
/// between `AppContext::open_mirror`/`open_remote_mirror_at` (both otherwise
/// identical: validate path, lock, [`ensure_bare_repo`], sync, `gc::touch_last_access`)
/// and which of the two real sync mechanisms this codebase already has
/// applies. Not `#[async_trait]`/`dyn`-boxed: both call sites know their
/// concrete strategy at compile time, so a plain generic parameter is
/// enough — no need for the extra indirection [`crate::mirror::external::forge::ForgeApi`]'s
/// dynamic dispatch earns itself (there, the provider is only known at
/// runtime from `ExternalMirror.provider`).
pub(crate) trait SyncStrategy {
    /// What the mirror was brought to.
    type Source;

    async fn sync(&self, bare_repo: &Path) -> Result<Self::Source>;

    /// The format a mirror created for this source must have: `sync` can
    /// only bring objects into a repository of the same one.
    async fn object_format(&self) -> Result<git::ObjectFormat>;
}

/// [`AppContext::open_mirror`]'s strategy: this bucket's own S3 manifest.
pub(crate) struct FromBucket<'a> {
    pub remote: &'a crate::storage::remote::Remote,
}

impl SyncStrategy for FromBucket<'_> {
    type Source = Manifest;

    async fn sync(&self, bare_repo: &Path) -> Result<Manifest> {
        let (manifest, _refused) = sync_to_manifest(self.remote, bare_repo).await?;
        Ok(manifest)
    }

    async fn object_format(&self) -> Result<git::ObjectFormat> {
        stored_object_format(self.remote).await
    }
}

/// [`AppContext::open_remote_mirror_at`]'s strategy: a real `git fetch`
/// against a linked peer's own URL. Owns all it needs, since the fetch may
/// outlive the request that asked for it.
pub(crate) struct FromRemoteUrl {
    pub peer: crate::peer_guard::CheckedPeerUrl,
    /// Taken by whoever builds this, so that only a fetch already under way
    /// goes on without its visitor, never one still waiting its turn.
    pub slot: peer::FetchSlot,
}

impl SyncStrategy for FromRemoteUrl {
    type Source = ();

    async fn sync(&self, bare_repo: &Path) -> Result<()> {
        let fetched = peer::track_fetch(
            bare_repo,
            self.slot.run(sync_bare_repo_from_remote_url(bare_repo, &self.peer)),
        )
        .await;
        if let Err(e) = &fetched
            && e.chain().any(|cause| cause.is::<RemoteFlood>())
        {
            peer::discard_flooded(bare_repo).await;
        }
        fetched
    }

    async fn object_format(&self) -> Result<git::ObjectFormat> {
        self.slot.run(git::remote_object_format(&self.peer)).await
    }
}

/// A repo's display name and uid, always passed down to a spawned git
/// subprocess together (`GITQUARRY_REPO`/`GITQUARRY_REPO_UID`) — bundled so
/// [`spawn_git_subcommand`]/[`spawn_git_subcommand_http`] don't each carry
/// two more positional string-ish params on top of everything else they
/// already take.
pub(crate) struct RepoRef<'a> {
    pub name: &'a str,
    pub uid: &'a crate::storage::uid::Uid,
}

/// Who runs a git command over ssh.
pub(crate) struct SshActor<'a> {
    pub username: &'a str,
    /// Fingerprint of the key the connection was accepted by.
    pub key: &'a str,
}

/// What the `pre-receive` hook reads from its environment besides the
/// `GITQUARRY_*` variables set explicitly: the XDG dirs that
/// `config::resolve_local_dir` and the cache dir resolution derive the bucket's
/// spool and cache from, which must land where this process's did; `RUST_LOG`
/// for its log file; [`gitquarry_config::NETWORK_ENV`] for its S3 client.
const HOOK_ENV: [&str; 3] = ["XDG_DATA_HOME", "XDG_CACHE_HOME", "RUST_LOG"];

/// The hook reloads the config (`GITQUARRY_CONFIG`) and has to resolve its
/// `env:` secret sources the same way this process did, so it gets those
/// variables too: a `file:` source it reads itself, but nothing else could
/// hand it an `env:` one short of writing the secret somewhere. Only
/// receive-pack runs the hook; upload-pack runs nothing that needs them.
fn add_hook_env(cmd: &mut Command, git_subcmd: &str) {
    if git_subcmd != "receive-pack" {
        return;
    }
    let cmd = cmd.as_std_mut();
    gitquarry_config::inherit(cmd, &HOOK_ENV);
    gitquarry_config::inherit(cmd, &gitquarry_config::NETWORK_ENV);
    gitquarry_config::inherit_env_sources(cmd);
}

/// Builds and starts `git upload-pack`/`git receive-pack` against an
/// already-open mirror, with the same env vars the `pre-receive` hook needs
/// to find the bucket (`GITQUARRY_BUCKET`, `GITQUARRY_REPO_UID`,
/// `GITQUARRY_CONFIG`). Used by the SSH server (`crate::git::ssh`, over an
/// SSH channel) — only where stdin/stdout gets pumped from/to changes
/// across callers, not how the process is launched.
///
/// `repo.name` is passed too (`GITQUARRY_REPO`) but only for the hook's own
/// log/error text — the hook resolves its actual S3 prefix from
/// `repo.uid` directly, never by re-resolving `repo.name` through the
/// repo-name index itself: that resolution already happened once in this
/// same request (see `AppContext::resolve_repo`/`create_repo`), and a hook
/// subprocess re-doing it independently would just add a second, racy
/// lookup instead of trusting the answer the parent process already has.
///
/// `actor` is passed through as `GITQUARRY_ACTOR`, which the pre-receive hook
/// reads to decide who may push directly to a protected branch, and
/// `GITQUARRY_SSH_KEY`, by which it checks once the pack is in, and again before
/// it writes the refs, that they still may push at all; git itself hands its own env down to hooks unchanged, so
/// setting it here is enough for the hook process to see it later.
///
/// A `receive-pack` caller passes the client's bytes through
/// [`PushCommands`] on their way to its stdin.
pub(crate) fn spawn_git_subcommand(
    ctx: &AppContext,
    git_subcmd: &str,
    repo: RepoRef<'_>,
    mirror: &Mirror,
    protocol_extra: Option<&str>,
    stderr: Stdio,
    actor: SshActor<'_>,
) -> Result<Child> {
    if git_subcmd == "receive-pack" {
        push_commands::forget(&mirror.path)?;
    }
    // No `--end-of-options`: upload-pack/receive-pack don't accept it. Not
    // needed anyway, `mirror.path` is absolute and we build it ourselves
    // from an already-sanitized name, it never starts with '-'.
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    cmd.arg(git_subcmd)
        .arg(&mirror.path)
        .env("GIT_DIR", &mirror.path)
        .env("GITQUARRY_BUCKET", &ctx.bucket)
        .env("GITQUARRY_REPO", repo.name)
        .env("GITQUARRY_REPO_UID", repo.uid.as_str())
        .env("GITQUARRY_CONFIG", &ctx.config_path)
        .env("GITQUARRY_ACTOR", actor.username)
        .env("GITQUARRY_SSH_KEY", actor.key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    if let Some(extra) = protocol_extra {
        cmd.env("GIT_PROTOCOL", extra);
    }
    add_hook_env(&mut cmd, git_subcmd);
    // Killed when the server drops it — at the latest when the process
    // exits after a drain — rather than left running orphaned against a
    // mirror nobody holds the lock for any more. Safe for receive-pack too:
    // the pre-receive hook is a process of its own that uploads every pack
    // before one atomic manifest CAS, so whether it outlives receive-pack or
    // dies with the container, a kill leaves either the whole push applied
    // or only unreferenced packs (`gitquarry fsck` lists them), never part
    // of a ref update. The local mirror lagging behind is repaired by the
    // sync every open does.
    cmd.kill_on_drop(true);
    cmd.spawn().with_context(|| format!("couldn't run git {git_subcmd}"))
}

/// Same env-var wiring as [`spawn_git_subcommand`], but for git's
/// stateless-rpc mode: one request/response per call instead of a
/// persistent bidirectional channel, the shape git smart-HTTP needs (see
/// `crate::git::http`). `advertise_refs`: `--advertise-refs`, for the
/// initial `GET .../info/refs` advertisement; `false` for the actual
/// `POST .../git-upload-pack`/`git-receive-pack` negotiation. stdin/stdout/
/// stderr are all piped: the caller writes the request body (if any) to
/// stdin, then reads stdout/stderr to completion — see
/// `run_stateless_rpc` in `crate::git::http`. `credential` is what a push was
/// let in by: its hook gets it as `GITQUARRY_CREDENTIAL`, and checks that it
/// still counts before it writes the refs, and that its ceiling reaches the protected ones among them.
pub(crate) fn spawn_git_subcommand_http(
    ctx: &AppContext,
    git_subcmd: &str,
    repo: RepoRef<'_>,
    mirror: &Mirror,
    advertise_refs: bool,
    actor: Option<&str>,
    credential: Option<&Credential>,
) -> Result<Child> {
    if git_subcmd == "receive-pack" && !advertise_refs {
        push_commands::forget(&mirror.path)?;
    }
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    cmd.arg(git_subcmd).arg("--stateless-rpc");
    if advertise_refs {
        cmd.arg("--advertise-refs");
    }
    // No `--end-of-options`: upload-pack/receive-pack don't accept it (see
    // `spawn_git_subcommand`'s same note).
    cmd.arg(&mirror.path)
        .env("GIT_DIR", &mirror.path)
        .env("GITQUARRY_BUCKET", &ctx.bucket)
        .env("GITQUARRY_REPO", repo.name)
        .env("GITQUARRY_REPO_UID", repo.uid.as_str())
        .env("GITQUARRY_CONFIG", &ctx.config_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(actor) = actor {
        cmd.env("GITQUARRY_ACTOR", actor);
    }
    if let Some(credential) = credential {
        let credential = serde_json::to_string(credential).context("handing the hook the push's credential")?;
        cmd.env("GITQUARRY_CREDENTIAL", credential);
    }
    add_hook_env(&mut cmd, git_subcmd);
    // See `spawn_git_subcommand` for why receive-pack can be killed too.
    cmd.kill_on_drop(true);
    cmd.spawn()
        .with_context(|| format!("couldn't run git {git_subcmd} --stateless-rpc"))
}
