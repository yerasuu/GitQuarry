//! Puts a repo back under the name it had before a move that couldn't be
//! undone ([`super::repo::NameTrouble::NewTaken`]): its config says it is called
//! what another repo is, and it holds only its old name, so it opens under
//! neither.

use super::repo::{owner_called, slugify_repo_name};
use crate::crypto::Cipher;
use crate::storage::entities::RepoConfig;
use crate::storage::settings::{self, FormerRepoName};
use crate::storage::{Backend, Cas};
use anyhow::Result;

/// What [`put_back`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutBack {
    Done,
    /// Something changed since the repo was found stranded, or it is being
    /// purged. The config was left as it was.
    Changed,
    /// No account or group has the old name's namespace any more, so there is
    /// nobody to give the repo back to. Nothing was written.
    NoOwner,
}

/// Whether the repo of `name` opens under no name at all because the one it
/// calls itself by is another repo's, which goes by it. A claim alone doesn't
/// say so: it may be of a move or a create under way.
///
/// # Errors
///
/// The claim or the other repo's config couldn't be read.
pub async fn is_stranded(backend: &dyn Backend, cipher: &Cipher, name: &FormerRepoName) -> Result<bool> {
    let holder = settings::repo_name_claim(backend, cipher, &name.now).await?;
    let Some(holder) = holder.filter(|holder| *holder != name.uid && !holder.is_empty()) else {
        return Ok(false);
    };
    let found = settings::find_repo_config(backend, holder.as_str(), cipher).await?;
    Ok(found.is_some_and(|(config, _etag)| config.full_name == name.now))
}

/// Gives a stranded repo its old name back, and with it the owner that name's
/// namespace has, as undoing the move would have. Safe beside a server that is
/// moving or purging the repo: the config is only written if nobody else did
/// meanwhile.
///
/// The caller picks `name`: a repo that holds several former ones may have had
/// a different owner under each.
///
/// # Errors
///
/// A claim, a config or the owner couldn't be read, or the config couldn't be
/// written.
pub async fn put_back(backend: &dyn Backend, cipher: &Cipher, name: &FormerRepoName) -> Result<PutBack> {
    let FormerRepoName { former, uid, now } = name;
    let (namespace, local) = former.rsplit_once('/').unwrap_or((former, former));
    let owner = owner_called(backend, cipher, namespace).await?;
    if owner.is_none() && former.contains('/') {
        return Ok(PutBack::NoOwner);
    }
    // Confirming rewrites the claim, so whoever is about to take it over can't.
    if settings::repo_name_claim(backend, cipher, former).await?.as_ref() != Some(uid)
        || !settings::confirm_repo_name(backend, cipher, former, uid).await?
        || !is_stranded(backend, cipher, name).await?
    {
        return Ok(PutBack::Changed);
    }
    let Some((config, etag)) = settings::find_repo_config(backend, uid.as_str(), cipher).await? else {
        return Ok(PutBack::Changed);
    };
    if config.full_name != *now || config.purge_started_at.is_some() {
        return Ok(PutBack::Changed);
    }
    let new_owner = config.owner.clone();
    let restored = RepoConfig {
        full_name: former.clone(),
        owner,
        // The one the move gave it would have the next listing rename the repo
        // after it (`super::repo::backfill_slug`).
        display_name: config
            .display_name
            .clone()
            .filter(|display| slugify_repo_name(display).as_deref() == Some(local)),
        ..config
    };
    if settings::put_repo_config(backend, uid.as_str(), &restored, Some(&etag), cipher).await? == Cas::Conflict {
        return Ok(PutBack::Changed);
    }
    if restored.owner != new_owner {
        if let Some(owner) = &new_owner {
            settings::remove_owner_index(backend, cipher, owner, uid).await;
        }
        if let Some(owner) = &restored.owner {
            settings::add_owner_index(backend, cipher, owner, uid).await;
        }
    }
    Ok(PutBack::Done)
}
