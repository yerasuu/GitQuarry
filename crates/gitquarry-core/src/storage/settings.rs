use super::uid::Uid;
use super::{Backend, Cas};
use crate::crypto::Cipher;
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::{Collection, Entity, SecondaryIndex, Segment, Singleton};
use serde::{Deserialize, Serialize};

use super::entities::{OwnerRef, RepoConfig, ServerSettings, Visibility};

/// All of gitquarry's config lives under this folder, in two levels:
/// global (`.conf/global.json`, bucket root) and per repo
/// (`<repo>/.conf/config.json`). `.conf/` is a reserved segment: don't use it
/// as a repo name or as a folder inside one.
pub(crate) const SETTINGS: Singleton = Singleton::new(".conf/global.json");

/// Reads the current global config. The etag is `None` if it doesn't exist
/// yet (first time).
pub async fn get_settings(backend: &dyn Backend, cipher: &Cipher) -> Result<(ServerSettings, Option<String>)> {
    SETTINGS.get(backend, cipher).await
}

/// Compare-and-swap: `expected_etag = None` means "must not exist yet".
pub async fn put_settings(
    backend: &dyn Backend,
    settings: &ServerSettings,
    expected_etag: Option<&str>,
    cipher: &Cipher,
) -> Result<Cas> {
    SETTINGS.put(backend, cipher, settings, expected_etag).await
}

/// There is no `config.json` under this repo's uid: it was purged, it never
/// finished being created, or the object was lost. Never read as a default
/// config, which describes a live, public repo with no protections: whether
/// this one was private, archived or deleted is exactly what is missing.
#[derive(Debug)]
pub struct MissingRepoConfig {
    pub repo: String,
}

impl std::fmt::Display for MissingRepoConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "repo {} has no config.json in the bucket", self.repo)
    }
}

impl std::error::Error for MissingRepoConfig {}

/// Reads the repo's config and its etag, which is always `Some`.
///
/// # Errors
///
/// [`MissingRepoConfig`] if there is none; the backend's or the cipher's error
/// if it can't be read. A caller for which a missing one is an answer rather
/// than a failure uses [`find_repo_config`].
pub async fn get_repo_config(
    backend: &dyn Backend,
    repo: &str,
    cipher: &Cipher,
) -> Result<(RepoConfig, Option<String>)> {
    match find_repo_config(backend, repo, cipher).await? {
        Some((config, etag)) => Ok((config, Some(etag))),
        None => Err(MissingRepoConfig { repo: repo.to_string() }.into()),
    }
}

/// The repo's config and its etag, `None` if it has none. A gate must treat
/// `None` as a repo that doesn't exist, see [`MissingRepoConfig`].
///
/// # Errors
///
/// The backend's or the cipher's error if it is there and can't be read.
pub async fn find_repo_config(
    backend: &dyn Backend,
    repo: &str,
    cipher: &Cipher,
) -> Result<Option<(RepoConfig, String)>> {
    let (config, etag) = RepoConfig::COLLECTION.get_or_default(backend, cipher, repo).await?;
    Ok(etag.map(|etag| (config, etag)))
}

/// Compare-and-swap: `expected_etag = None` means "must not exist yet".
///
/// An `Unlisted` config first raises the bucket's reader floor to
/// [`crate::migrations::READER_FLOOR`], since a binary older than that
/// variant can't decode it (see [`crate::migrations`]). Every write of a
/// repo config goes through here, so no path (create, settings, fork,
/// template, restore) can store one without the floor.
///
/// For the same reason it is where [`RepoConfig::updated_at`] is stamped:
/// what lands carries the current time there, whatever `config` held. The
/// caller's own `config` is left as it was.
///
/// # Errors
///
/// The floor couldn't be raised (nothing is written then), or the backend
/// failed.
pub async fn put_repo_config(
    backend: &dyn Backend,
    repo: &str,
    config: &RepoConfig,
    expected_etag: Option<&str>,
    cipher: &Cipher,
) -> Result<Cas> {
    let (cas, _) = put_repo_config_stamped(backend, repo, config, expected_etag, cipher).await?;
    Ok(cas)
}

/// [`put_repo_config`] for a caller that hands the config on afterwards: also
/// returns it as stored, `updated_at` included.
pub(crate) async fn put_repo_config_stamped(
    backend: &dyn Backend,
    repo: &str,
    config: &RepoConfig,
    expected_etag: Option<&str>,
    cipher: &Cipher,
) -> Result<(Cas, RepoConfig)> {
    if config.visibility == Visibility::Unlisted {
        crate::migrations::raise_reader_floor(backend, cipher, crate::migrations::READER_FLOOR).await?;
    }
    let stamped = RepoConfig {
        updated_at: Some(unix_secs()),
        ..config.clone()
    };
    let cas = RepoConfig::COLLECTION
        .put(backend, cipher, repo, &stamped, expected_etag)
        .await?;
    Ok((cas, stamped))
}

/// One repo-name index entry: which uid currently claims a full repo name
/// (`namespace/local-name`). Base64, not `Raw`: the name carries the `/`
/// between namespace and local name, and a raw `/` in an index segment
/// would relocate the pointer object into a sibling namespace instead of
/// naming one entry — which is exactly what `s3db`'s own segment check
/// refuses. `sanitize_path` already rules out `..`, control characters and
/// `\`; the separator is the one unsafe character left, and encoding is
/// what keeps it inside a single key segment.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct RepoUidPointer {
    #[serde(default)]
    uid: Uid,
}

const REPO_NAME_INDEX: SecondaryIndex = SecondaryIndex::new(super::INDEX_PREFIX, "repo-name", Segment::Base64);

/// The repo called `full_name`, `None` if there is none — the read side every
/// existing-repo lookup (browsing, clone, settings, fork's source, star
/// toggle) goes through before touching a repo's own uid-prefixed storage.
///
/// A claim whose repo calls itself something else is no answer: it is the name
/// it had before a move that couldn't release it, and permissions follow from
/// the namespace in the name asked for, so the previous owner would still be
/// let in as `Owner`. A repo without a config is still found, see
/// [`MissingRepoConfig`].
///
/// # Errors
///
/// The claim or the repo's config couldn't be read.
pub async fn resolve_repo_name(backend: &dyn Backend, cipher: &Cipher, full_name: &str) -> Result<Option<Uid>> {
    let Some(uid) = repo_name_claim(backend, cipher, full_name).await? else {
        return Ok(None);
    };
    if let Some(now) = moved_to(backend, cipher, full_name, &uid).await? {
        tracing::warn!(
            target: "gitquarry::repo",
            full_name,
            repo = %uid,
            now,
            "refused a repo's former name, which its move didn't release"
        );
        return Ok(None);
    }
    Ok(Some(uid))
}

/// What the repo `uid` calls itself, if that isn't `full_name`.
async fn moved_to(backend: &dyn Backend, cipher: &Cipher, full_name: &str, uid: &Uid) -> Result<Option<String>> {
    if uid.is_empty() {
        return Ok(None);
    }
    let found = find_repo_config(backend, uid.as_str(), cipher).await?;
    Ok(found
        .map(|(config, _etag)| config.full_name)
        .filter(|now| !now.is_empty() && now != full_name))
}

/// The uid in the claim on `full_name`, whatever its repo calls itself by now:
/// for telling whether the name is free, never for opening the repo
/// ([`resolve_repo_name`]).
pub async fn repo_name_claim(backend: &dyn Backend, cipher: &Cipher, full_name: &str) -> Result<Option<Uid>> {
    let (pointer, _etag) = REPO_NAME_INDEX
        .resolve::<RepoUidPointer>(backend, cipher, full_name)
        .await?;
    Ok(pointer.map(|p| p.uid))
}

/// Whether a repo keeps `full_name`, for an account or group that has just
/// reserved it as its own: a repo that claimed it since the first check either
/// shows up here or finds the reservation itself.
///
/// One that finds the reservation gives the name up at once, and one that
/// looked before it was there never does: only waiting tells them apart. A
/// claim kept for longer than this waits counts as the second, so the two never
/// both stay.
///
/// # Errors
///
/// The bucket couldn't be read.
pub async fn repo_name_kept_since(backend: &dyn Backend, full_name: &str) -> Result<bool> {
    // About a second and a half in all.
    const CHECKS: u32 = 7;
    let key = REPO_NAME_INDEX.key(full_name)?;
    for check in 1..=CHECKS {
        if !super::is_stored(backend, &key).await? {
            return Ok(false);
        }
        if check < CHECKS {
            super::cas_retry_backoff(check).await;
        }
    }
    Ok(true)
}

/// Every full name whose claim points at `uid`, sorted. Reads the whole
/// index, because it is keyed by name only: for a repo whose config, which
/// holds its name, is gone.
///
/// # Errors
///
/// The index couldn't be listed, or a claim couldn't be read.
pub(crate) async fn repo_names_claimed_by(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<Vec<String>> {
    let mut claimed = Vec::new();
    for name in claimed_repo_names(backend).await? {
        if repo_name_claim(backend, cipher, &name).await?.as_ref() == Some(uid) {
            claimed.push(name);
        }
    }
    Ok(claimed)
}

/// Every full name somebody claims, sorted.
///
/// # Errors
///
/// The index couldn't be listed.
pub async fn claimed_repo_names(backend: &dyn Backend) -> Result<Vec<String>> {
    names_indexed_under(backend, "repo-name").await
}

/// Whether repos are still stored under `namespace`, a top-level name nobody
/// holds: those of a deleted account or group, soft-deleted ones included.
/// Whoever took the name would reach them, so nobody may until they are moved
/// or purged. Always `false` for a subgroup path: deleting a subgroup gives its
/// repos to the group it was in, and another one of its name doesn't get them.
///
/// # Errors
///
/// The index couldn't be listed, or what a repo under the name is couldn't be
/// read.
pub async fn repos_left_under(backend: &dyn Backend, cipher: &Cipher, namespace: &str) -> Result<bool> {
    if namespace.contains('/') {
        return Ok(false);
    }
    let prefix = format!("{namespace}/");
    let names = claimed_repo_names(backend).await?;
    for name in names.iter().filter(|name| name.starts_with(&prefix)) {
        if claim_has_repo(backend, cipher, name).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the claim on `full_name` is of a repo called that, a soft-deleted one
/// included, and not one that a purge, a failed creation or a move left behind.
///
/// # Errors
///
/// The claim or the repo couldn't be read.
pub(crate) async fn claim_has_repo(backend: &dyn Backend, cipher: &Cipher, full_name: &str) -> Result<bool> {
    let Some(uid) = repo_name_claim(backend, cipher, full_name)
        .await?
        .filter(|uid| !uid.is_empty())
    else {
        return Ok(false);
    };
    match find_repo_config(backend, uid.as_str(), cipher).await? {
        Some((config, _etag)) if config.full_name.is_empty() || config.full_name == *full_name => Ok(true),
        // A move that lost the new name to another repo left it only this one,
        // and `domain::repo_name_repair` gives it back to whoever has the namespace.
        Some((config, _etag)) => Ok(repo_name_claim(backend, cipher, &config.full_name).await? != Some(uid)),
        // A repo that lost its config is still one; a claim that a purge or
        // a failed creation left behind has no manifest either.
        None => {
            let manifest = format!("{}/{uid}/{}", super::REPOS_PREFIX, super::remote::MANIFEST_SUFFIX);
            super::is_stored(backend, &manifest).await
        }
    }
}

/// The repo names that have an entry in `index`, one of the base64 ones, sorted.
async fn names_indexed_under(backend: &dyn Backend, index: &str) -> Result<Vec<String>> {
    let prefix = format!("{}/{index}/", super::INDEX_PREFIX);
    let keys = super::list_all_keys(backend, &prefix).await?;
    let mut names: Vec<String> = keys
        .iter()
        .filter_map(|key| indexed_repo_name(key.strip_prefix(&prefix)?))
        .collect();
    names.sort_unstable();
    Ok(names)
}

/// The repo name that `entry`, a key of one of the base64 indexes without the
/// index's own prefix, is for. `None` for one that doesn't decode: it predates
/// the base64 segments, no lookup finds it, so it claims nothing.
pub(crate) fn indexed_repo_name(entry: &str) -> Option<String> {
    use base64::Engine;
    let segment = entry.strip_suffix(".json")?;
    let name = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(segment).ok()?;
    String::from_utf8(name).ok()
}

/// A claim on a name its repo no longer goes by.
#[derive(Debug, PartialEq)]
pub struct FormerRepoName {
    pub former: String,
    pub uid: Uid,
    pub now: String,
}

/// `former` as a [`FormerRepoName`], or `None` if its claim is none, is of a
/// repo that has no config, or is of one still called that.
///
/// # Errors
///
/// The claim or the repo's config couldn't be read.
pub async fn former_repo_name(
    backend: &dyn Backend,
    cipher: &Cipher,
    former: String,
) -> Result<Option<FormerRepoName>> {
    let Some(uid) = repo_name_claim(backend, cipher, &former).await? else {
        return Ok(None);
    };
    let now = moved_to(backend, cipher, &former, &uid).await?;
    Ok(now.map(|now| FormerRepoName { former, uid, now }))
}

/// What [`release_former_repo_name`] did about a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormerNameOutcome {
    Released,
    /// The repo goes by it again, or it changed hands or was released since.
    NotFormer,
    /// The name the repo goes by now doesn't lead to it, so this claim is the
    /// only one it has left. Nothing was released.
    OnlyClaim,
}

/// Deletes the claim on a name its repo no longer goes by, for an operator
/// cleaning up after a move that couldn't. Safe beside a server that is moving
/// the repo or creating another one under that name: a claim written since
/// this reads it is never deleted.
///
/// # Errors
///
/// The claims or the repo's config couldn't be read, the claim on its current
/// name kept changing, or the former one couldn't be deleted and is still there.
pub async fn release_former_repo_name(
    backend: &dyn Backend,
    cipher: &Cipher,
    name: &FormerRepoName,
) -> Result<FormerNameOutcome> {
    let FormerRepoName { former, uid, now } = name;
    // Before the config, for the reason in `release_unused_repo_name`.
    let (pointer, etag) = REPO_NAME_INDEX
        .resolve::<RepoUidPointer>(backend, cipher, former)
        .await?;
    let Some(etag) = etag.filter(|_| pointer.is_some_and(|p| p.uid == *uid)) else {
        return Ok(FormerNameOutcome::NotFormer);
    };
    // Rewritten rather than only read, as a move does before it releases its
    // old name: whoever is about to take the current one over then can't, and
    // that move would go back to this one.
    if repo_name_claim(backend, cipher, now).await?.as_ref() != Some(uid)
        || !confirm_repo_name(backend, cipher, now, uid).await?
    {
        return Ok(FormerNameOutcome::OnlyClaim);
    }
    if repo_config_uncached(backend, cipher, uid).await?.full_name != *now {
        return Ok(FormerNameOutcome::NotFormer);
    }
    // The move that left the claim may have stopped before its redirect too.
    put_repo_redirect(backend, cipher, former, uid).await?;
    Ok(match backend.delete_cas(&REPO_NAME_INDEX.key(former)?, &etag).await? {
        Cas::Ok => FormerNameOutcome::Released,
        Cas::Conflict => FormerNameOutcome::NotFormer,
    })
}

/// The repo's config as the bucket holds it now: this process's read cache can
/// still answer with the one from before a move that another process made.
///
/// # Errors
///
/// The repo has no config, or it can't be read.
pub(crate) async fn repo_config_uncached(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<RepoConfig> {
    let key = RepoConfig::COLLECTION.key(uid.as_str())?;
    let sealed = tempfile::Builder::new()
        .prefix(".gitquarry-tmp-")
        .tempfile()
        .context("creating a temp file for the repo config")?
        .into_temp_path();
    // The only read of a whole object that no cache answers.
    backend.get_stream(&key, &sealed).await?;
    let sealed = tokio::fs::read(&sealed)
        .await
        .with_context(|| format!("reading downloaded {key}"))?;
    let plain = cipher
        .open(&key, &sealed)
        .with_context(|| format!("decrypting {key}"))?;
    rmp_serde::from_slice(&plain).with_context(|| format!("{key} is invalid"))
}

/// Deletes the claim on `full_name` while `uid` still holds it, so neither a
/// purged repo nor one that never came to exist can free a name another one
/// took over since. Call it only once `uid` has no use for the name.
///
/// # Errors
///
/// The claim couldn't be read or deleted: the name stays taken until a create
/// finds that its repo is gone ([`claim_repo_name_self_healing`]).
pub async fn release_repo_name(backend: &dyn Backend, cipher: &Cipher, full_name: &str, uid: &Uid) -> Result<()> {
    let (pointer, etag) = REPO_NAME_INDEX
        .resolve::<RepoUidPointer>(backend, cipher, full_name)
        .await?;
    if let Some(etag) = etag
        && pointer.is_some_and(|p| p.uid == *uid)
    {
        // `Conflict`: someone else holds the name by now.
        let _ = backend.delete_cas(&REPO_NAME_INDEX.key(full_name)?, &etag).await?;
    }
    Ok(())
}

/// [`release_repo_name`] unless `uid`'s own config carries `full_name`, for
/// a move that lost its race or is done with its old name. Two moves of one
/// repo share the claim on a name they both want, so the uid in it can't say
/// that the other one is using it.
///
/// # Errors
///
/// The claim or the config couldn't be read, or the claim couldn't be deleted.
/// A name whose use can't be ruled out stays claimed, because a spare claim
/// opens nothing ([`resolve_repo_name`]) while a missing one hides the repo.
pub(crate) async fn release_unused_repo_name(
    backend: &dyn Backend,
    cipher: &Cipher,
    full_name: &str,
    uid: &Uid,
) -> Result<()> {
    // The claim before the config: a move that stores this name after the
    // config is read rewrites the claim (`confirm_repo_name`), and then
    // this etag no longer deletes it. A cached config breaks that order.
    let (pointer, etag) = REPO_NAME_INDEX
        .resolve::<RepoUidPointer>(backend, cipher, full_name)
        .await?;
    let (Some(pointer), Some(etag)) = (pointer, etag) else {
        return Ok(());
    };
    if pointer.uid != *uid {
        return Ok(());
    }
    let config = repo_config_uncached(backend, cipher, uid).await?;
    if config.full_name != full_name {
        let _ = backend.delete_cas(&REPO_NAME_INDEX.key(full_name)?, &etag).await?;
    }
    Ok(())
}

/// [`release_unused_repo_name`] for the name a move replaced: it is left
/// redirecting to the repo ([`repo_redirect`]). Nothing is written for a name
/// the repo doesn't hold, which may be another repo's.
///
/// The redirect goes in while the claim is still this repo's, so whoever takes
/// the name afterwards finds it there to drop ([`drop_repo_redirect`]) and
/// can't be overtaken by this write.
///
/// # Errors
///
/// As [`release_unused_repo_name`], and the redirect couldn't be written: the
/// name stays claimed then.
pub(crate) async fn retire_repo_name(backend: &dyn Backend, cipher: &Cipher, full_name: &str, uid: &Uid) -> Result<()> {
    let (pointer, etag) = REPO_NAME_INDEX
        .resolve::<RepoUidPointer>(backend, cipher, full_name)
        .await?;
    let (Some(pointer), Some(etag)) = (pointer, etag) else {
        return Ok(());
    };
    if pointer.uid != *uid {
        return Ok(());
    }
    let config = repo_config_uncached(backend, cipher, uid).await?;
    if config.full_name != full_name {
        put_repo_redirect(backend, cipher, full_name, uid).await?;
        let _ = backend.delete_cas(&REPO_NAME_INDEX.key(full_name)?, &etag).await?;
    }
    Ok(())
}

/// Names repos had before a move, each pointing at the repo that left it:
/// `.conf/index/repo-redirect/<base64 name>.json`. By uid, so a repo moved
/// again needs no entry rewritten, and no entry leads to another one.
const REPO_REDIRECT_INDEX: SecondaryIndex = SecondaryIndex::new(super::INDEX_PREFIX, "repo-redirect", Segment::Base64);

/// The repo that went by `former` until a move, whatever became of either
/// since: the entry alone says neither that the repo still exists nor that
/// nothing else took the name. `domain::repo_redirect::moved` is the lookup
/// that checks both, and the one a request goes through.
///
/// # Errors
///
/// The entry couldn't be read.
pub async fn repo_redirect(backend: &dyn Backend, cipher: &Cipher, former: &str) -> Result<Option<Uid>> {
    let entry = repo_redirect_entry(backend, cipher, former).await?;
    Ok(entry.map(|(uid, _etag)| uid))
}

/// [`repo_redirect`] with the etag to delete the entry at.
pub(crate) async fn repo_redirect_entry(
    backend: &dyn Backend,
    cipher: &Cipher,
    former: &str,
) -> Result<Option<(Uid, String)>> {
    let (pointer, etag) = REPO_REDIRECT_INDEX
        .resolve::<RepoUidPointer>(backend, cipher, former)
        .await?;
    Ok(pointer.map(|p| p.uid).filter(|uid| !uid.is_empty()).zip(etag))
}

/// Where the redirects are, with the trailing `/`.
pub(crate) fn repo_redirect_prefix() -> String {
    format!("{}/repo-redirect/", super::INDEX_PREFIX)
}

/// The repo that the redirect stored at `key` leads to, for a backup's copy,
/// whose key isn't the index's own.
///
/// # Errors
///
/// The entry couldn't be read.
pub(crate) async fn repo_redirect_at(backend: &dyn Backend, cipher: &Cipher, key: &str) -> Result<Option<Uid>> {
    let (pointer, _etag) = super::get_json::<RepoUidPointer>(backend, key, cipher).await?;
    Ok(Some(pointer.uid).filter(|uid| !uid.is_empty()))
}

/// Points `former` at `uid` unless it has an entry, which is the `Conflict`.
///
/// # Errors
///
/// The bucket refused or failed.
pub(crate) async fn create_repo_redirect(
    backend: &dyn Backend,
    cipher: &Cipher,
    former: &str,
    uid: &Uid,
) -> Result<Cas> {
    let redirect = RepoUidPointer { uid: uid.clone() };
    REPO_REDIRECT_INDEX
        .put_raw(backend, cipher, former, &redirect, None)
        .await
}

/// Every name that has a redirect, sorted.
///
/// # Errors
///
/// The index couldn't be listed.
pub async fn redirected_repo_names(backend: &dyn Backend) -> Result<Vec<String>> {
    names_indexed_under(backend, "repo-redirect").await
}

/// Deletes the redirect from `former` if it is still the one read at `etag`.
pub(crate) async fn delete_repo_redirect_at(backend: &dyn Backend, former: &str, etag: &str) -> Result<Cas> {
    backend.delete_cas(&REPO_REDIRECT_INDEX.key(former)?, etag).await
}

/// Removes every redirect to `uid`, for a repo that is gone for good. Reads
/// the whole index, because it is keyed by the former name only.
///
/// # Errors
///
/// The index couldn't be listed, or an entry couldn't be read or deleted; the
/// others were still seen to. What stays is answered by nothing
/// (`domain::repo_redirect::moved`), and `gitquarry fsck` lists it.
pub(crate) async fn drop_repo_redirects_to(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<()> {
    const READS_AT_ONCE: usize = 16;
    let mut drops = stream::iter(redirected_repo_names(backend).await?)
        .map(|former| async move {
            match repo_redirect_entry(backend, cipher, &former).await? {
                // `Conflict`: another repo has left that name since.
                Some((to, etag)) if to == *uid => delete_repo_redirect_at(backend, &former, &etag).await.map(drop),
                _ => Ok(()),
            }
        })
        .buffer_unordered(READS_AT_ONCE);
    let mut outcome = Ok(());
    while let Some(dropped) = drops.next().await {
        outcome = outcome.and(dropped);
    }
    outcome
}

/// Points `former` at `uid`, over whatever repo left that name before.
async fn put_repo_redirect(backend: &dyn Backend, cipher: &Cipher, former: &str, uid: &Uid) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    let redirect = RepoUidPointer { uid: uid.clone() };
    for attempt in 1..=MAX_ATTEMPTS {
        let (pointer, etag) = REPO_REDIRECT_INDEX
            .resolve::<RepoUidPointer>(backend, cipher, former)
            .await?;
        if pointer.as_ref() == Some(&redirect) {
            return Ok(());
        }
        match REPO_REDIRECT_INDEX
            .put_raw(backend, cipher, former, &redirect, etag.as_deref())
            .await?
        {
            Cas::Ok => return Ok(()),
            Cas::Conflict => super::cas_retry_backoff(attempt).await,
        }
    }
    anyhow::bail!("the redirect from {former} kept changing concurrently")
}

/// Removes the redirect from `name`, for whoever has just taken the name: a
/// new repo, a repo moved onto it, or a group. Otherwise the name would lead
/// to the repo that left it again once its new holder is gone, which is why a
/// holder about to go calls it too, in case it failed back then.
///
/// # Errors
///
/// The entry couldn't be read or deleted, or kept changing. It is then
/// answered by nothing while `name` is held (`domain::repo_redirect::moved`).
pub(crate) async fn drop_repo_redirect(backend: &dyn Backend, name: &str) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    let key = REPO_REDIRECT_INDEX.key(name)?;
    for attempt in 1..=MAX_ATTEMPTS {
        let (_sealed, etag) = backend.get(&key).await?;
        let Some(etag) = etag else {
            return Ok(());
        };
        match backend.delete_cas(&key, &etag).await? {
            Cas::Ok => return Ok(()),
            Cas::Conflict => super::cas_retry_backoff(attempt).await,
        }
    }
    anyhow::bail!("the redirect from {name} kept changing concurrently")
}

/// [`drop_repo_redirect`] for a caller whose own work is done by now: logs a
/// failure.
pub(crate) async fn try_drop_repo_redirect(backend: &dyn Backend, name: &str) {
    if let Err(error) = drop_repo_redirect(backend, name).await {
        tracing::warn!(
            target: "gitquarry::repo",
            name,
            error = without_contents(&error),
            "couldn't remove the redirect a taken name had"
        );
    }
}

/// [`release_unused_repo_name`] for a caller already answering for something
/// else, which a name left claimed doesn't change: logs a failure.
pub(crate) async fn try_release_unused_repo_name(backend: &dyn Backend, cipher: &Cipher, full_name: &str, uid: &Uid) {
    if let Err(error) = release_unused_repo_name(backend, cipher, full_name, uid).await {
        tracing::warn!(
            full_name,
            uid = uid.as_str(),
            error = without_contents(&error),
            "couldn't release a repo name"
        );
    }
}

/// Settles `uid`'s claim on `full_name` once its repo exists: `false` if
/// another create took the name over while it didn't
/// ([`claim_repo_name_self_healing`] with a `still_live` that said no).
///
/// Rewrites the claim rather than only reading it: a create that found this
/// repo missing just before it existed is about to write over the etag it
/// read, and only a new etag stops it. A move confirms its new name for the
/// same reason, against [`release_unused_repo_name`].
///
/// # Errors
///
/// The claim couldn't be read or written, or kept changing.
pub(crate) async fn confirm_repo_name(
    backend: &dyn Backend,
    cipher: &Cipher,
    full_name: &str,
    uid: &Uid,
) -> Result<bool> {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        let (pointer, etag) = REPO_NAME_INDEX
            .resolve::<RepoUidPointer>(backend, cipher, full_name)
            .await?;
        if pointer.is_some_and(|p| p.uid != *uid) {
            return Ok(false);
        }
        let claim = RepoUidPointer { uid: uid.clone() };
        match REPO_NAME_INDEX
            .put_raw(backend, cipher, full_name, &claim, etag.as_deref())
            .await?
        {
            Cas::Ok => return Ok(true),
            Cas::Conflict => super::cas_retry_backoff(attempt).await,
        }
    }
    anyhow::bail!("the claim on {full_name} kept changing concurrently")
}

/// Self-healing repo-name claim: attempts a fresh CAS-create for `uid`; on
/// conflict, asks `still_live` whether the uid currently holding the claim
/// still has a real repo behind it before either refusing (genuine claim —
/// `Ok(false)`) or reclaiming a stale one (that uid's own data is gone — a
/// deleted repo whose `release_repo_name` never ran, or lost the race with
/// it). `still_live` takes a `&Uid` since checking existence needs a live
/// `Remote`, which this module doesn't depend on (avoids a cycle with
/// `storage::remote`, which already depends on this module for
/// `get_repo_config`) — the caller (`AppContext::create_repo`) supplies it.
pub async fn claim_repo_name_self_healing<F, Fut>(
    backend: &dyn Backend,
    cipher: &Cipher,
    full_name: &str,
    uid: &Uid,
    still_live: F,
) -> Result<bool>
where
    F: FnOnce(&Uid) -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    REPO_NAME_INDEX
        .claim_self_healing(
            backend,
            cipher,
            full_name,
            &RepoUidPointer { uid: uid.clone() },
            |existing| async move {
                if existing.uid.is_empty() {
                    return Ok(false); // nothing there at all — not a live claim
                }
                still_live(&existing.uid).await
            },
        )
        .await
}

/// The `Uid` either `OwnerRef` variant wraps, regardless of which.
fn owner_uid(owner: &OwnerRef) -> &Uid {
    match owner {
        OwnerRef::User(uid) | OwnerRef::Group(uid) => uid,
    }
}

fn owner_index(owner: &OwnerRef) -> Collection {
    let (kind, uid) = match owner {
        OwnerRef::User(uid) => ("user", uid),
        OwnerRef::Group(uid) => ("group", uid),
    };
    Collection::new_owned(format!("{}/repo-owner/{kind}/{uid}", super::INDEX_PREFIX)).without_history()
}

/// Marks `repo_uid` as owned by `owner` — lets `auth::web::profile` list a
/// profile's repos by scanning only `owner_index_prefix(owner)` instead of
/// every repo in the bucket. Best-effort like every other index in this
/// module: a missed write just hides the repo from its owner's profile page
/// until the next write to that repo's config touches this index again,
/// never a correctness problem for anything that already has the repo's own
/// uid (direct URL, clone, settings page). `expected_etag: None` is a
/// create-only CAS; a `Conflict` just means the entry is already there
/// (idempotent retry, or this owner never lost it), so it's fine to ignore.
/// A no-op if `owner`'s own uid is empty (`Uid::default()`, the "no claim"
/// sentinel — see [`Uid::is_empty`]'s doc comment): that's not a real owner
/// to index under, and indexing it anyway would build a key with an empty
/// path segment that [`list_owned_repo_uids`] would still happily read
/// back, silently masking the underlying data problem instead of
/// surfacing it.
pub async fn add_owner_index(backend: &dyn Backend, cipher: &Cipher, owner: &OwnerRef, repo_uid: &Uid) {
    let _ = index_owner(backend, cipher, owner, repo_uid).await;
}

/// [`add_owner_index`] for a caller that must know that the entry is there,
/// as `auth::access::index_repo_permission` is.
///
/// # Errors
///
/// The entry couldn't be written; one already there is no error, nor is an
/// `owner` with no uid, which is never indexed.
pub async fn index_owner(backend: &dyn Backend, cipher: &Cipher, owner: &OwnerRef, repo_uid: &Uid) -> Result<()> {
    if owner_uid(owner).is_empty() {
        return Ok(());
    }
    let _ = owner_index(owner)
        .put(backend, cipher, repo_uid.as_str(), &(), None)
        .await?;
    Ok(())
}

/// Best-effort like [`add_owner_index`] — call when `repo_uid` stops
/// belonging to `owner` (rename/transfer to a new owner, deletion). Same
/// empty-uid guard as [`add_owner_index`] — nothing valid was ever indexed
/// there to remove.
pub async fn remove_owner_index(backend: &dyn Backend, cipher: &Cipher, owner: &OwnerRef, repo_uid: &Uid) {
    if owner_uid(owner).is_empty() {
        return;
    }
    let _ = owner_index(owner).delete(backend, cipher, repo_uid.as_str()).await;
}

/// Every repo uid currently indexed under `owner` — a hint, not a fact: a
/// stale entry (left behind by a failed `remove_owner_index`) can point at a
/// repo that no longer belongs to `owner`, so callers still compare
/// `RepoConfig::owner` themselves once they fetch it, same doctrine
/// `auth::access`'s uid-reverse-indexes already follow.
pub async fn list_owned_repo_uids(backend: &dyn Backend, owner: &OwnerRef) -> Result<Vec<Uid>> {
    if owner_uid(owner).is_empty() {
        return Ok(Vec::new());
    }
    Ok(owner_index(owner)
        .list_names(backend)
        .await?
        .into_iter()
        .map(Uid::from)
        .collect())
}

/// Best-effort `+= delta_bytes` on `uid`'s own `RepoConfig::pack_bytes`, by
/// [`count_bytes`]. Called once per pack actually uploaded
/// (`mirror::hook::run_pre_receive_hook`).
pub async fn bump_pack_bytes(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, delta_bytes: u64) {
    count_bytes(backend, cipher, uid, "pack", delta_bytes, |config| {
        &mut config.pack_bytes
    })
    .await;
}

/// Same as [`bump_pack_bytes`], for `RepoConfig::lfs_bytes` — called once
/// per genuinely new LFS object upload (the caller only calls this when
/// the oid didn't already exist, see that field's own doc comment).
pub async fn bump_lfs_bytes(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, delta_bytes: u64) {
    count_bytes(backend, cipher, uid, "lfs", delta_bytes, |config| &mut config.lfs_bytes).await;
}

/// Adds `delta_bytes` to the counter `field` picks, retrying a lost CAS: an
/// LFS upload usually lands right after a push, whose out-of-process hook has
/// just rewritten this config behind the server's read cache, so its first
/// attempt almost always conflicts, and nothing recounts bytes dropped here,
/// which the owner's quota then never sees. A failure that survives the
/// retries is logged, not returned, since the bytes are already stored.
async fn count_bytes(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    kind: &str,
    delta_bytes: u64,
    field: impl Fn(&mut RepoConfig) -> &mut u64,
) {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        // A `Conflict` evicts the cached copy, so this re-read is fresh.
        let (mut config, etag) = match find_repo_config(backend, uid.as_str(), cipher).await {
            Ok(None) => return,
            Ok(Some(found)) => found,
            Err(e) => {
                tracing::warn!(repo = %uid, kind, delta_bytes, error = %e, "couldn't read repo config to count bytes");
                return;
            }
        };
        let counter = field(&mut config);
        *counter = counter.saturating_add(delta_bytes);
        match put_repo_config(backend, uid.as_str(), &config, Some(&etag), cipher).await {
            Ok(Cas::Ok) => return,
            Ok(Cas::Conflict) => super::cas_retry_backoff(attempt).await,
            Err(e) => {
                tracing::warn!(repo = %uid, kind, delta_bytes, error = %e, "couldn't write repo config to count bytes");
                return;
            }
        }
    }
    tracing::warn!(repo = %uid, kind, delta_bytes, "bytes left uncounted: repo config kept changing concurrently");
}

/// Stamps [`RepoConfig::last_push`]/[`RepoConfig::last_push_commits`] with
/// the current time and `commits` — see those fields' own doc comments for
/// who calls this and why. Best-effort and tried once: a lost CAS race here
/// is invisible to anything but the home page's "updated" stamp.
pub async fn touch_last_push(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, commits: u32, branch: &str) {
    let Ok((mut config, etag)) = get_repo_config(backend, uid.as_str(), cipher).await else {
        return;
    };
    config.last_push = Some(unix_secs());
    config.last_push_commits = Some(commits);
    config.last_push_branch = Some(branch.to_string());
    let _ = put_repo_config(backend, uid.as_str(), &config, etag.as_deref(), cipher).await;
}

/// Sum of `pack_bytes + lfs_bytes`, plus the bytes of every release asset,
/// live or in the release trash, across every repo currently indexed under
/// `owner` — what `auth::access::quota::check` compares against the owner's
/// own limit. One `RepoConfig` fetch per owned repo (a bounded, per-owner
/// count, not a bucket-wide scan) rather than maintaining a second, separate
/// aggregate that would need its own consistency story on top of each repo's
/// own best-effort fields.
///
/// Release assets are counted from their release metadata and trash records
/// (`remote::release_bytes`) rather than a counter: the trash per decision
/// D1 of #510, trashed bytes stay billed to the owner for as long as they
/// are kept, and the live assets the same way so a trash or a restore moves
/// bytes between the two without changing the total.
///
/// # Errors
///
/// A release or trash record that can't be read or decrypted fails the sum,
/// and so does a failed listing. A config that is gone or can't be read
/// doesn't: the repo then counts for what the bucket holds of it, or losing
/// the counters would give its owner that room again. Of a purged repo still
/// in the index that is nothing.
pub async fn sum_owner_repo_bytes(backend: &dyn Backend, cipher: &Cipher, owner: &OwnerRef) -> Result<u64> {
    let uids = list_owned_repo_uids(backend, owner).await?;
    let mut total = 0u64;
    for uid in uids {
        let bytes = match find_repo_config(backend, uid.as_str(), cipher).await {
            Ok(Some((config, _etag))) => repo_bytes(backend, cipher, &uid, &config).await?,
            // Any error: a bucket that is down fails the listing just as well.
            Ok(None) | Err(_) => measured_repo_bytes(backend, cipher, &uid).await?,
        };
        total = total.saturating_add(bytes);
    }
    Ok(total)
}

/// [`repo_bytes`] without the counters of a `RepoConfig`, from a listing of the
/// stored objects.
async fn measured_repo_bytes(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<u64> {
    let measured = RepoConfig {
        pack_bytes: crate::maintenance::repack::pack_stats(backend, uid).await?.bytes,
        lfs_bytes: crate::maintenance::lfs::lfs_stats(backend, uid).await?.bytes,
        ..Default::default()
    };
    repo_bytes(backend, cipher, uid, &measured).await
}

/// One repo's share of [`sum_owner_repo_bytes`], `config` being its current
/// `RepoConfig`.
///
/// # Errors
///
/// A release or trash record that can't be read or decrypted.
pub(crate) async fn repo_bytes(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, config: &RepoConfig) -> Result<u64> {
    let releases = super::remote::release_bytes(backend, cipher, uid.as_str()).await?;
    Ok(config
        .pack_bytes
        .saturating_add(config.lfs_bytes)
        .saturating_add(releases))
}

fn visible_index() -> Collection {
    Collection::new_owned(format!("{}/repo-visible", super::INDEX_PREFIX)).without_history()
}

/// Keeps `.conf/index/repo-visible/<repo-uid>.json` in sync with whether a
/// repo is currently anything other than `Private` — lets
/// `webui::repo::list_visible_repos` (the site's anonymous index, its highest-
/// traffic page) skip fetching, and thus ever touching, a `Private` repo's
/// config at all, instead of fetching every repo in the bucket just to
/// filter most of them back out. Best-effort, same tolerance as
/// [`add_owner_index`]: a missed write either hides a visible repo from the
/// index (self-heals on the next config write) or, worse but still
/// self-healing, leaves a since-privated repo's uid in the index one write
/// cycle longer — harmless, since `list_visible_repos` re-checks
/// `RepoConfig::visibility` itself before showing anything.
pub async fn set_visible_index(backend: &dyn Backend, cipher: &Cipher, repo_uid: &Uid, visible: bool) {
    if visible {
        let _ = index_visible(backend, cipher, repo_uid).await;
    } else {
        let _ = visible_index().delete(backend, cipher, repo_uid.as_str()).await;
    }
}

/// [`set_visible_index`]'s `visible` half for a caller that must know that
/// the entry is there.
///
/// # Errors
///
/// The entry couldn't be written; one already there is no error.
pub async fn index_visible(backend: &dyn Backend, cipher: &Cipher, repo_uid: &Uid) -> Result<()> {
    let _ = visible_index()
        .put(backend, cipher, repo_uid.as_str(), &(), None)
        .await?;
    Ok(())
}

/// Every repo uid currently indexed as visible — same "hint, not a fact"
/// doctrine as [`list_owned_repo_uids`].
pub async fn list_visible_repo_uids(backend: &dyn Backend) -> Result<Vec<Uid>> {
    Ok(visible_index()
        .list_names(backend)
        .await?
        .into_iter()
        .map(Uid::from)
        .collect())
}

/// Where [`set_deleted_index`]'s entries are, with its trailing `/`.
pub(crate) fn deleted_index_prefix() -> String {
    format!("{}/", deleted_index_root())
}

fn deleted_index_root() -> String {
    format!("{}/repo-deleted", super::INDEX_PREFIX)
}

fn deleted_index() -> Collection {
    Collection::new_owned(deleted_index_root()).without_history()
}

/// Keeps `.conf/index/repo-deleted/<repo-uid>.json` in sync with whether a
/// repo is currently soft-deleted (`RepoConfig::deleted_at` set) — lets
/// `mirror::deleted_repo_sweep` find grace-expired repos by scanning only
/// this small index instead of every repo in the bucket, same reasoning
/// [`set_visible_index`] already has for the site's anonymous listing. Same
/// best-effort tolerance: a missed write either strands an entry here
/// (harmless — the sweep re-checks `RepoConfig::deleted_at` before touching
/// anything) or misses one, and then nothing ever purges the repo: whoever
/// marks one deleted calls [`index_deleted`].
pub async fn set_deleted_index(backend: &dyn Backend, cipher: &Cipher, repo_uid: &Uid, deleted: bool) {
    if deleted {
        let _ = index_deleted(backend, cipher, repo_uid).await;
    } else {
        let _ = deleted_index().delete(backend, cipher, repo_uid.as_str()).await;
    }
}

/// [`set_deleted_index`]'s `deleted` half for a caller that must know that
/// the entry is there.
///
/// # Errors
///
/// The entry couldn't be written; one already there is no error.
pub async fn index_deleted(backend: &dyn Backend, cipher: &Cipher, repo_uid: &Uid) -> Result<()> {
    let _ = deleted_index()
        .put(backend, cipher, repo_uid.as_str(), &(), None)
        .await?;
    Ok(())
}

/// Every repo uid currently indexed as soft-deleted — same "hint, not a
/// fact" doctrine as [`list_visible_repo_uids`].
pub async fn list_deleted_repo_uids(backend: &dyn Backend) -> Result<Vec<Uid>> {
    Ok(deleted_index()
        .list_names(backend)
        .await?
        .into_iter()
        .map(Uid::from)
        .collect())
}

fn mirrors_enabled_index() -> Collection {
    Collection::new_owned(format!("{}/mirrors-enabled", super::INDEX_PREFIX)).without_history()
}

/// Keeps `.conf/index/mirrors-enabled/<repo-uid>.json` in sync with whether
/// this repo currently has at least one enabled external mirror — same
/// "hint, not a fact" doctrine as [`set_visible_index`]. Relocated here from
/// `mirror::external::access` (see `docs/external-mirror-concept.md`)
/// so `mirror::hook`'s pre-receive path can answer "does this repo have any
/// enabled mirror" — the same question the periodic sync tick already asks
/// via [`list_repos_with_enabled_mirrors`] — without depending on the crate
/// that owns the mirror CRUD/validation surface. The write side lives in
/// that crate, which calls this after every create/update/delete.
/// `Err` only on the enable side, and on purpose: this index is the *only*
/// thing that tells either sync path a repo has a mirror at all
/// (`has_enabled_mirror`, `list_repos_with_enabled_mirrors`), so a lost
/// write there leaves a mirror that looks configured and never syncs, with
/// nothing anywhere saying why. The caller propagates it so the settings
/// tab can. A lost *disable* stays silent, matching the "hint, not a fact"
/// doctrine — a stale entry only costs the sweep one wasted lookup, since
/// it re-reads the repo's real mirrors before syncing anything.
pub async fn set_mirrors_enabled_index(
    backend: &dyn Backend,
    cipher: &Cipher,
    repo_uid: &Uid,
    enabled: bool,
) -> Result<()> {
    if enabled {
        // `Cas::Conflict` means an entry is already there, which is exactly
        // the state being asked for — not a failure.
        let _ = mirrors_enabled_index()
            .put(backend, cipher, repo_uid.as_str(), &(), None)
            .await?;
    } else {
        let _ = mirrors_enabled_index().delete(backend, cipher, repo_uid.as_str()).await;
    }
    Ok(())
}

/// `true` if [`set_mirrors_enabled_index`] last recorded this repo as having
/// an enabled mirror — a single indexed lookup `mirror::hook` uses instead
/// of listing and decrypting the repo's whole mirrors collection just to
/// check one bool.
pub async fn has_enabled_mirror(backend: &dyn Backend, cipher: &Cipher, repo_uid: &Uid) -> bool {
    mirrors_enabled_index()
        .get::<()>(backend, cipher, repo_uid.as_str())
        .await
        .is_ok_and(|(entry, _)| entry.is_some())
}

/// Every repo uid currently indexed as having at least one enabled external
/// mirror — same "hint, not a fact" doctrine as [`list_visible_repo_uids`]:
/// the periodic sync tick re-fetches and re-filters each repo's actual
/// mirrors before syncing anything, so a stale entry here just costs one
/// wasted lookup, never a wrong sync.
pub async fn list_repos_with_enabled_mirrors(backend: &dyn Backend) -> Result<Vec<Uid>> {
    Ok(mirrors_enabled_index()
        .list_names(backend)
        .await?
        .into_iter()
        .map(Uid::from)
        .collect())
}
