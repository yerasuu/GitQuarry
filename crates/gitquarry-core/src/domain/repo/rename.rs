//! Renaming and transferring a repo, and what a move that only half happened reports.

use super::conf::{ConfPatch, set_conf_over};
use crate::app::{AppContext, ResolvedRepo};
use crate::crypto::Cipher;
use crate::owner_quota::{self, HeldRoom, OverQuota};
use crate::repo_quota::{self, TooManyRepos};
use crate::storage::entities::{OwnerRef, RepoConfig};
use crate::storage::uid::Uid;
use crate::storage::{self, Backend, Cas};
use crate::unwritten::Unwritten;
use anyhow::{Result, bail};
use gitquarry_wire::without_contents;

/// Relocates the repo — since physical storage is keyed by `resolved.uid`,
/// not by its display name, this is a pure metadata update: claim
/// `new_full_name` in the repo-name index for the *same* uid, rewrite
/// `full_name`/`owner` on the *same* `RepoConfig` object, release the old
/// name claim, which from then on redirects to the repo
/// ([`repo_redirect`](crate::domain::repo_redirect)) until something else takes it. No git data
/// moves, nothing gets re-encrypted — unlike
/// [`fork`](super::fork)'s `copy_contents_to` (a genuine duplication), a rename has no reason
/// to touch a single pack. `None` if `new_full_name` is already claimed by
/// a live repo; `Err` if this call lost the race to a concurrent edit of the
/// repo's own config (the name claim is rolled back in that case, unless the
/// edit was a move to that same name), the repo is soft-deleted or claimed by
/// a purge, or it doesn't fit in the new owner's storage quota or among the
/// repos their account may have (in `locale`, see [`MoveOverQuota`] and [`TooManyRepos`]). `Err` too if the repo did move but its new name
/// couldn't be confirmed, went to another repo, or its old one couldn't be
/// released ([`MoveUnsettled`]): the caller must still audit that as a move.
pub async fn rename(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current_full_name: &str,
    new_full_name: &str,
    new_owner: OwnerRef,
    new_display_name: Option<String>,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<String>> {
    match relocate(
        ctx,
        resolved,
        current_full_name,
        new_full_name,
        new_owner,
        new_display_name,
        None,
    )
    .await
    .map_err(|e| {
        let refusal = MoveOverQuota::of(&e)
            .map(|refused| refused.message(locale))
            .or_else(|| e.downcast_ref::<TooManyRepos>().map(|refused| refused.message(locale)));
        refusal.map_or(e, |refusal| Unwritten::new(refusal).into())
    })? {
        None => Ok(None),
        Some(Cas::Ok) => Ok(Some(new_full_name.to_string())),
        Some(Cas::Conflict) => Err(Unwritten::new(gitquarry_i18n::shared::cas_conflict(locale)).into()),
    }
}

/// [`rename`] bound to the config etag the caller decided the move
/// against: if the config is no longer at `etag`, nothing is claimed or
/// written and the answer is `Some(Cas::Conflict)`. `None` if
/// `new_full_name` is already claimed or reserved by a group namespace.
///
/// # Errors
///
/// The repo is soft-deleted or claimed by a purge, a [`MoveOverQuota`], a [`TooManyRepos`],
/// storage failed, or the repo moved and its names weren't settled
/// ([`MoveUnsettled`]).
pub async fn rename_over(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current_full_name: &str,
    new_full_name: &str,
    new_owner: OwnerRef,
    new_display_name: Option<String>,
    etag: &str,
) -> Result<Option<Cas>> {
    relocate(
        ctx,
        resolved,
        current_full_name,
        new_full_name,
        new_owner,
        new_display_name,
        Some(etag),
    )
    .await
}

/// A move [`rename`]/[`rename_over`] refused because the repo would take
/// its new owner past their storage quota. Only a move that changes the
/// owner is weighed: a rename under the same owner adds nothing to it.
/// `Display` is the [`gitquarry_i18n::Locale::DEFAULT`] sentence;
/// [`rename`] answers in its caller's locale instead.
#[derive(Debug)]
pub struct MoveOverQuota {
    pub repo_bytes: u64,
}

impl MoveOverQuota {
    /// The [`MoveOverQuota`] `err` carries, if it is one.
    pub fn of(err: &anyhow::Error) -> Option<&MoveOverQuota> {
        err.downcast_ref()
    }

    pub fn message(&self, locale: gitquarry_i18n::Locale) -> String {
        gitquarry_i18n::shared::repo::move_over_quota(locale, self.repo_bytes)
    }
}

impl std::fmt::Display for MoveOverQuota {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message(gitquarry_i18n::Locale::DEFAULT))
    }
}

impl std::error::Error for MoveOverQuota {}

/// A move that [`rename`]/[`rename_over`] did make, with what went wrong
/// afterwards.
#[derive(Debug)]
pub struct MoveUnsettled {
    pub new_full_name: String,
    pub trouble: NameTrouble,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NameTrouble {
    /// These names the repo had before stay taken.
    OldNotReleased(Vec<String>),
    /// The new name may not lead to the repo. The old one was kept.
    NewNotConfirmed,
    /// The new name went to another repo, and the move couldn't be undone: the
    /// config carries the new name and owner, the repo holds only the old name,
    /// and neither opens it. [`repo_name_repair`](crate::domain::repo_name_repair) puts it back.
    NewTaken,
}

const AUDITED_OLD_NAME: &str = "; old name not released: ";

const AUDITED_NEW_NAME: &str = "; new name not confirmed";

const AUDITED_TAKEN_NAME: &str = "; new name taken by another repo";

impl MoveUnsettled {
    /// The [`MoveUnsettled`] `err` carries, if the repo moved all the same.
    pub fn of(err: &anyhow::Error) -> Option<&MoveUnsettled> {
        err.downcast_ref()
    }

    /// What the move's audit entry says after the new name, which
    /// [`audited_new_name`] takes off again.
    pub fn audit_note(&self) -> String {
        match &self.trouble {
            NameTrouble::OldNotReleased(names) => format!("{AUDITED_OLD_NAME}{}", names.join(", ")),
            NameTrouble::NewNotConfirmed => AUDITED_NEW_NAME.to_string(),
            NameTrouble::NewTaken => AUDITED_TAKEN_NAME.to_string(),
        }
    }
}

impl std::fmt::Display for MoveUnsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let MoveUnsettled { new_full_name, trouble } = self;
        match trouble {
            NameTrouble::OldNotReleased(names) => write!(
                f,
                "repo moved to {new_full_name}, but its old name {} couldn't be released: it no longer opens the \
                 repo, and stays taken until 'gitquarry fsck --apply' releases it",
                names.join(", ")
            ),
            NameTrouble::NewNotConfirmed => {
                f.write_str("repo moved, but its new name couldn't be confirmed; its old name is kept, move it again")
            }
            NameTrouble::NewTaken => write!(
                f,
                "another repo took {new_full_name} meanwhile, and the move couldn't be undone: the repo opens under \
                 neither name until 'gitquarry fsck --apply' puts it back under the old one, or a bulk move gives it \
                 a free one"
            ),
        }
    }
}

/// The new name in what an audit entry of a move says, without the
/// [`MoveUnsettled::audit_note`] it may end in. `None` if that name was never
/// the repo's but another one's ([`NameTrouble::NewTaken`]).
pub fn audited_new_name(moved_to: &str) -> Option<&str> {
    if moved_to.ends_with(AUDITED_TAKEN_NAME) {
        return None;
    }
    let name = [AUDITED_OLD_NAME, AUDITED_NEW_NAME]
        .into_iter()
        .find_map(|note| moved_to.split_once(note))
        .map_or(moved_to, |(name, _note)| name);
    Some(name)
}

/// `Err(MoveOverQuota)` if moving the repo described by `config` to
/// `new_owner` would take that owner past their limit, else the room for it,
/// to hold until the move is indexed under them. Like
/// [`crate::domain::release::check_asset_quota`] the size is known up front,
/// so it is weighed against the room left rather than the push gate's
/// "already over".
async fn hold_move_room<'a>(
    ctx: &'a AppContext,
    resolved: &ResolvedRepo,
    config: &RepoConfig,
    new_owner: &OwnerRef,
) -> Result<Option<HeldRoom<'a>>> {
    if config.owner.as_ref() == Some(new_owner) {
        return Ok(None);
    }
    let backend = ctx.backend();
    let incoming = storage::settings::repo_bytes(backend.as_ref(), &ctx.cipher, &resolved.uid, config);
    owner_quota::hold_room(ctx, new_owner, incoming)
        .await
        .map_err(|e| match e.downcast_ref::<OverQuota>() {
            // Whoever moves the repo may not be let see the owner's usage.
            Some(refused) => MoveOverQuota {
                repo_bytes: refused.incoming,
            }
            .into(),
            None => e,
        })
}

/// Gives the repo to `new_owner` where it is, by a CAS on the `etag` its config,
/// `current`, was read at. Authorizes nothing, like [`rename`].
///
/// # Errors
///
/// [`MoveOverQuota`], a repo that is deleted or being purged, or a failed write.
pub async fn give_over(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current: RepoConfig,
    etag: Option<&str>,
    new_owner: OwnerRef,
) -> Result<Cas> {
    if current.deleted_at.is_some() || current.purge_started_at.is_some() {
        bail!("repo is deleted and can't be given to anyone; restore it first");
    }
    let _room = hold_move_room(ctx, resolved, &current, &new_owner).await?;
    let patch = ConfPatch {
        description: current.description.clone(),
        owner: Some(new_owner),
        visibility: current.visibility,
        archived: current.archived,
        is_template: current.is_template,
    };
    Ok(set_conf_over(ctx, resolved, current, etag, patch).await?.0)
}

/// Undoes a move whose new name, `taken`, went to another repo between its
/// claim and the config write: `restore` puts back the identity the config had
/// before. Does nothing if the config has moved on from `taken` since, which is
/// also how a write that failed after landing is told on the next attempt.
///
/// # Errors
///
/// The config couldn't be read or written, or kept changing: the repo may still
/// call itself `taken`, but its old name must still lead to it.
pub(super) async fn move_back(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    taken: &str,
    restore: impl Fn(&mut RepoConfig),
) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    let mut failure = None;
    for attempt in 1..=MAX_ATTEMPTS {
        let (mut config, etag) = storage::settings::get_repo_config(backend, uid.as_str(), cipher).await?;
        if config.full_name != taken {
            return Ok(());
        }
        restore(&mut config);
        match storage::settings::put_repo_config(backend, uid.as_str(), &config, etag.as_deref(), cipher).await {
            Ok(Cas::Ok) => return Ok(()),
            Ok(Cas::Conflict) => failure = None,
            Err(e) => failure = Some(e),
        }
        storage::cas_retry_backoff(attempt).await;
    }
    Err(failure.unwrap_or_else(|| {
        anyhow::anyhow!("{taken} belongs to another repo, and the config of {uid} kept changing while giving it up")
    }))
}

/// Whether the identity in `written`, whose write reported an error, is the one
/// the bucket holds. `false` when that can't be read either.
async fn landed_all_the_same(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, written: &RepoConfig) -> bool {
    match storage::settings::repo_config_uncached(backend, cipher, uid).await {
        Ok(stored) => {
            stored.full_name == written.full_name
                && stored.owner == written.owner
                && stored.display_name == written.display_name
        }
        Err(e) => {
            tracing::warn!(target: "gitquarry::repo", repo = %uid, error = %without_contents(&e),
                "couldn't tell whether a move whose write failed landed");
            false
        }
    }
}

/// `expected_etag: None` takes whatever config is current at the read.
async fn relocate(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current_full_name: &str,
    new_full_name: &str,
    new_owner: OwnerRef,
    new_display_name: Option<String>,
    expected_etag: Option<&str>,
) -> Result<Option<Cas>> {
    // Checked before the claim so a stale plan never claims a name it then
    // has to release.
    let (current_config, etag) = resolved.remote.get_repo_config().await?;
    if expected_etag.is_some_and(|expected| etag.as_deref() != Some(expected)) {
        return Ok(Some(Cas::Conflict));
    }
    // By the name in the config, which the write below is bound to, and not by
    // the caller's, which an earlier move may have replaced.
    let changes_account = repo_quota::account_of(&current_config.full_name) != repo_quota::account_of(new_full_name);
    let moved = Box::pin(relocate_counted(
        ctx,
        resolved,
        current_full_name,
        new_full_name,
        new_owner,
        new_display_name,
        (current_config, etag),
    ));
    if changes_account {
        repo_quota::within(ctx, new_full_name, moved).await
    } else {
        moved.await
    }
}

/// [`relocate`] over the config read at that etag, once the repo counts for the
/// account it moves to.
async fn relocate_counted(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current_full_name: &str,
    new_full_name: &str,
    new_owner: OwnerRef,
    new_display_name: Option<String>,
    (current_config, etag): (RepoConfig, Option<String>),
) -> Result<Option<Cas>> {
    // A purge wipes by uid, so a move between its claim and the end of the
    // wipe would leave the new name claimed by an emptied repo, and a
    // soft-deleted repo is only waiting for that purge. The CAS on `etag` below
    // keeps a delete landing after this read from slipping through.
    if current_config.purge_started_at.is_some() {
        bail!("repo is being purged and can't be moved; run the purge again to finish it");
    }
    if current_config.deleted_at.is_some() {
        bail!("repo is deleted and can't be moved; restore it first");
    }
    // Same rule `AppContext::create_repo` applies to a fresh repo: a repo
    // path and a group path share one URL space, so a rename can't move a
    // repo onto a name a group namespace already holds.
    if crate::auth::access::namespace_reserved(ctx.backend().as_ref(), &ctx.cipher, new_full_name).await? {
        return Ok(None);
    }
    let _room = hold_move_room(ctx, resolved, &current_config, &new_owner).await?;
    let Some(_held) = ctx.names_in_creation.hold(new_full_name) else {
        return Ok(None);
    };
    let claimed = storage::settings::claim_repo_name_self_healing(
        ctx.backend().as_ref(),
        &ctx.cipher,
        new_full_name,
        &resolved.uid,
        |existing_uid| {
            let remote = ctx.remote_for_uid(existing_uid);
            async move { remote.store().exists().await }
        },
    )
    .await?;
    if !claimed {
        return Ok(None);
    }
    // A group made since the check above holds the same path.
    if crate::auth::access::namespace_reserved_since(ctx.backend().as_ref(), new_full_name).await? {
        storage::settings::release_unused_repo_name(ctx.backend().as_ref(), &ctx.cipher, new_full_name, &resolved.uid)
            .await?;
        return Ok(None);
    }

    let new_config = RepoConfig {
        full_name: new_full_name.to_string(),
        owner: Some(new_owner),
        display_name: new_display_name,
        ..current_config
    };
    let backend = ctx.backend();
    let stored = storage::settings::put_repo_config(
        backend.as_ref(),
        resolved.uid.as_str(),
        &new_config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
    let landed = match &stored {
        Ok(cas) => *cas == Cas::Ok,
        // Finished like any other move then, because the caller audits what
        // this returns and an error would leave no trace of it.
        Err(_) => landed_all_the_same(backend.as_ref(), &ctx.cipher, &resolved.uid, &new_config).await,
    };
    if !landed {
        // Either may still be of a move that landed, a conflict for being the
        // same one submitted twice: only the config tells whose the name is.
        storage::settings::try_release_unused_repo_name(backend.as_ref(), &ctx.cipher, new_full_name, &resolved.uid)
            .await;
        return stored.map(Some);
    }
    let confirmed =
        storage::settings::confirm_repo_name(backend.as_ref(), &ctx.cipher, new_full_name, &resolved.uid).await;
    let confirmed = if matches!(confirmed, Ok(false)) {
        let undone = move_back(backend.as_ref(), &ctx.cipher, &resolved.uid, new_full_name, |config| {
            config.full_name.clone_from(&current_config.full_name);
            config.owner.clone_from(&current_config.owner);
            config.display_name.clone_from(&current_config.display_name);
        })
        .await;
        match undone {
            Ok(()) => return Ok(None),
            Err(e) => Err((e, NameTrouble::NewTaken)),
        }
    } else {
        confirmed.map_err(|e| (e, NameTrouble::NewNotConfirmed))
    };
    if let Some(old_owner) = &current_config.owner {
        storage::settings::remove_owner_index(ctx.backend().as_ref(), &ctx.cipher, old_owner, &resolved.uid).await;
    }
    if let Some(owner) = &new_config.owner {
        storage::settings::add_owner_index(ctx.backend().as_ref(), &ctx.cipher, owner, &resolved.uid).await;
    }
    // Before the old name goes: without the new one, it may be the only name
    // that still leads to the repo.
    if let Err((e, trouble)) = confirmed {
        return Err(e.context(MoveUnsettled {
            new_full_name: new_full_name.to_string(),
            trouble,
        }));
    }
    // Whichever repo left the new name before no longer answers to it, this
    // one included if it is moving back.
    storage::settings::try_drop_repo_redirect(backend.as_ref(), new_full_name).await;
    // The name the caller knew isn't always the one this move replaced: another
    // move may have landed since their page loaded, and a move submitted again
    // still has the first one's old name to release.
    let replaced =
        Some(current_config.full_name.as_str()).filter(|name| !name.is_empty() && *name != current_full_name);
    let mut kept = Vec::new();
    let mut failure = None;
    for former in std::iter::once(current_full_name).chain(replaced) {
        let outcome = storage::settings::retire_repo_name(backend.as_ref(), &ctx.cipher, former, &resolved.uid).await;
        if let Err(e) = outcome {
            kept.push(former.to_string());
            failure.get_or_insert(e);
        }
    }
    if let Some(e) = failure {
        return Err(e.context(MoveUnsettled {
            new_full_name: new_full_name.to_string(),
            trouble: NameTrouble::OldNotReleased(kept),
        }));
    }
    Ok(Some(Cas::Ok))
}
