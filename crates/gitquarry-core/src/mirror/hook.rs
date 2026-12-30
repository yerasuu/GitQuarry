//! The `pre-receive` hook [`super::ensure_bare_repo`] installs on every
//! local mirror: invoked by `git` itself (as `gitquarry pre-receive-hook`,
//! see `main::run_hook`) inside the mirror's own process, not part of the
//! `ssh://`/http network servers. Checks that the repo isn't archived, that
//! no protected branch/tag is force-pushed, moved, or deleted by a
//! non-owner, that no tag with a release is deleted, that no ref moved in S3
//! since the last sync (avoids stomping a concurrent push from another
//! host), that git itself will take every ref (`git_refusal`), uploads new
//! packs, checks again that whoever pushes still may, and updates `refs.json`
//! with CAS. That part, [`receive`], also runs in the server's own process for
//! a commit made through the API, so both land a ref the same way.

use super::git_refusal::{self, Landing};
use super::push_commands;
use crate::app::FederationLink;
use crate::auth::access;
use crate::auth::entities::Permission;
use crate::crypto::Cipher;
use crate::git::http::Credential;
use crate::storage::entities::RepoConfig;
use crate::storage::remote::{AccessLost, Manifest, Remote, RepoStore, WriteGuard};
use crate::storage::uid::Uid;
use crate::storage::uncached::latest;
use crate::storage::{Backend, Cas, settings};
use crate::{config, git};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tracing::warn;

/// Tracing target of the lines meant for the pushing client. git forwards a
/// hook's stderr to the client as `remote:` lines, so the hook's subscriber
/// prints only this target there and sends every other event, which may carry
/// bucket paths or internal errors, to a file the client never sees.
pub const HOOK_CLIENT_TARGET: &str = "gitquarry::hook::client";

fn tell_client(message: std::fmt::Arguments<'_>) {
    warn!(target: HOOK_CLIENT_TARGET, "{message}");
}

/// Zero sha: git uses it in the hook for "this ref didn't exist" (creation)
/// or "doesn't exist anymore" (deletion).
const ZERO_SHA_LEN: [usize; 2] = [40, 64];

pub(super) fn is_zero_sha(s: &str) -> bool {
    ZERO_SHA_LEN.contains(&s.len()) && s.bytes().all(|b| b == b'0')
}

fn zero_sha_like(sample: &str) -> String {
    "0".repeat(if sample.len() == 64 { 64 } else { 40 })
}

/// One ref a push moves, as a line of the hook's stdin gives it:
/// `<old-sha> <new-sha> <refname>`, the zero sha for a ref that is created
/// or deleted.
pub(crate) struct RefUpdate {
    pub(crate) refname: String,
    pub(crate) old: String,
    pub(crate) new: String,
}

/// Why [`receive`] refused a push; nothing was written to the bucket's refs.
pub(crate) enum Refusal {
    /// A ref's `old` is no longer what `refs.json` holds.
    Stale(String),
    /// The repo's state or one of its rules refuses it.
    Policy(String),
    /// Whoever pushes no longer may.
    Access(AccessLost),
}

impl Refusal {
    fn message(&self) -> String {
        match self {
            Refusal::Stale(message) | Refusal::Policy(message) => message.clone(),
            Refusal::Access(lost) => format!("push rejected: {lost}"),
        }
    }
}

fn parse_hook_input(input: &str) -> Vec<RefUpdate> {
    input
        .lines()
        .filter_map(|line| {
            // git runs the hook before it refuses a name with a space, which
            // must not be taken for the shorter name in front of it.
            let mut it = line.splitn(3, ' ');
            Some(RefUpdate {
                old: it.next()?.to_string(),
                new: it.next()?.to_string(),
                refname: it.next()?.to_string(),
            })
        })
        .collect()
}

/// The repo a push lands in. `remote` alone (per-repo-prefixed keys) can't
/// reach `access.json` — that lives at the bucket root, not under any
/// repo's prefix — so the raw pieces are kept alongside it for the
/// protected-branch check below, which needs both.
pub(crate) struct PushTarget {
    pub(crate) remote: Remote,
    pub(crate) backend: Arc<dyn Backend>,
    pub(crate) cipher: Arc<Cipher>,
}

/// Where on disk a push is being received.
pub(crate) struct Repository<'a> {
    /// The local mirror whose refs git moves once the push is accepted. Its
    /// exclusive lock is held.
    pub(crate) mirror: &'a Path,
    /// A git dir that has the objects of every `new`: the mirror itself, or
    /// a [`git::tree_edit::quarantine`] of it.
    pub(crate) objects: &'a Path,
    pub(crate) landing: Landing,
}

async fn build_target(cfg: &config::Config, bucket: &str, repo_prefix: String) -> Result<PushTarget> {
    let bucket_cfg = cfg.bucket(bucket)?;
    let backend = crate::storage::build_backend(bucket_cfg)?.backend;
    let cipher = Arc::new(
        crate::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?,
    );
    let remote = Remote::new(Arc::clone(&backend), repo_prefix, Arc::clone(&cipher));
    Ok(PushTarget {
        remote,
        backend,
        cipher,
    })
}

/// Whether `actor` may push directly to a protected branch: a global admin,
/// the repo's own owner (user-owned repo), or a `Permission::Owner` member
/// of the group that owns it — the same "who runs this namespace" set
/// `auth::web::groups`/`webui::repo_settings` already use, never just plain
/// `Permission::Developer` (which most group members have). Fetches only the
/// actor's own record, plus (if the owner names a group) that one group's,
/// never the rest of the bucket's users/groups. The decision itself is
/// [`can_push_protected_decision`], over the records fetched here.
async fn can_push_protected(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: Option<&crate::storage::entities::OwnerRef>,
    actor: Option<&str>,
) -> Result<bool> {
    let Some(actor) = actor else { return Ok(false) };
    let user = access::get_user(backend, cipher, actor).await?.0;
    let owner_group = match owner {
        Some(crate::storage::entities::OwnerRef::Group(uid)) => access::resolve_group_uid(backend, cipher, uid).await?,
        _ => None,
    };
    Ok(can_push_protected_decision(user.as_ref(), owner, owner_group.as_ref()))
}

fn can_push_protected_decision(
    user: Option<&crate::auth::entities::User>,
    owner: Option<&crate::storage::entities::OwnerRef>,
    owner_group: Option<&crate::auth::entities::Group>,
) -> bool {
    use crate::storage::entities::OwnerRef;
    if user.is_some_and(|u| u.is_admin) {
        return true;
    }
    match owner {
        Some(OwnerRef::User(owner_uid)) => user.is_some_and(|u| &u.uid == owner_uid),
        Some(OwnerRef::Group(_)) => user.is_some_and(|u| {
            owner_group.is_some_and(|g| g.role_of(&u.uid) >= Some(crate::auth::entities::Permission::Owner))
        }),
        None => false,
    }
}

fn touched_refs<'a>(
    updates: &'a [RefUpdate],
    ref_prefix: &str,
    protected: &std::collections::BTreeSet<String>,
) -> Vec<&'a RefUpdate> {
    updates
        .iter()
        .filter(|u| {
            u.refname
                .strip_prefix(ref_prefix)
                .is_some_and(|short| protected.contains(short))
        })
        .collect()
}

/// Checks one batch of already-filtered protected-ref updates (all
/// branches, or all tags — never mixed, so the error message's `kind_label`
/// is right). `allow_fast_forward`: branches may still move forward
/// (`is_ancestor` check); tags never move at all once protected, so any
/// change to an existing one is rejected outright, not just a non-ancestor
/// one. Returns the first rejection reason, if any.
async fn check_protected(
    git_dir: &Path,
    touched: &[&RefUpdate],
    allowed: bool,
    allow_fast_forward: bool,
    kind_label: &str,
) -> Result<Option<String>> {
    for update in touched {
        let short = update.refname.rsplit('/').next().unwrap_or(&update.refname);
        if !allowed {
            return Ok(Some(format!(
                "{kind_label} '{short}': only an owner may push directly."
            )));
        }
        if is_zero_sha(&update.new) {
            return Ok(Some(format!("{kind_label} '{short}': can't be deleted.")));
        }
        if is_zero_sha(&update.old) {
            continue; // creation, not a move — nothing to protect against yet
        }
        let rejected = if allow_fast_forward {
            !git::is_ancestor(git_dir, &update.old, &update.new).await?
        } else {
            update.new != update.old
        };
        if rejected {
            return Ok(Some(format!("{kind_label} '{short}': can't be moved/force-pushed.")));
        }
    }
    Ok(None)
}

/// The refusal of `updates` by the protected branches and tags of `config`, for `actor` as `backend`
/// has them and the owner of the repo.
async fn refused_by_protection(
    backend: &dyn Backend,
    cipher: &Cipher,
    git_dir: &Path,
    config: &RepoConfig,
    actor: Option<&str>,
    updates: &[RefUpdate],
) -> Result<Option<String>> {
    let branches = touched_refs(updates, "refs/heads/", &config.protected_branches);
    let tags = touched_refs(updates, "refs/tags/", &config.protected_tags);
    if branches.is_empty() && tags.is_empty() {
        return Ok(None);
    }
    let allowed = can_push_protected(backend, cipher, config.owner.as_ref(), actor).await?;
    // Branches allow a fast-forward; tags never move once protected —
    // there's no such thing as a "fast-forward" re-tag, any change to
    // an existing one is a rewrite of what that tag meant.
    if let Some(message) = check_protected(git_dir, &branches, allowed, true, "protected branch").await? {
        return Ok(Some(message));
    }
    check_protected(git_dir, &tags, allowed, false, "protected tag").await
}

/// Why the repo as the bucket has it now takes `updates` no more. The gates of [`receive`] come before
/// the upload, which can take hours: meanwhile the repo may be deleted or archived, one of the refs
/// protected, or `actor` taken out of who may push to a protected one.
async fn refused_since(
    target: &PushTarget,
    git_dir: &Path,
    actor: Option<&str>,
    updates: &[RefUpdate],
) -> Result<Option<Refusal>> {
    let backend = latest(Arc::clone(&target.backend));
    let config = settings::find_repo_config(backend.as_ref(), target.remote.repo_uid(), &target.cipher).await?;
    let Some((config, _etag)) = config.filter(|(config, _etag)| config.deleted_at.is_none()) else {
        return Ok(Some(Refusal::Access(AccessLost::Repo)));
    };
    if config.archived {
        return Ok(Some(Refusal::Access(AccessLost::Archived)));
    }
    let message = refused_by_protection(backend.as_ref(), &target.cipher, git_dir, &config, actor, updates).await?;
    Ok(message.map(Refusal::Policy))
}

/// Checks that every newly-introduced commit on a touched
/// `require_signed_commits` branch (see `storage::entities::RepoConfig`'s
/// own doc comment) verifies against a registered account that currently
/// has at least `Permission::Developer` on this repo — a verified-but-
/// unauthorized signer (an ex-contributor whose key is still registered,
/// say) doesn't satisfy the requirement: the point is proving *this push*
/// came from someone allowed to make it, not merely that some account's key
/// signed it at some point. `have_tips` is every ref's sha *before* this
/// push (the manifest fetched earlier in [`run_pre_receive_hook`]) — what
/// bounds [`git::new_commit_shas`] to commits this push actually
/// introduces, not a touched branch's entire history.
async fn check_signed_commits(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    git_dir: &Path,
    repo_full_name: &str,
    touched: &[&RefUpdate],
    have_tips: &[String],
) -> Result<Option<String>> {
    for update in touched {
        if is_zero_sha(&update.new) {
            continue; // deletion, nothing new to check
        }
        for sha in git::new_commit_shas(git_dir, &update.new, have_tips).await? {
            // Shared with the inbound-mirror gate (`super::policy`), which
            // has to answer this exact question for a ref that never went
            // through a push at all.
            if !super::policy::commit_signature_authorized(backend, cipher, git_dir, repo_full_name, &sha).await? {
                let short = update.refname.rsplit('/').next().unwrap_or(&update.refname);
                return Ok(Some(format!(
                    "branch '{short}' requires signed commits: {} isn't signed by a registered key with push access.",
                    crate::validate::short_sha(&sha)
                )));
            }
        }
    }
    Ok(None)
}

/// What a push was let in by, from the environment the server started git with.
enum Pusher {
    SshKey {
        fingerprint: String,
        actor: Option<String>,
    },
    Http {
        credential: Credential,
        federation: Option<FederationLink>,
    },
}

impl Pusher {
    /// `None` when the server didn't say, so there is nothing to check again.
    fn from_env(cfg: &config::Config, actor: Option<&str>) -> Result<Option<Self>> {
        if let Ok(fingerprint) = std::env::var("GITQUARRY_SSH_KEY") {
            let actor = actor.map(str::to_string);
            return Ok(Some(Pusher::SshKey { fingerprint, actor }));
        }
        let Ok(credential) = std::env::var("GITQUARRY_CREDENTIAL") else {
            return Ok(None);
        };
        Ok(Some(Pusher::Http {
            credential: serde_json::from_str(&credential).context("reading GITQUARRY_CREDENTIAL")?,
            federation: cfg.federation().map(FederationLink::new).transpose()?,
        }))
    }

    /// Whether they still may push to the repo, by what `backend` has, which must not answer from a cache.
    ///
    /// # Errors
    ///
    /// [`AccessLost`], or a storage failure.
    async fn check(&self, backend: &dyn Backend, cipher: &Cipher, repo_uid: &Uid) -> Result<()> {
        match self {
            Pusher::SshKey { fingerprint, actor } => {
                check_ssh_key(backend, cipher, fingerprint, actor.as_deref(), repo_uid).await
            }
            Pusher::Http { credential, federation } => {
                credential.check(backend, cipher, federation.as_ref(), repo_uid).await
            }
        }
    }
}

async fn check_ssh_key(
    backend: &dyn Backend,
    cipher: &Cipher,
    fingerprint: &str,
    actor: Option<&str>,
    repo_uid: &Uid,
) -> Result<()> {
    let user = access::resolve_by_fingerprint(backend, cipher, fingerprint).await?;
    let user = user
        .filter(|user| Some(user.username.as_str()) == actor)
        .ok_or(AccessLost::Credential)?;
    let config = settings::find_repo_config(backend, repo_uid.as_str(), cipher).await?;
    let (config, _etag) = config
        .filter(|(config, _etag)| config.deleted_at.is_none())
        .ok_or(AccessLost::Repo)?;
    let permission = access::effective_permission_for_user(backend, cipher, &user, &config.full_name).await?;
    if permission < Some(Permission::Developer) {
        return Err(AccessLost::Permission.into());
    }
    if config.archived {
        return Err(AccessLost::Archived.into());
    }
    Ok(())
}

fn guard(pusher: Pusher, target: &PushTarget, repo_uid: &str) -> WriteGuard {
    let checked = Arc::new((pusher, Uid::from(repo_uid.to_string())));
    let (backend, cipher) = (Arc::clone(&target.backend), Arc::clone(&target.cipher));
    WriteGuard::new(move || {
        let (checked, backend, cipher) = (Arc::clone(&checked), latest(Arc::clone(&backend)), Arc::clone(&cipher));
        async move {
            let (pusher, repo_uid) = checked.as_ref();
            pusher.check(backend.as_ref(), &cipher, repo_uid).await
        }
    })
}

/// `pre-receive` hook logic: reads the ref updates git hands the hook and
/// [`receive`]s them. Returns true if the push is accepted.
pub async fn run_pre_receive_hook() -> Result<bool> {
    let bucket =
        std::env::var("GITQUARRY_BUCKET").context("GITQUARRY_BUCKET not set (this hook is invoked by gitquarry)")?;
    // The repo's S3 prefix is keyed by uid, not by its (rename-able) display
    // name — resolved once by the parent process (`AppContext::resolve_repo`/
    // `create_repo`) and handed down here directly, rather than this
    // subprocess re-resolving `GITQUARRY_REPO` through the repo-name index
    // itself (see `mirror::spawn_git_subcommand`'s doc comment for why that
    // would be a second, racy lookup).
    let repo_uid = std::env::var("GITQUARRY_REPO_UID")
        .context("GITQUARRY_REPO_UID not set (this hook is invoked by gitquarry)")?;
    let config_path =
        std::env::var("GITQUARRY_CONFIG").context("GITQUARRY_CONFIG not set (this hook is invoked by gitquarry)")?;
    // git always sets GIT_DIR for hooks (bare repo -> the local mirror).
    let git_dir = std::env::var("GIT_DIR").context("GIT_DIR not set (should come from git)")?;
    let repo_prefix = format!("{}/{repo_uid}", crate::storage::REPOS_PREFIX);
    // The server warned about a readable config at startup; this process runs
    // once per push and would repeat it into gitquarry-hook.log every time.
    let cfg = config::Config::load_from_quiet(Path::new(&config_path))?;
    let mut target = build_target(&cfg, &bucket, repo_prefix).await?;

    let mut input = String::new();
    tokio::io::stdin()
        .read_to_string(&mut input)
        .await
        .context("reading pre-receive hook stdin")?;
    let updates = parse_hook_input(&input);
    let actor = std::env::var("GITQUARRY_ACTOR").ok();
    if let Some(pusher) = Pusher::from_env(&cfg, actor.as_deref())? {
        let over_ssh = matches!(pusher, Pusher::SshKey { .. });
        let guard = guard(pusher, &target, &repo_uid);
        target.remote = target.remote.guarded_by(guard);
        // Whether an ssh push may was asked before its pack was sent, which takes
        // as long as the client likes, and nothing before this hook knows when all
        // of it is in. Over HTTP the server does, and has just asked by itself.
        if over_ssh && let Err(e) = target.remote.check_guard().await {
            match AccessLost::of(&e) {
                // `receive` says these in its own words.
                Some(AccessLost::Repo | AccessLost::Archived) => {}
                Some(lost) => {
                    tell_client(format_args!("{}", Refusal::Access(lost).message()));
                    return Ok(false);
                }
                None => return Err(e),
            }
        }
    }
    let git_dir = Path::new(&git_dir);
    let repository = Repository {
        mirror: git_dir,
        objects: git_dir,
        landing: push_commands::landing(git_dir).await?,
    };
    match receive(&target, repository, &repo_uid, actor.as_deref(), &updates).await? {
        Ok(()) => Ok(true),
        Err(refusal) => {
            for line in refusal.message().lines() {
                tell_client(format_args!("{line}"));
            }
            Ok(false)
        }
    }
}

// The bounded CAS retry for refs.json in `receive` (kb #210): the first
// re-put after a merge usually wins, four is a generous ceiling.
const MANIFEST_PUT_MAX_ATTEMPTS: u32 = 4;

/// Whether a fresh manifest won by a concurrent push leaves our push
/// mergeable: every ref we touch still sits at the very `old` tip every
/// gate in [`receive`] validated against, so applying our updates on top
/// loses nothing. A ref we touch that moved (including one we create),
/// one we delete that became HEAD, or one that can't exist next to a ref the
/// other push created, is a genuine lost race.
fn merges_cleanly(fresh: &Manifest, updates: &[RefUpdate]) -> bool {
    let mut merged = fresh.clone();
    apply_updates(&mut merged, updates);
    deleted_head(fresh, updates).is_none()
        && git_refusal::conflict(&merged.refs, updates).is_none()
        && updates.iter().all(|u| {
            fresh
                .refs
                .get(&u.refname)
                .cloned()
                .unwrap_or_else(|| zero_sha_like(&u.new))
                == u.old
        })
}

/// Whether `manifest` already holds what `updates` ask for. After a
/// `Conflict` that means the push landed: the S3 client resends a request
/// whose response was lost, and the resend conflicts with the first one.
/// After an error too, when no resend got an answer either.
fn landed_already(manifest: &Manifest, updates: &[RefUpdate]) -> bool {
    updates.iter().all(|u| match manifest.refs.get(&u.refname) {
        Some(sha) => *sha == u.new,
        None => is_zero_sha(&u.new),
    })
}

/// The branch HEAD points to, when `updates` delete it.
fn deleted_head<'a>(manifest: &'a Manifest, updates: &[RefUpdate]) -> Option<&'a str> {
    manifest
        .head
        .as_deref()
        .filter(|head| updates.iter().any(|u| u.refname == *head && is_zero_sha(&u.new)))
}

/// The refusal of `updates` when they delete a tag that has a release. Only a
/// manifest write on an etag read before this call may rely on `None`: see
/// `RepoStore::fence_tag`.
async fn deletes_released_tag(remote: &Remote, updates: &[RefUpdate]) -> Result<Option<String>> {
    for update in updates.iter().filter(|u| is_zero_sha(&u.new)) {
        let Some(tag) = update.refname.strip_prefix("refs/tags/") else {
            continue;
        };
        let released = remote
            .release_is_stored(tag)
            .await
            .with_context(|| format!("looking for a release of tag {tag} before deleting the tag"))?;
        if released {
            return Ok(Some(format!(
                "push rejected: tag '{tag}' has a release, delete the release first"
            )));
        }
    }
    Ok(None)
}

fn apply_updates(manifest: &mut Manifest, updates: &[RefUpdate]) {
    for update in updates {
        if is_zero_sha(&update.new) {
            manifest.refs.remove(&update.refname);
            continue;
        }
        manifest.refs.insert(update.refname.clone(), update.new.clone());
        // Only a branch can be HEAD: a tag pushed first into an empty repo
        // would otherwise pin HEAD to it, and nothing ever moves it off.
        if manifest.head.is_none() && update.refname.starts_with("refs/heads/") {
            manifest.head = Some(update.refname.clone());
        }
    }
}

/// Uploads what `new_tips` need and the refs of `manifest` don't reach. Only a manifest write
/// on the etag `manifest` was read with may rely on that pack, whose size is returned.
///
/// Adds the pack to `uploaded` before the upload, because one that fails may have left a part of it
/// in the bucket.
pub(crate) async fn upload_new_objects<'a>(
    store: &RepoStore<'_>,
    git_dir: &Path,
    manifest: &Manifest,
    new_tips: impl IntoIterator<Item = &'a str>,
    uploaded: &mut BTreeSet<String>,
) -> Result<u64> {
    let mut have_tips: Vec<String> = manifest.refs.values().cloned().collect();
    // A tip another host pushed since this mirror was synced has no object
    // here, and git refuses to exclude what it can't find. Leaving it out
    // only makes the pack larger.
    let absent = git::missing_objects(git_dir, have_tips.iter().map(String::as_str)).await?;
    have_tips.retain(|tip| !absent.contains(tip));
    let tmp_dir = git::scratch_dir(git_dir)?;
    // One pack for the whole push, not one per ref: each walk runs against
    // every existing tip, so a walk per ref is quadratic in a push of many
    // tags (kb #215).
    let Some(pack) = git::pack_objects_for_tips(git_dir, new_tips, &have_tips, tmp_dir.path(), None).await? else {
        return Ok(0);
    };
    uploaded.insert(pack.base_name.clone());
    store
        .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
        .await?;
    // Best-effort quota accounting: a metadata read failing here shouldn't
    // fail the push itself, same tolerance
    // `storage::settings::bump_pack_bytes` already has for its own write half.
    Ok(tokio::fs::metadata(&pack.pack_path).await.map_or(0, |meta| meta.len()))
}

/// The manifest `updates` landed in, and the size of the pack that came with them.
struct Landed {
    manifest: Manifest,
    uploaded_bytes: u64,
}

/// Uploads what `updates` need and writes them over `manifest`, read at `etag`. Every gate must
/// have passed against that manifest. Every pack that may have reached the bucket is in `uploaded`,
/// also on an error or a refusal.
///
/// CAS with one bounded ref-merge retry: a Conflict usually means a
/// concurrent push from another host landed between our read and our
/// put. Every gate validated OUR updates against THEIR `old`
/// tips, so as long as none of the refs we touch has moved since, the
/// two pushes are disjoint and applying ours over the fresh manifest is
/// safe — no lost update, no re-run of policy checks. Never the other way
/// round: copying the winner's refs into our older manifest would bring
/// back the refs it deleted and undo a change of HEAD. A moved touched ref is
/// a genuine lost-race and stays a Stale refusal for the client.
///
/// The pack is built and uploaded again on every attempt: the winner may
/// be a repack, which deletes packs no ref needed when it read them, or
/// have deleted a ref whose objects the last pack left out.
///
/// Whether the push still may land is asked on every attempt, once its pack is uploaded: here for
/// the repo and its protected refs, and by the remote's guard for whoever pushes.
async fn land(
    target: &PushTarget,
    git_dir: &Path,
    actor: Option<&str>,
    (mut manifest, mut etag): (Manifest, Option<String>),
    updates: &[RefUpdate],
    uploaded: &mut BTreeSet<String>,
) -> Result<Result<Landed, Refusal>> {
    let remote = &target.remote;
    let store = remote.store();
    for _ in 1..=MANIFEST_PUT_MAX_ATTEMPTS {
        let new_tips = updates.iter().filter(|u| !is_zero_sha(&u.new)).map(|u| u.new.as_str());
        let uploaded_bytes = upload_new_objects(&store, git_dir, &manifest, new_tips, uploaded).await?;
        if let Some(refusal) = refused_since(target, git_dir, actor, updates).await? {
            return Ok(Err(refusal));
        }
        apply_updates(&mut manifest, updates);
        let stored = store.put_manifest(&manifest, etag.as_deref()).await;
        if let Some(lost) = stored.as_ref().err().and_then(AccessLost::of) {
            return Ok(Err(Refusal::Access(lost)));
        }
        if matches!(stored, Ok(Cas::Ok)) {
            return Ok(Ok(Landed {
                manifest,
                uploaded_bytes,
            }));
        }
        let now = store.get_manifest().await;
        if let Err(e) = stored
            && !now.as_ref().is_ok_and(|(now, _)| landed_already(now, updates))
        {
            return Err(e);
        }
        (manifest, etag) = now?;
        if etag.is_none() {
            return Ok(Err(repo_gone()));
        }
        if landed_already(&manifest, updates) {
            return Ok(Ok(Landed {
                manifest,
                uploaded_bytes,
            }));
        }
        if !merges_cleanly(&manifest, updates) {
            break;
        }
        // The one gate the winner can have changed the answer of without
        // moving a ref: a release's create rewrites the manifest for this.
        if let Some(message) = deletes_released_tag(remote, updates).await? {
            return Ok(Err(Refusal::Policy(message)));
        }
    }
    Ok(Err(Refusal::Stale(
        "another push won the race updating the repo, retry".to_string(),
    )))
}

fn repo_gone() -> Refusal {
    Refusal::Policy("the repo is gone, rejecting pushes".to_string())
}

/// Everything [`receive`] asks before it uploads anything. Answers the
/// manifest `updates` passed against, with its etag; `None` when there are no
/// updates.
async fn gates(
    target: &PushTarget,
    repository: &Repository<'_>,
    actor: Option<&str>,
    updates: &[RefUpdate],
) -> Result<Result<Option<(Manifest, Option<String>)>, Refusal>> {
    let git_dir = repository.objects;
    let remote = &target.remote;
    let refuse = |message: String| Ok(Err(Refusal::Policy(message)));

    let Some((repo_config, _etag)) = remote.find_repo_config().await? else {
        return refuse("the repo has no config, rejecting pushes".to_string());
    };
    if repo_config.deleted_at.is_some() {
        return refuse("repo is deleted, rejecting pushes".to_string());
    }
    if repo_config.archived {
        return refuse("repo is archived, rejecting pushes".to_string());
    }
    if let Some((used, limit)) =
        crate::auth::access::check_quota(target.backend.as_ref(), &target.cipher, repo_config.owner.as_ref()).await?
    {
        return refuse(format!(
            "push rejected: owner is over their storage quota ({used} of {limit} bytes used), free up space or ask an admin to raise the limit"
        ));
    }

    if updates.is_empty() {
        return Ok(Ok(None));
    }

    let store = remote.store();
    let (manifest, etag) = store.get_manifest().await?;
    // The config above may come from a cache, and a manifest written now would
    // bring a purged repo back without one.
    if etag.is_none() && store.discard_if_purged(&BTreeSet::new()).await? {
        return Ok(Err(repo_gone()));
    }

    if let Some(message) = refused_by_protection(
        target.backend.as_ref(),
        &target.cipher,
        git_dir,
        &repo_config,
        actor,
        updates,
    )
    .await?
    {
        return refuse(message);
    }

    // After the protected-ref checks so their message, which names the cause, wins.
    // Git's own refusal to delete the checked-out branch comes after this hook
    // has run, so without this check the manifest would lose the branch (and
    // HEAD) while the client sees the push fail.
    if let Some(head) = deleted_head(&manifest, updates) {
        return refuse(format!(
            "push rejected: it deletes the branch HEAD points to ({head}), make another branch the default first"
        ));
    }

    // Decision #278, same rule `domain::repo::delete_tag` applies to the web UI.
    if let Some(message) = deletes_released_tag(remote, updates).await? {
        return refuse(message);
    }

    let signed_required_touched = touched_refs(updates, "refs/heads/", &repo_config.require_signed_commits);
    if !signed_required_touched.is_empty() {
        let have_tips: Vec<String> = manifest.refs.values().cloned().collect();
        if let Some(msg) = check_signed_commits(
            &target.backend,
            &target.cipher,
            git_dir,
            &repo_config.full_name,
            &signed_required_touched,
            &have_tips,
        )
        .await?
        {
            return refuse(msg);
        }
    }

    for update in updates {
        let manifest_sha = manifest
            .refs
            .get(&update.refname)
            .cloned()
            .unwrap_or_else(|| zero_sha_like(&update.new));
        if manifest_sha != update.old {
            return Ok(Err(Refusal::Stale(format!(
                "{} changed on the server since the last fetch (expected {}, now {manifest_sha}), fetch and retry",
                update.refname, update.old
            ))));
        }
    }

    let mut projection = manifest.clone();
    apply_updates(&mut projection, updates);
    if let Some(message) = git_refusal::conflict(&projection.refs, updates) {
        return refuse(message);
    }
    let elsewhere = (repository.objects != repository.mirror).then(|| repository.objects.join("objects"));
    if let Some(message) =
        git_refusal::refusal(repository.mirror, elsewhere.as_deref(), updates, repository.landing).await?
    {
        return refuse(message);
    }

    // Checked against every ref update before any pack gets uploaded: doing
    // this mid-upload-loop could leave earlier refs' packs already written
    // to S3 by the time a later ref fails the check.
    if let Some(raw_limit) = &repo_config.lfs_max_blob_size {
        let max_size = crate::mirror::gc::parse_size(raw_limit).context("invalid lfs_max_blob_size in repo config")?;
        let mut check_tips: Vec<String> = manifest.refs.values().cloned().collect();
        for update in updates {
            if is_zero_sha(&update.new) {
                continue;
            }
            let oversized = git::oversized_new_blobs(git_dir, &update.new, &check_tips, max_size).await?;
            if !oversized.is_empty() {
                let mut message = format!("push rejected, blob(s) over the limit ({raw_limit}) without LFS");
                for (path, size) in &oversized {
                    message.push_str(&format!("\noversized blob: {path} ({size} bytes)"));
                }
                message.push_str("\ntrack these with `git lfs track` and re-commit before pushing");
                return refuse(message);
            }
            check_tips.push(update.new.clone());
        }
    }

    // Reject before any pack lands: a manifest this push would push past
    // s3db's object-size ceiling can never be written, so the packs it
    // drags along would be garbage the GC has to sweep. Serialized exactly
    // as `put_manifest` will seal it (kb #211).
    let projected =
        rmp_serde::to_vec_named(&projection).context("serializing the pushed manifest for the size check")?;
    if projected.len() > s3db::payload::MAX_OBJECT_BYTES {
        return refuse(format!(
            "push rejected: refs.json would grow to {} bytes past the {}-byte object limit; \
             prune old refs (branches, tags or forks) and retry",
            projected.len(),
            s3db::payload::MAX_OBJECT_BYTES,
        ));
    }

    Ok(Ok(Some((manifest, etag))))
}

/// Whether [`receive`] would take `updates` as the repo is now, changing
/// nothing in the bucket.
///
/// # Errors
///
/// As [`receive`].
pub(crate) async fn check_push(
    target: &PushTarget,
    repository: Repository<'_>,
    actor: Option<&str>,
    updates: &[RefUpdate],
) -> Result<Result<(), Refusal>> {
    Ok(gates(target, &repository, actor, updates).await?.map(|_| ()))
}

/// Lands `updates` in the bucket as a push does: checks that the repo
/// has a config and isn't deleted, archived or over its owner's quota, that no protected
/// branch/tag is force-pushed, moved, or deleted by a non-owner, that no
/// tag with a release is deleted, that `require_signed_commits` holds and
/// no blob is over `lfs_max_blob_size`, that no ref moved in S3 since
/// `old` was read (avoids stomping a concurrent push from another host),
/// and that git will take every ref once this returns ([`git_refusal`]);
/// then uploads new packs, checks once more that the push may land,
/// updates `refs.json` with CAS and does the size and "last push" accounting.
/// `actor` is who pushes, `None` for an anonymous caller.
///
/// The one way a ref of a repo moves on behalf of a client: the
/// `pre-receive` hook calls it for every git push, and the API for each
/// commit it makes and each branch or tag it creates or deletes.
///
/// # Errors
///
/// Storage and git failures; a refusal is `Ok(Err(_))`.
pub(crate) async fn receive(
    target: &PushTarget,
    repository: Repository<'_>,
    repo_uid: &str,
    actor: Option<&str>,
    updates: &[RefUpdate],
) -> Result<Result<(), Refusal>> {
    let git_dir = repository.objects;
    let store = target.remote.store();
    let (manifest, etag) = match gates(target, &repository, actor, updates).await? {
        Ok(Some(read)) => read,
        Ok(None) => return Ok(Ok(())),
        Err(refusal) => return Ok(Err(refusal)),
    };

    let mut uploaded = BTreeSet::new();
    let landed = land(target, git_dir, actor, (manifest.clone(), etag), updates, &mut uploaded).await;
    if store.purged_meanwhile(&uploaded).await {
        return Ok(Err(repo_gone()));
    }
    let Landed {
        manifest: new_manifest,
        uploaded_bytes,
    } = match landed? {
        Ok(landed) => landed,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if new_manifest.head != manifest.head
        && let Some(head) = &new_manifest.head
        && let Err(e) = super::record_pushed_head(git_dir, head).await
    {
        // The push itself landed; the mirror's HEAD catches up on
        // the first sync that sees the new manifest.
        warn!(error = %e, "couldn't record the pushed HEAD for the server");
    }
    let uid = crate::storage::uid::Uid::from(repo_uid.to_string());
    if uploaded_bytes > 0 {
        crate::storage::settings::bump_pack_bytes(target.backend.as_ref(), &target.cipher, &uid, uploaded_bytes).await;
    }
    // Any branch moves the "last updated" stamp, so work on a
    // feature branch shows up on the home page too. Tags don't:
    // those already surface as releases. When one push moves
    // several branches, the default one names the activity line.
    let is_branch_push = |u: &&RefUpdate| u.refname.starts_with("refs/heads/") && !is_zero_sha(&u.new);
    let stamped_update = updates
        .iter()
        .filter(is_branch_push)
        .find(|u| new_manifest.head.as_deref() == Some(u.refname.as_str()))
        .or_else(|| updates.iter().find(is_branch_push));
    if let Some(stamped_update) = stamped_update {
        // A brand-new branch has no `old` to range from — every
        // commit reachable from `new` counts, same as git's own
        // "new branch" push summary.
        let range = if is_zero_sha(&stamped_update.old) {
            stamped_update.new.clone()
        } else {
            format!("{}..{}", stamped_update.old, stamped_update.new)
        };
        let commits = git::rev_list_count(git_dir, &range).await.unwrap_or(0);
        let branch = stamped_update
            .refname
            .strip_prefix("refs/heads/")
            .unwrap_or(&stamped_update.refname);
        crate::storage::settings::touch_last_push(
            target.backend.as_ref(),
            &target.cipher,
            &uid,
            commits.try_into().unwrap_or(u32::MAX),
            branch,
        )
        .await;
    }
    // The push itself never triggers an external-mirror sync
    // directly — this hook process is short-lived (git kills it as
    // soon as it exits), so it can't hold a long-running task past
    // its own return the way an in-process `tokio::spawn` inside
    // the main server can. Whatever's wired into `ctx.mirror_sync`
    // instead picks this repo up the next time anyone reads or
    // writes it (`mirror::sync_external_before_serving`, called
    // from `git::ssh`/`git::http` before every upload-pack/
    // receive-pack) or on the periodic sweep `gitquarry-server`
    // spawns in-process at startup — see
    // `docs/external-mirror-concept.md`.
    Ok(Ok(()))
}
