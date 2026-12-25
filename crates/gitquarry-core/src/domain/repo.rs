//! Every mutation a [`crate::storage::entities::RepoConfig`] or a repo's
//! own identity (name claim, manifest, physical storage) goes through —
//! the single place `create`/`rename`/`delete`/`fork`/permission-grant
//! logic lives, so `webui::repo_new`/`webui::fork`/`webui::repo_settings`/
//! `auth::web::favorites`/`git::ssh` all call the same code instead of each
//! re-implementing the same multi-step orchestration (which is exactly how
//! `git::ssh`'s implicit-create-on-push ended up skipping `RepoConfig`
//! entirely — see [`create`]'s doc comment).
//!
//! Transport-agnostic on purpose: no `gitquarry_webui::webui::AppError`, no CSRF/
//! session/actor concerns, no audit logging — those stay in whichever
//! caller has an HTTP request or an authenticated actor in hand. Errors are
//! plain `anyhow::Error` with the same user-facing Spanish messages the web
//! handlers already showed; callers that need a specific HTTP status map
//! them the same way `gitquarry_webui::webui::AppError::bad_request` already does.
//! Where there's one well-defined "expected" failure (name already taken,
//! nothing to resolve), the shape is `Result<Option<T>>` — same convention
//! [`crate::app::AppContext::resolve_repo`]/`create_repo` already use, not
//! a new one invented here.

use super::new_repo;
use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::auth::entities::{Permission, User};
use crate::crypto::Cipher;
use crate::owner_quota::{self, HeldRoom, OverQuota};
use crate::storage::entities::{Label, OwnerRef, RepoConfig, Visibility};
use crate::storage::remote::{Manifest, PACK_CATALOG_SUFFIX, PublishedReleases, Remote, RepoStore};
use crate::storage::uid::Uid;
use crate::storage::{self, Backend, Cas};
use crate::validate;
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// How long a soft-deleted repo (`RepoConfig::deleted_at` set) survives
/// before `mirror::deleted_repo_sweep` calls [`purge`] on it. Fixed rather
/// than configurable — same "not worth a knob" call as the KDF params in
/// `gitquarry.toml`'s encryption section.
pub const DELETE_GRACE_SECS: u64 = 30 * 24 * 60 * 60;

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Seconds left in the grace window for a repo whose `deleted_at` is
/// `deleted_at` — `0` once expired (the sweep hasn't necessarily run yet,
/// but nothing should present this as "still recoverable").
pub fn grace_seconds_remaining(deleted_at: u64) -> u64 {
    DELETE_GRACE_SECS.saturating_sub(now_secs().saturating_sub(deleted_at))
}

/// Resolves a namespace string (a form field naming a username or group) to
/// the [`OwnerRef`] it names — user tried first, then group, matching
/// [`access::reserve_namespace`]'s "never both" invariant. `None` if
/// neither exists. The existence-only lookup behind `/_new`'s namespace
/// field — not behind a fork or a move to another namespace, which are
/// authorization-gated: see [`fork_owner`] and [`transfer_target`].
pub async fn resolve_owner_ref(ctx: &AppContext, namespace: &str) -> Result<Option<OwnerRef>> {
    owner_called(ctx.backend().as_ref(), &ctx.cipher, namespace).await
}

/// [`resolve_owner_ref`] for a caller with a bucket and no [`AppContext`].
pub(super) async fn owner_called(backend: &dyn Backend, cipher: &Cipher, namespace: &str) -> Result<Option<OwnerRef>> {
    if let Some(user) = access::get_user(backend, cipher, namespace).await?.0 {
        return Ok(Some(OwnerRef::User(user.uid)));
    }
    if let Some(group) = access::get_group(backend, cipher, namespace).await?.0 {
        return Ok(Some(OwnerRef::Group(group.uid)));
    }
    Ok(None)
}

/// The owner a repo at `full_name` gets from its own namespace segment (the
/// whole name for a repo with none), as [`resolve_owner_ref`] resolves it.
/// A repo's `owner` always follows its namespace; moving it is how it
/// changes hands.
///
/// # Errors
///
/// Storage failures reading the user or group.
pub async fn namespace_owner(ctx: &AppContext, full_name: &str) -> Result<Option<OwnerRef>> {
    let namespace = full_name.rsplit_once('/').map_or(full_name, |(ns, _)| ns);
    resolve_owner_ref(ctx, namespace).await
}

/// The owner a fork by `me` into `namespace` gets: `me` for their own
/// username, or a group `me` may manage. `None` for anything else, a
/// namespace that doesn't exist included, so a fork can't land in someone
/// else's namespace and the answer doesn't tell which groups exist.
///
/// # Errors
///
/// Storage failures reading the group or its ancestors.
pub async fn fork_owner(ctx: &AppContext, me: &User, namespace: &str) -> Result<Option<OwnerRef>> {
    if namespace == me.username {
        return Ok(Some(OwnerRef::User(me.uid.clone())));
    }
    let backend = ctx.backend();
    if !access::can_manage_group_for(backend.as_ref(), &ctx.cipher, &me.username, namespace).await? {
        return Ok(None);
    }
    let group = access::get_group(backend.as_ref(), &ctx.cipher, namespace).await?.0;
    Ok(group.map(|g| OwnerRef::Group(g.uid)))
}

/// The owner a repo moved by `me` into `namespace` gets: the same answer as
/// [`fork_owner`], plus any existing namespace for a global admin. A move
/// into another person's personal namespace is refused even when it exists,
/// because there is no acceptance step on their side; `None` covers that, a
/// group `me` doesn't manage and a namespace that doesn't exist alike, so a
/// refusal doesn't tell which of them it was.
///
/// Only the destination is decided here: the caller must already have
/// checked that `me` may manage the repo's members
/// (`access::can_manage_repo_members`). The operator CLI moves without an
/// actor and so never calls this.
///
/// # Errors
///
/// Storage failures reading the user, the group or its ancestors.
pub async fn transfer_target(ctx: &AppContext, me: &User, namespace: &str) -> Result<Option<OwnerRef>> {
    if me.is_admin {
        return resolve_owner_ref(ctx, namespace).await;
    }
    fork_owner(ctx, me, namespace).await
}

/// Whether `me` may take a repo out of `namespace`, the source side of a
/// move to another namespace: a global admin, `me` for their own username,
/// or a manager of the group `namespace` names (an `Owner` of an ancestor
/// group counts). A repo-level `Owner` grant alone is not enough, because
/// the move hands the repo to a new owner and the namespace's owner loses
/// it; a rename inside the same namespace keeps the owner and doesn't need
/// this. Meant to be checked before [`transfer_target`], so a refusal here
/// says nothing about the destination.
///
/// For a repo with no namespace segment, pass its whole name, as
/// [`namespace_owner`] does.
///
/// # Errors
///
/// Storage failures reading the user, the group or its ancestors.
pub async fn can_move_out_of(ctx: &AppContext, me: &User, namespace: &str) -> Result<bool> {
    if me.is_admin || namespace == me.username {
        return Ok(true);
    }
    access::can_manage_group_for(ctx.backend().as_ref(), &ctx.cipher, &me.username, namespace).await
}

/// The display name and full name of a new repo typed as `name` under
/// `namespace`: `name` checked by `validate::validate_repo_display_name`,
/// slugged by [`slugify_repo_name`], and the result checked by
/// `validate::sanitize_path`. Pure: nothing is looked up or claimed.
///
/// # Errors
///
/// A user-facing message for a name any of those refuse.
pub fn new_repo_name(namespace: &str, name: &str, locale: gitquarry_i18n::Locale) -> Result<(String, String)> {
    let display = validate::validate_repo_display_name(name)?;
    let Some(slug) = slugify_repo_name(&display) else {
        bail!("{}", gitquarry_i18n::shared::repo::repo_name_needs_alnum(locale));
    };
    let full_name = validate::sanitize_path(&format!("{namespace}/{slug}"))?;
    Ok((display, full_name))
}

/// Creates a brand-new repo: mints a uid, claims `full_name` in the
/// repo-name index, writes the initial `RepoConfig`, then an empty
/// manifest. `None` if `full_name` is already claimed by a live repo, or
/// another create took it over before this one finished.
///
/// **The single place a repo is ever created** — used by `/_new` (full
/// `description`/`visibility` from the form) and by `git::ssh`'s
/// implicit-create-on-first-push (`description: None`,
/// `visibility: Visibility::default()`, `owner` resolved from the repo's
/// own namespace segment via [`resolve_owner_ref`] — `None` only for the
/// unusual case of a bare repo name with no namespace at all). Before this
/// existed, ssh's implicit path called `AppContext::create_repo` directly
/// and never wrote a `RepoConfig` at all — a repo pushed into existence had
/// no `.conf/config.json`, so `full_name` came back empty from
/// `get_repo_config`'s default-on-404, and the repo showed up as a blank
/// row on `/` and `/_profile/<user>` (both list by `RepoConfig::full_name`
/// now). Routing every creation path through here closes that structurally
/// — there is no second place left to forget the config write.
///
/// # Errors
///
/// A write failed, the config's included: without it a private repo would be
/// a public one with no owner. Nothing of the repo is left then, and its name
/// is free.
pub async fn create(
    ctx: &AppContext,
    full_name: &str,
    display_name: Option<String>,
    owner: Option<OwnerRef>,
    description: Option<String>,
    visibility: Visibility,
) -> Result<Option<ResolvedRepo>> {
    let Some(_held) = ctx.names_in_creation.hold(full_name) else {
        return Ok(None);
    };
    let Some(resolved) = ctx.create_repo(full_name).await? else {
        return Ok(None);
    };
    let config = RepoConfig {
        uid: resolved.uid.clone(),
        full_name: full_name.to_string(),
        display_name,
        description,
        owner,
        visibility,
        created_at: Some(now_secs()),
        ..Default::default()
    };
    let stored = new_repo::store(
        ctx,
        &resolved,
        &config,
        &Manifest::default(),
        gitquarry_i18n::Locale::DEFAULT,
        std::future::ready(Ok(())),
    )
    .await?;
    Ok(stored.then_some(resolved))
}

/// Relocates the repo — since physical storage is keyed by `resolved.uid`,
/// not by its display name, this is a pure metadata update: claim
/// `new_full_name` in the repo-name index for the *same* uid, rewrite
/// `full_name`/`owner` on the *same* `RepoConfig` object, release the old
/// name claim, which from then on redirects to the repo
/// ([`super::repo_redirect`]) until something else takes it. No git data
/// moves, nothing gets re-encrypted — unlike
/// [`fork`]'s `copy_contents_to` (a genuine duplication), a rename has no reason
/// to touch a single pack. `None` if `new_full_name` is already claimed by
/// a live repo; `Err` if this call lost the race to a concurrent edit of the
/// repo's own config (the name claim is rolled back in that case, unless the
/// edit was a move to that same name), the repo is soft-deleted or claimed by
/// a purge, or it doesn't fit in the new owner's storage quota (in `locale`,
/// see [`MoveOverQuota`]). `Err` too if the repo did move but its new name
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
    .map_err(|e| match MoveOverQuota::of(&e) {
        Some(refused) => anyhow::anyhow!(refused.message(locale)),
        None => e,
    })? {
        None => Ok(None),
        Some(Cas::Ok) => Ok(Some(new_full_name.to_string())),
        Some(Cas::Conflict) => bail!("{}", gitquarry_i18n::shared::cas_conflict(locale)),
    }
}

/// [`rename`] bound to the config etag the caller decided the move
/// against: if the config is no longer at `etag`, nothing is claimed or
/// written and the answer is `Some(Cas::Conflict)`. `None` if
/// `new_full_name` is already claimed or reserved by a group namespace.
///
/// # Errors
///
/// The repo is soft-deleted or claimed by a purge, a [`MoveOverQuota`],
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
    /// and neither opens it. [`super::repo_name_repair`] puts it back.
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

/// Holds room in `owner`'s quota for a copy of the repo whose config is
/// `config`, to keep until the copy is stored. Only what the copy gets is
/// weighed: git, LFS and the assets of `releases`, not the source's drafts and
/// trash, which count for the source's owner alone.
///
/// # Errors
///
/// [`OverQuota`], or a read failed.
pub(crate) async fn hold_copy_room<'a>(
    ctx: &'a AppContext,
    config: &RepoConfig,
    releases: &PublishedReleases,
    owner: &OwnerRef,
) -> Result<Option<HeldRoom<'a>>> {
    let incoming = config
        .pack_bytes
        .saturating_add(config.lfs_bytes)
        .saturating_add(releases.bytes);
    owner_quota::hold_room(ctx, owner, std::future::ready(Ok(incoming))).await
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
async fn move_back(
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
            tracing::warn!(target: "gitquarry::repo", repo = %uid, error = %format!("{e:#}"),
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

/// Soft-delete: stamps `deleted_at` and hides the repo from
/// `.conf/index/repo-visible` and `.conf/index/repo-deleted` gains an entry
/// (so `mirror::deleted_repo_sweep` can find it without scanning every repo
/// in the bucket). Everything else — name claim, owner index, permission
/// grants, the git data itself — stays untouched, so [`restore`] is a plain
/// undo and git ssh/http (which both reject any repo with `deleted_at` set,
/// see `git::ssh`/`git::http`) has nothing left to re-derive. The actual
/// irreversible wipe is [`purge`], run only after `DELETE_GRACE_SECS` has
/// elapsed.
pub async fn delete(ctx: &AppContext, resolved: &ResolvedRepo, _full_name: &str) -> Result<()> {
    retry_deleted_at(ctx, resolved, Deletion::Delete).await
}

/// Undoes [`delete`] within the grace window: clears `deleted_at`, drops
/// the repo from `.conf/index/repo-deleted`, and restores
/// `.conf/index/repo-visible` to whatever `visibility` already says (same
/// rule [`create`]/[`fork`] use, not unconditionally visible again).
pub async fn restore(ctx: &AppContext, resolved: &ResolvedRepo) -> Result<()> {
    retry_deleted_at(ctx, resolved, Deletion::Restore).await
}

/// [`delete`] over a config the caller already read at `etag`: a write
/// since that read CAS-fails and leaves every index untouched.
///
/// # Errors
///
/// The repo is already deleted, or the write itself failed.
pub async fn delete_over(ctx: &AppContext, resolved: &ResolvedRepo, current: RepoConfig, etag: &str) -> Result<Cas> {
    set_deleted_at_over(ctx, resolved, current, Some(etag), Deletion::Delete).await
}

/// [`restore`] over a config the caller already read at `etag`, with the
/// same CAS contract as [`delete_over`].
///
/// # Errors
///
/// The repo isn't deleted, or the write itself failed.
pub async fn restore_over(ctx: &AppContext, resolved: &ResolvedRepo, current: RepoConfig, etag: &str) -> Result<Cas> {
    set_deleted_at_over(ctx, resolved, current, Some(etag), Deletion::Restore).await
}

#[derive(Clone, Copy)]
enum Deletion {
    Delete,
    Restore,
}

/// Flips `deleted_at` with a fresh read per attempt. `Err` if the repo is
/// already in the requested state or every attempt lost its CAS race.
async fn retry_deleted_at(ctx: &AppContext, resolved: &ResolvedRepo, deletion: Deletion) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        // A `Conflict` drops the cached copy, so this re-read sees the
        // writer that beat us rather than the same stale etag again.
        let (current, etag) = resolved.remote.get_repo_config().await?;
        match set_deleted_at_over(ctx, resolved, current, etag.as_deref(), deletion).await? {
            Cas::Ok => return Ok(()),
            Cas::Conflict => storage::cas_retry_backoff(attempt).await,
        }
    }
    bail!("repo config kept changing concurrently; deletion state left unchanged")
}

/// The indexes move only after the config write landed, since an index
/// updated for a write that never happened leaves the repo hidden but not
/// deleted (or out of the sweep's index while `deleted_at` stays set). The
/// exception is the sweep's entry of a repo being deleted: without it nothing
/// purges the repo, and the sweep drops one that turns out to be of a live
/// repo. It is written again afterwards in case the sweep did so in between.
async fn set_deleted_at_over(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current: RepoConfig,
    etag: Option<&str>,
    deletion: Deletion,
) -> Result<Cas> {
    match (deletion, current.deleted_at.is_some()) {
        (Deletion::Delete, true) => bail!("repo already deleted"),
        (Deletion::Restore, false) => bail!("repo isn't deleted"),
        (Deletion::Restore, true) if current.purge_started_at.is_some() => {
            bail!("repo is being purged and can't be restored; run the purge again to finish it")
        }
        _ => {}
    }
    let config = RepoConfig {
        deleted_at: matches!(deletion, Deletion::Delete).then(now_secs),
        ..current
    };
    let backend = ctx.backend();
    if matches!(deletion, Deletion::Delete) {
        storage::settings::index_deleted(backend.as_ref(), &ctx.cipher, &resolved.uid)
            .await
            .context("repo not deleted: couldn't list it for the purge that follows its grace window")?;
    }
    let cas =
        storage::settings::put_repo_config(backend.as_ref(), resolved.uid.as_str(), &config, etag, &ctx.cipher).await?;
    if cas == Cas::Ok {
        match deletion {
            Deletion::Delete => {
                storage::settings::set_visible_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
                storage::settings::set_deleted_index(backend.as_ref(), &ctx.cipher, &resolved.uid, true).await;
            }
            Deletion::Restore => {
                storage::settings::set_deleted_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
                storage::settings::set_visible_index(
                    backend.as_ref(),
                    &ctx.cipher,
                    &resolved.uid,
                    config.visibility.is_listed(),
                )
                .await;
            }
        }
    }
    Ok(cas)
}

/// Irreversible: wipes every object under the repo's uid prefix and
/// releases its name claim, unless another repo took it meanwhile, so a
/// future `create` under the same name doesn't pay a degraded
/// conflict-then-reclaim round trip. Normally only
/// reached once a soft-[`delete`]'s grace window has actually elapsed
/// (`mirror::deleted_repo_sweep`) — or, skipping that wait, an instance
/// admin's "force purge now" (`webui::repo_settings`'s `purge_repo` action,
/// gated on `User::is_admin` since it throws away the recovery window
/// [`delete`] exists to provide). Wipes whatever the config says when it is
/// read here; a caller that checked the repo first (its grace, a reviewed
/// plan) wants [`purge_over`] instead.
///
/// # Errors
///
/// The repo isn't currently soft-deleted — this is never a way to skip
/// [`delete`] itself — the config kept changing under every attempt, or the
/// wipe failed.
pub async fn purge(ctx: &AppContext, resolved: &ResolvedRepo, full_name: &str) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        let (current, etag) = resolved.remote.get_repo_config().await?;
        let Some(etag) = etag else {
            bail!("repo isn't deleted");
        };
        match purge_at(ctx, resolved, full_name, current, &etag).await? {
            Cas::Ok => return Ok(()),
            Cas::Conflict => storage::cas_retry_backoff(attempt).await,
        }
    }
    bail!("repo config kept changing concurrently; nothing was purged")
}

/// [`purge`] only if the config is still the one the caller read at `etag`
/// (to check its grace, or to show it in a reviewed plan). `Conflict` means
/// it changed since — restored, deleted again, written in any way — and
/// nothing was deleted. Before the first object goes, the config is
/// claimed by CAS at `etag` (`RepoConfig::purge_started_at`), and
/// [`restore`] refuses a claimed repo: a restore racing the wipe either
/// lands first and turns this into `Conflict`, or fails.
///
/// # Errors
///
/// The repo isn't soft-deleted, or the wipe failed (some objects may be
/// gone; the claim stays, so the repo can only be purged again).
pub async fn purge_over(ctx: &AppContext, resolved: &ResolvedRepo, full_name: &str, etag: &str) -> Result<Cas> {
    let found = resolved.remote.find_repo_config().await?;
    let Some((current, _etag)) = found.filter(|(_, current_etag)| current_etag == etag) else {
        return Ok(Cas::Conflict);
    };
    purge_at(ctx, resolved, full_name, current, etag).await
}

async fn purge_at(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    full_name: &str,
    current: RepoConfig,
    etag: &str,
) -> Result<Cas> {
    if current.deleted_at.is_none() {
        bail!("repo isn't deleted");
    }
    let claimed = RepoConfig {
        purge_started_at: current.purge_started_at.or_else(|| Some(now_secs())),
        ..current
    };
    let backend = ctx.backend();
    if storage::settings::put_repo_config(
        backend.as_ref(),
        resolved.uid.as_str(),
        &claimed,
        Some(etag),
        &ctx.cipher,
    )
    .await?
        == Cas::Conflict
    {
        return Ok(Cas::Conflict);
    }
    // While the name can still only be this repo's: later on, the redirect may
    // be one that whoever takes the name next has left.
    match storage::settings::repo_name_claim(backend.as_ref(), &ctx.cipher, full_name).await {
        Ok(holder) if holder.as_ref() == Some(&resolved.uid) => {
            storage::settings::try_drop_repo_redirect(backend.as_ref(), full_name).await;
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(target: "gitquarry::repo", repo = %resolved.uid, error = %format!("{e:#}"),
            "couldn't tell whether a repo being purged holds its name, so a redirect from it may be left"),
    }
    resolved.remote.delete_all().await?;
    // A create may take the name from the moment the manifest is gone, and the
    // claim is then its own. A leftover claim leads to no repo, so the next
    // create of that name takes it over.
    if let Err(e) = storage::settings::release_repo_name(backend.as_ref(), &ctx.cipher, full_name, &resolved.uid).await
    {
        tracing::warn!(target: "gitquarry::repo", repo = %resolved.uid, error = %format!("{e:#}"),
            "couldn't free a purged repo's name");
    }
    if let Some(owner) = &claimed.owner {
        storage::settings::remove_owner_index(backend.as_ref(), &ctx.cipher, owner, &resolved.uid).await;
    }
    storage::settings::set_visible_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
    storage::settings::set_deleted_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
    // `delete_all` above took the repo's own `mirrors/` objects with it, but
    // this index lives outside the repo prefix: left behind, it makes the
    // external-mirror sweep resolve and list a uid that no longer exists,
    // once per tick, forever — one leaked entry per purged repo.
    let _ = storage::settings::set_mirrors_enabled_index(backend.as_ref(), &ctx.cipher, &resolved.uid, false).await;
    // The data is gone by now, so a failure here can't be reported as a
    // failed purge: the caller would audit a wipe that happened as one that
    // didn't. A leftover grant entry names a uid nothing resolves.
    if let Err(e) = access::clear_repo_permission_index(backend.as_ref(), &ctx.cipher, &resolved.uid).await {
        tracing::warn!(target: "gitquarry::repo", repo = %resolved.uid, error = %format!("{e:#}"),
            "couldn't clear a purged repo's permission index");
    }
    if let Err(e) = storage::settings::drop_repo_redirects_to(backend.as_ref(), &ctx.cipher, &resolved.uid).await {
        tracing::warn!(target: "gitquarry::repo", repo = %resolved.uid, error = %format!("{e:#}"),
            "couldn't remove every redirect to a purged repo");
    }
    // Outside the repo prefix too, like the mirrors index above.
    if let Err(e) = crate::webhooks::delivery::unmark_repo(ctx, &resolved.uid).await {
        tracing::warn!(target: "gitquarry::webhooks", repo = %resolved.uid, error = %format!("{e:#}"),
            "couldn't remove a purged repo from the webhook queue index");
    }
    Ok(Cas::Ok)
}

/// What a repo duplication ([`fork`]/[`create_from_template`], both built on
/// `Remote::copy_contents_to`) takes from its source: the git data, the LFS
/// objects its pointers name and the search index derived from it. Releases go
/// one by one ([`Remote::published_releases`]), because `releases/` also holds
/// what only the source's developers and managers may see.
///
/// A list of what is taken, not of what is left out, because what is left out
/// belongs to the source and its people, and a store added later must not
/// reach whoever may fork until someone decides that it should:
///
/// - `mirrors/`, `publish-mirrors/` and `webhooks/` hold *usable* secrets (a
///   forge credential, a signing key). A copy would let its owner push to the
///   source owner's forge, or repoint `remote_url` at a host of their own and
///   be sent the credential, since a blank token field keeps the stored one.
/// - `issues/`, `issue-index/`, `board/`, `milestones/` (the tracker's) and
///   `merges/` are the source's conversations. s3db also keeps an archived
///   copy of every deleted comment under them, which the source's own pages no
///   longer show.
/// - `release-trash/` lists the releases its people took down.
/// - `lfs-locks/`, `lfs-lock-paths/`, `publish/`, `publish-log/`,
///   `webhook-deliveries/` and `webhook-queue/` are state of something the copy
///   doesn't have.
pub(super) const INHERITED_BY_A_COPY: [&str; 4] = ["objects/pack/", PACK_CATALOG_SUFFIX, "lfs/", "search-index/"];

/// The rest of [`fork`]/[`create_from_template`] once `new_config` is decided:
/// `false` if another create took the destination's name over meanwhile.
async fn store_copy(
    ctx: &AppContext,
    source: &ResolvedRepo,
    source_manifest: &Manifest,
    releases: PublishedReleases,
    dest: &ResolvedRepo,
    new_config: &RepoConfig,
    locale: gitquarry_i18n::Locale,
) -> Result<bool> {
    let copy = async {
        source
            .remote
            .copy_contents_to(&dest.remote, |suffix| {
                INHERITED_BY_A_COPY.iter().any(|prefix| suffix.starts_with(prefix)) || releases.lists_asset(suffix)
            })
            .await?;
        dest.remote.put_copied_releases(releases).await
    };
    new_repo::store(ctx, dest, new_config, source_manifest, locale, copy).await
}

/// The manifest a copy of `source` gets, read before its objects are listed
/// (see `Remote::copy_contents_to`).
async fn manifest_to_copy(source: &ResolvedRepo, locale: gitquarry_i18n::Locale) -> Result<Manifest> {
    if !source.remote.exists().await? {
        bail!("{}", gitquarry_i18n::shared::repo::copy_seems_to_have_failed(locale));
    }
    source.remote.store().get_manifest_uncached().await
}

/// Duplicates `source` into a brand-new repo under `dest_owner`, uid and
/// all — `copy_contents_to` (a genuine duplication, unlike [`rename`]'s
/// metadata-only move) plus a fresh `RepoConfig` (`forked_from` set to the
/// source's uid, counters reset, `archived`/protections *not* inherited —
/// a fork of an archived repo isn't itself read-only, and branch/tag
/// protection is the new owner's own call to make). Bumps the source's own
/// `fork_count`. `None` if `dest_full_name` is already claimed by a live
/// repo or one being created, or another create took it over during the copy. Same-bucket only —
/// federation layer 2's cross-instance equivalent is
/// [`crate::domain::remote_fork::seed_from_remote`], kept in its own
/// module rather than here since it seeds from a peer-synced mirror instead
/// of this bucket's own `Remote::copy_contents_to`. The copy takes one of
/// `acting_username`'s [`crate::copy_slots`], waiting for it if it must.
///
/// # Errors
///
/// [`crate::copy_slots::TooManyCopies`], [`OverQuota`], or the source can't be
/// read or a write failed; nothing of the fork is left then, and its name is
/// free.
pub async fn fork(
    ctx: &AppContext,
    source: &ResolvedRepo,
    dest_full_name: &str,
    dest_display_name: Option<String>,
    dest_owner: OwnerRef,
    acting_username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<ResolvedRepo>> {
    let Some(_held) = ctx.names_in_creation.hold(dest_full_name) else {
        return Ok(None);
    };
    // Before the source is read: what a wait for the slot leaves stale could be
    // its visibility.
    let _slot = ctx.copy_slots.take(acting_username).await?;
    let (source_config, _etag) = source.remote.get_repo_config().await?;
    let releases = source.remote.published_releases().await?;
    let _room = hold_copy_room(ctx, &source_config, &releases, &dest_owner).await?;
    let manifest = manifest_to_copy(source, locale).await?;
    let Some(dest) = ctx.create_repo(dest_full_name).await? else {
        return Ok(None);
    };

    let new_config = RepoConfig {
        uid: dest.uid.clone(),
        full_name: dest_full_name.to_string(),
        display_name: dest_display_name,
        description: source_config.description.clone(),
        owner: Some(dest_owner),
        visibility: source_config.visibility,
        archived: false,
        deleted_at: None,
        purge_started_at: None,
        created_at: Some(now_secs()),
        updated_at: None,
        // A byte-for-byte copy landing right now is itself a content change
        // for the new repo, same as a push or a mirror sync would be.
        last_push: Some(now_secs()),
        last_push_commits: None,
        last_push_branch: None,
        // A real byte-for-byte copy (`copy_contents_to`), unlike
        // `domain::remote_fork`'s peer-sync case — the new owner's quota
        // accounting should reflect what they actually just received, not
        // start at zero and undercount until the next push.
        pack_bytes: source_config.pack_bytes,
        lfs_bytes: source_config.lfs_bytes,
        required_reviewers: Default::default(),
        close_issues_on: Default::default(),
        is_template: false,
        protected_branches: Default::default(),
        protected_tags: Default::default(),
        require_signed_commits: Default::default(),
        lfs_max_blob_size: Default::default(),
        topics: source_config.topics.clone(),
        forked_from: Some(source.uid.clone()),
        forked_from_peer: None,
        fork_count: 0,
        star_count: 0,
        watcher_count: 0,
        // A local fork copies the source's git data directly (just above),
        // so its language mix is identical at fork time -- no need to wait
        // for this fork's own first push to know it, unlike
        // `domain::remote_fork` (copying from a peer, no local guarantee
        // the source's own cached value is even trustworthy).
        primary_language: source_config.primary_language.clone(),
        // Same reasoning as `topics`/`primary_language` just above: a local
        // fork copies the source's git data directly, so inheriting its
        // label vocabulary is safe (unlike `domain::remote_fork`, where the
        // peer's label names have no guaranteed local meaning).
        labels: source_config.labels.clone(),
        workflow_states: source_config.workflow_states.clone(),
        issue_priorities: source_config.issue_priorities.clone(),
        issue_kinds: source_config.issue_kinds.clone(),
    };
    if !store_copy(ctx, source, &manifest, releases, &dest, &new_config, locale).await? {
        return Ok(None);
    }
    bump_fork_count(ctx, &source.uid).await;
    Ok(Some(dest))
}

/// Best-effort +1 on the source repo's own `fork_count` — read/modify/CAS-
/// write. A lost race under a concurrent fork just undercounts by one (see
/// the field's own doc comment); not worth a retry loop for a display
/// counter.
async fn bump_fork_count(ctx: &AppContext, source_uid: &Uid) {
    let Ok((mut config, etag)) =
        storage::settings::get_repo_config(ctx.backend().as_ref(), source_uid.as_str(), &ctx.cipher).await
    else {
        return;
    };
    config.fork_count += 1;
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        source_uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
}

/// Duplicates `source` into a brand-new, fully independent repo — same
/// `Remote::copy_contents_to` mechanism [`fork`] uses, but with no `forked_from`
/// link and no `fork_count` bump: this repo's history starts here, it was
/// never "forked from" `source` in any sense a reader would expect that
/// label to mean. `Err` if `source` isn't marked [`RepoConfig::is_template`]
/// — creating from an arbitrary repo nobody opted into offering as a
/// starting point isn't what this is for (use [`fork`] instead). `None` if
/// `dest_full_name` is already claimed by a live repo, or another create took
/// it over during the copy. Takes a copy slot, is weighed against `dest_owner`'s
/// quota, and leaves nothing behind when it fails, as [`fork`] does.
pub async fn create_from_template(
    ctx: &AppContext,
    source: &ResolvedRepo,
    dest_full_name: &str,
    dest_display_name: Option<String>,
    dest_owner: OwnerRef,
    acting_username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<ResolvedRepo>> {
    let Some(_held) = ctx.names_in_creation.hold(dest_full_name) else {
        return Ok(None);
    };
    let _slot = ctx.copy_slots.take(acting_username).await?;
    let (source_config, _etag) = source.remote.get_repo_config().await?;
    if !source_config.is_template {
        bail!("{}", gitquarry_i18n::shared::repo::repo_not_a_template(locale));
    }
    let releases = source.remote.published_releases().await?;
    let _room = hold_copy_room(ctx, &source_config, &releases, &dest_owner).await?;
    let manifest = manifest_to_copy(source, locale).await?;
    let Some(dest) = ctx.create_repo(dest_full_name).await? else {
        return Ok(None);
    };

    let new_config = RepoConfig {
        uid: dest.uid.clone(),
        full_name: dest_full_name.to_string(),
        display_name: dest_display_name,
        description: source_config.description.clone(),
        owner: Some(dest_owner),
        visibility: source_config.visibility,
        archived: false,
        deleted_at: None,
        purge_started_at: None,
        created_at: Some(now_secs()),
        updated_at: None,
        // Same reasoning as `fork`'s own doc comment on this field: a
        // byte-for-byte copy landing right now is itself a content change.
        last_push: Some(now_secs()),
        last_push_commits: None,
        last_push_branch: None,
        // Same reasoning as `fork`'s own doc comment on this field: a real
        // byte-for-byte copy, so the new owner's quota should reflect it
        // from the start.
        pack_bytes: source_config.pack_bytes,
        lfs_bytes: source_config.lfs_bytes,
        required_reviewers: Default::default(),
        close_issues_on: Default::default(),
        is_template: false,
        protected_branches: Default::default(),
        protected_tags: Default::default(),
        require_signed_commits: Default::default(),
        lfs_max_blob_size: Default::default(),
        topics: source_config.topics.clone(),
        forked_from: None,
        forked_from_peer: None,
        fork_count: 0,
        star_count: 0,
        watcher_count: 0,
        primary_language: source_config.primary_language.clone(),
        labels: source_config.labels.clone(),
        workflow_states: source_config.workflow_states.clone(),
        issue_priorities: source_config.issue_priorities.clone(),
        issue_kinds: source_config.issue_kinds.clone(),
    };
    if !store_copy(ctx, source, &manifest, releases, &dest, &new_config, locale).await? {
        return Ok(None);
    }
    Ok(Some(dest))
}

/// `description`/`owner`/`visibility`/`archived`/`is_template` — the
/// settings-tab general form. Everything else on `RepoConfig` (topics,
/// protections, counters, identity) carries over untouched.
pub struct ConfPatch {
    pub description: Option<String>,
    pub owner: Option<OwnerRef>,
    pub visibility: Visibility,
    pub archived: bool,
    pub is_template: bool,
}

/// How many times a web-UI manifest write (default branch, tags, branch
/// deletion, MR merge) re-reads and re-puts after a CAS conflict before
/// giving the race up to the other writer — one retry usually clears the
/// 30 s settings cache staleness (kb #213).
const MANIFEST_MAX_ATTEMPTS: u32 = 4;

/// Re-reads the etag right before writing so a concurrent edit CAS-fails
/// instead of being silently overwritten. The second half of the return is
/// the `repo.set_conf` audit detail when `patch` actually differs from what
/// was already stored, `None` when it doesn't — a resubmit of an unchanged
/// form still writes (same CAS-freshness reasoning as any other save) but
/// isn't real activity, so its callers skip the audit-log entry for it
/// (`activity`'s own repo-activity feed would otherwise be mostly "saved
/// general settings" noise from people just reopening and resaving the
/// form). The web UI and the API record the same detail, so a visibility
/// flip reads the same whichever made it.
pub async fn set_conf(ctx: &AppContext, resolved: &ResolvedRepo, patch: ConfPatch) -> Result<(Cas, Option<String>)> {
    let (current, etag) = resolved.remote.get_repo_config().await?;
    set_conf_over(ctx, resolved, current, etag.as_deref(), patch).await
}

/// [`set_conf`] over a config the caller already read with its `etag`: a
/// write since that read CAS-fails, so a caller that decided `patch` (or
/// checked a client's `If-Match`) against `current` never lands it on a
/// newer config.
pub async fn set_conf_over(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current: RepoConfig,
    etag: Option<&str>,
    patch: ConfPatch,
) -> Result<(Cas, Option<String>)> {
    let old_owner = current.owner.clone();
    let description_changed = patch.description != current.description;
    let changed = description_changed
        || patch.owner != current.owner
        || patch.visibility != current.visibility
        || patch.archived != current.archived
        || patch.is_template != current.is_template;
    let visibility = if patch.visibility == current.visibility {
        patch.visibility.to_string()
    } else {
        format!("{}->{}", current.visibility, patch.visibility)
    };
    let detail = changed.then(|| {
        format!(
            "visibility={visibility} archived={} is_template={} description_changed={description_changed}",
            patch.archived, patch.is_template
        )
    });
    let config = RepoConfig {
        description: patch.description,
        owner: patch.owner,
        visibility: patch.visibility,
        archived: patch.archived,
        is_template: patch.is_template,
        ..current
    };
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag,
        &ctx.cipher,
    )
    .await?;
    if cas == Cas::Ok {
        if old_owner != config.owner {
            if let Some(old) = &old_owner {
                storage::settings::remove_owner_index(ctx.backend().as_ref(), &ctx.cipher, old, &resolved.uid).await;
            }
            if let Some(new) = &config.owner {
                storage::settings::add_owner_index(ctx.backend().as_ref(), &ctx.cipher, new, &resolved.uid).await;
            }
        }
        storage::settings::set_visible_index(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &resolved.uid,
            config.visibility.is_listed(),
        )
        .await;
    }
    Ok((cas, detail))
}

/// The default branch isn't cosmetic metadata: it's `Manifest::head` (not
/// `RepoConfig` at all), the same field `mirror::sync_bare_repo_from_s3`
/// sets a mirror's actual `HEAD` symref from — `git clone`/`ls-remote` over
/// any transport see the new default too, not just the web UI. `Err` if
/// `branch` isn't one of the repo's actual branches.
pub async fn set_default_branch(resolved: &ResolvedRepo, branch: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    let target = format!("refs/heads/{branch}");
    for attempt in 1..=MANIFEST_MAX_ATTEMPTS {
        let (mut manifest, etag) = resolved.remote.store().get_manifest().await?;
        if !manifest.refs.contains_key(&target) {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
        }
        manifest.head = Some(target.clone());
        match resolved.remote.store().put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => return Ok(Cas::Ok),
            // A push since the read (often just the 30 s settings cache,
            // kb #213) evicts the key, so one fresh read suffices.
            Cas::Conflict if attempt < MANIFEST_MAX_ATTEMPTS => storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => return Ok(Cas::Conflict),
        }
    }
    unreachable!("attempt loop always returns")
}

/// `Err` if `tag` already names a ref (branch or tag) in this repo — no
/// silent overwrite of someone else's ref from the web UI.
///
/// `git_dir` is the repo's mirror, which the caller keeps open until this
/// returns. What `sha` adds to the refs of the manifest is uploaded from it
/// before each attempt: with the branch that reached `sha` gone, a repack may
/// have dropped its objects from the bucket since the caller resolved it.
///
/// # Errors
///
/// A [`crate::domain::release::Rejection`] when another tag's name leaves no
/// room for `tag` (no mirror could hold both, so none would sync again), or
/// when `git_dir` lacks `sha` or part of its history. Or the repo was purged
/// meanwhile, and nothing of the tag stays in the bucket.
pub async fn create_tag(
    resolved: &ResolvedRepo,
    git_dir: &Path,
    tag: &str,
    sha: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let store = resolved.remote.store();
    let mut uploaded = BTreeSet::new();
    let created = write_tag(&store, git_dir, tag, sha, locale, &mut uploaded).await;
    if store.purged_meanwhile(&uploaded).await {
        bail!("{}", gitquarry_i18n::shared::repo::repo_purged_meanwhile(locale));
    }
    created
}

/// [`create_tag`] without its last look for a purge. Every pack that may have
/// reached the bucket is in `uploaded`, also on an error.
async fn write_tag(
    store: &RepoStore<'_>,
    git_dir: &Path,
    tag: &str,
    sha: &str,
    locale: gitquarry_i18n::Locale,
    uploaded: &mut BTreeSet<String>,
) -> Result<Cas> {
    let target = format!("refs/tags/{tag}");
    for attempt in 1..=MANIFEST_MAX_ATTEMPTS {
        let (mut manifest, etag) = store.get_manifest().await?;
        // A manifest written now would bring a purged repo back without a config.
        if etag.is_none() && (store.discard_if_purged(uploaded).await? || attempt > 1) {
            bail!("{}", gitquarry_i18n::shared::repo::repo_purged_meanwhile(locale));
        }
        if let Some(current) = manifest.refs.get(&target) {
            // The S3 client resends a request whose response was lost, so a
            // write that landed can still answer `Conflict`.
            if attempt > 1 && current == sha {
                return Ok(Cas::Ok);
            }
            bail!("{}", gitquarry_i18n::shared::repo::tag_already_exists(locale, tag));
        }
        crate::domain::release::check_tag_fits(&manifest, tag, locale)?;
        if !crate::git::objects_complete(git_dir, sha).await? {
            return Err(crate::domain::release::not_a_commit(sha, locale));
        }
        crate::mirror::upload_new_objects(store, git_dir, &manifest, [sha], uploaded).await?;
        manifest.refs.insert(target.clone(), sha.to_string());
        match store.put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => return Ok(Cas::Ok),
            Cas::Conflict if attempt < MANIFEST_MAX_ATTEMPTS => storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => return Ok(Cas::Conflict),
        }
    }
    unreachable!("attempt loop always returns")
}

/// [`delete_tag`] refused because `releases/<tag>/` exists (decision #278):
/// deleting the tag would leave the release listed without one, and a later
/// tag of the same name would inherit it. The release has to be deleted
/// first. Displays in the locale of the request it refused.
#[derive(Debug)]
pub struct TagHasRelease {
    pub tag: String,
    locale: gitquarry_i18n::Locale,
}

impl std::fmt::Display for TagHasRelease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&gitquarry_i18n::shared::repo::tag_has_release(self.locale, &self.tag))
    }
}

impl std::error::Error for TagHasRelease {}

/// `Err` if `tag` is protected — same "never moved, never deleted" invariant
/// `mirror::hook::check_protected` enforces on `git push tag :vX.Y` (a
/// protected tag can't be deleted there even by the owner, see that
/// function's doc comment), applied here too so the web UI can't do through
/// this what a direct push already can't — or if `tag` doesn't currently
/// exist.
///
/// # Errors
///
/// [`TagHasRelease`] while the tag has a release; the pre-receive hook
/// refuses `git push :refs/tags/<tag>` for the same reason. A release
/// created between that check and the manifest write makes the write
/// conflict, and the next round sees it.
pub async fn delete_tag(resolved: &ResolvedRepo, tag: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    if config.protected_tags.contains(tag) {
        bail!(
            "{}",
            gitquarry_i18n::shared::repo::protected_tag_cannot_be_deleted(locale, tag)
        );
    }
    let target = format!("refs/tags/{tag}");
    for attempt in 1..=MANIFEST_MAX_ATTEMPTS {
        let (mut manifest, etag) = resolved.remote.store().get_manifest().await?;
        if manifest.refs.remove(&target).is_none() {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_tag(locale, tag));
        }
        // After the manifest read, never before: see `RepoStore::fence_tag`.
        let released = resolved
            .remote
            .release_is_stored(tag)
            .await
            .with_context(|| format!("looking for a release of tag {tag} before deleting the tag"))?;
        if released {
            return Err(TagHasRelease {
                tag: tag.to_string(),
                locale,
            }
            .into());
        }
        match resolved.remote.store().put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => return Ok(Cas::Ok),
            Cas::Conflict if attempt < MANIFEST_MAX_ATTEMPTS => storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => return Ok(Cas::Conflict),
        }
    }
    unreachable!("attempt loop always returns")
}

/// `Err` if `branch` is protected (same unconditional bar [`delete_tag`]
/// applies, see [`gitquarry_i18n::shared::repo::protected_branch_cannot_be_deleted`]'s
/// own doc comment on why no owner bypass), is the repo's current default
/// branch, or doesn't currently exist.
pub async fn delete_branch(resolved: &ResolvedRepo, branch: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    remove_branch(resolved, branch, None, locale).await
}

/// [`delete_branch`], only while `branch` is still at `sha`; `Conflict` if
/// anyone moved it, up to the very write that deletes it.
///
/// # Errors
///
/// As [`delete_branch`].
pub(crate) async fn delete_branch_at(
    resolved: &ResolvedRepo,
    branch: &str,
    sha: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    remove_branch(resolved, branch, Some(sha), locale).await
}

async fn remove_branch(
    resolved: &ResolvedRepo,
    branch: &str,
    only_at: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    if config.protected_branches.contains(branch) {
        bail!(
            "{}",
            gitquarry_i18n::shared::repo::protected_branch_cannot_be_deleted(locale, branch)
        );
    }
    let target = format!("refs/heads/{branch}");
    for attempt in 1..=MANIFEST_MAX_ATTEMPTS {
        let (mut manifest, etag) = resolved.remote.store().get_manifest().await?;
        if manifest.head.as_deref() == Some(target.as_str()) {
            bail!(
                "{}",
                gitquarry_i18n::shared::repo::default_branch_cannot_be_deleted(locale, branch)
            );
        }
        let Some(tip) = manifest.refs.remove(&target) else {
            // The S3 client resends a request whose response was lost, so the
            // write that deleted it can still have answered `Conflict`.
            if attempt > 1 {
                return Ok(Cas::Ok);
            }
            bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
        };
        if only_at.is_some_and(|sha| sha != tip) {
            return Ok(Cas::Conflict);
        }
        match resolved.remote.store().put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => return Ok(Cas::Ok),
            Cas::Conflict if attempt < MANIFEST_MAX_ATTEMPTS => storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => return Ok(Cas::Conflict),
        }
    }
    unreachable!("attempt loop always returns")
}

pub fn parse_csv_field(s: &str) -> BTreeSet<String> {
    s.split(',')
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect()
}

/// Protected branches reject force-push/delete and gate direct pushes to
/// owners-only — see `mirror::hook::can_push_protected` for the actual
/// enforcement, this only edits which branches count. `raw_csv` is
/// comma-separated; each name is checked against the repo's actual
/// branches so a typo can't silently "protect" one that doesn't exist.
/// Returns the parsed set alongside the CAS result so the caller can build
/// an audit-log detail string without a second fetch.
pub async fn set_protected_branches(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw_csv: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let (manifest, _etag) = resolved.remote.store().get_manifest().await?;
    let valid: BTreeSet<&str> = manifest
        .refs
        .keys()
        .filter_map(|r| r.strip_prefix("refs/heads/"))
        .collect();
    let requested = parse_csv_field(raw_csv);
    for branch in &requested {
        if !valid.contains(branch.as_str()) {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
        }
    }
    config.protected_branches = requested.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, requested))
}

/// Same shape as [`set_protected_branches`] — a branch requiring GPG-signed
/// commits (enforced at `mirror::hook`, see `RepoConfig::require_signed_commits`'s
/// own doc comment) is an independent set from `protected_branches`, not a
/// modifier on it: a branch can be one, both, or neither.
pub async fn set_require_signed_commits(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw_csv: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let (manifest, _etag) = resolved.remote.store().get_manifest().await?;
    let valid: BTreeSet<&str> = manifest
        .refs
        .keys()
        .filter_map(|r| r.strip_prefix("refs/heads/"))
        .collect();
    let requested = parse_csv_field(raw_csv);
    for branch in &requested {
        if !valid.contains(branch.as_str()) {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
        }
    }
    config.require_signed_commits = requested.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, requested))
}

/// Same idea as [`set_protected_branches`] but for tags — a tag is never
/// fast-forwarded, so once protected any move at all is rejected, not just
/// a non-ancestor one (see `mirror::hook::check_protected`'s
/// `allow_fast_forward`).
pub async fn set_protected_tags(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw_csv: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let (manifest, _etag) = resolved.remote.store().get_manifest().await?;
    let valid: BTreeSet<&str> = manifest
        .refs
        .keys()
        .filter_map(|r| r.strip_prefix("refs/tags/"))
        .collect();
    let requested = parse_csv_field(raw_csv);
    for tag in &requested {
        if !valid.contains(tag.as_str()) {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_tag(locale, tag));
        }
    }
    config.protected_tags = requested.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, requested))
}

fn normalize_topic(raw: &str) -> Option<String> {
    let normalized: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(32)
        .collect();
    (!normalized.is_empty()).then_some(normalized)
}

const MAX_REPO_SLUG_LEN: usize = 100;

/// Derives a `sanitize_path`-safe local-name segment from a repo's free-text
/// `display_name` — unlike [`normalize_topic`], case is preserved (a repo
/// slug isn't a search facet, no reason to force it lowercase) and the
/// result is meant to round-trip back through `sanitize_path` unchanged, not
/// just be safe to drop into a link. Characters already in
/// `sanitize_path`'s allowed set (`[A-Za-z0-9._~-]`) pass through; anything
/// else (spaces, symbols, non-ASCII) becomes `-`, runs of `-` collapse to
/// one, and leading/trailing `-`/`.` are trimmed (a leading `-` would
/// otherwise look like a flag to `sanitize_path`, and to `git` itself
/// downstream). `None` if nothing survives — a name that's pure emoji/CJK/
/// punctuation has no safe slug to offer; the caller treats that as a
/// rejected name, same as an empty one.
pub fn slugify_repo_name(display_name: &str) -> Option<String> {
    let mut out = String::with_capacity(display_name.len());
    let mut last_was_dash = false;
    for c in display_name.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '~') {
            out.push(c);
            last_was_dash = false;
        } else if !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    let capped = trimmed.get(..trimmed.len().min(MAX_REPO_SLUG_LEN)).unwrap_or(trimmed);
    let capped = capped.trim_matches(|c| c == '-' || c == '.');
    (!capped.is_empty()).then(|| capped.to_string())
}

/// Best-effort backfill for a repo that predates `RepoConfig::display_name`
/// (or whose slug has otherwise drifted from it): the current `full_name`'s
/// local segment becomes the public `display_name` (preserved exactly, even
/// if it has characters `sanitize_path` would now reject), and a clean slug
/// is derived from it. Never propagates an error — a cosmetic migration
/// failing must never break the listing page that triggered it (same
/// fail-quiet spirit `webui::repo::list_visible_repos`'s own doc comment
/// already applies to privacy checks); a derived slug that another repo, a user
/// or a group holds just leaves `config` as it was, retried on the next load,
/// and a lost race answers the config the winner stored, since the name in
/// `config` may no longer open the repo.
///
/// Deliberately only called from the uid-based listing paths (home index,
/// profile, group pages) — not from `AppContext::resolve_repo` or any
/// ssh/http request path, since those resolve a repo by its *current*
/// `full_name` string, which a legacy repo with an invalid slug can never
/// again be reached by after `sanitize_path` tightened its charset. A
/// listing enumerates by uid instead, so it's the one place that can find
/// such a repo at all in order to fix it.
pub async fn backfill_slug(
    backend: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
    uid: &Uid,
    config: RepoConfig,
    etag: Option<String>,
) -> RepoConfig {
    let (namespace, current_local) = config
        .full_name
        .rsplit_once('/')
        .unwrap_or(("", config.full_name.as_str()));
    if let Some(display_name) = &config.display_name
        && slugify_repo_name(display_name).as_deref() == Some(current_local)
    {
        return config;
    }
    let display_name = config.display_name.clone().unwrap_or_else(|| current_local.to_string());
    let Some(slug) = slugify_repo_name(&display_name) else {
        return config;
    };
    let namespace = namespace.to_string();

    if slug == current_local {
        // Path's already clean — only `display_name` was missing.
        let mut updated = config.clone();
        updated.display_name = Some(display_name);
        return match storage::settings::put_repo_config_stamped(
            backend.as_ref(),
            uid.as_str(),
            &updated,
            etag.as_deref(),
            &cipher,
        )
        .await
        {
            Ok((Cas::Ok, stored)) => stored,
            _ => reread_config(backend.as_ref(), &cipher, uid, config).await,
        };
    }

    let new_full_name = if namespace.is_empty() {
        slug
    } else {
        format!("{namespace}/{slug}")
    };
    if !matches!(
        crate::auth::access::namespace_reserved(backend.as_ref(), &cipher, &new_full_name).await,
        Ok(false)
    ) {
        return config;
    }
    let claimed = storage::settings::claim_repo_name_self_healing(backend.as_ref(), &cipher, &new_full_name, uid, {
        let backend = Arc::clone(&backend);
        let cipher = Arc::clone(&cipher);
        move |existing_uid| {
            let remote = Remote::new(
                Arc::clone(&backend),
                format!("{}/{existing_uid}", crate::storage::REPOS_PREFIX),
                Arc::clone(&cipher),
            );
            async move { remote.store().exists().await }
        }
    })
    .await;
    if !matches!(claimed, Ok(true)) {
        return config;
    }
    // A group made since the check above holds the same path.
    if !matches!(
        crate::auth::access::namespace_reserved_since(backend.as_ref(), &new_full_name).await,
        Ok(false)
    ) {
        storage::settings::try_release_unused_repo_name(backend.as_ref(), &cipher, &new_full_name, uid).await;
        return config;
    }

    let mut updated = config.clone();
    updated.full_name = new_full_name.clone();
    updated.display_name = Some(display_name);
    match storage::settings::put_repo_config_stamped(backend.as_ref(), uid.as_str(), &updated, etag.as_deref(), &cipher)
        .await
    {
        Ok((Cas::Ok, stored)) => {
            match storage::settings::confirm_repo_name(backend.as_ref(), &cipher, &new_full_name, uid).await {
                Ok(true) => {
                    storage::settings::try_release_unused_repo_name(backend.as_ref(), &cipher, &config.full_name, uid)
                        .await;
                    stored
                }
                Ok(false) => {
                    let undone = move_back(backend.as_ref(), &cipher, uid, &new_full_name, |current| {
                        current.full_name.clone_from(&config.full_name);
                        current.display_name.clone_from(&config.display_name);
                    })
                    .await;
                    if let Err(error) = undone {
                        tracing::warn!(
                            uid = uid.as_str(),
                            error = format!("{error:#}"),
                            "couldn't undo a slug backfill"
                        );
                    }
                    config
                }
                // The old name stays claimed: it may be the only one left.
                Err(error) => {
                    tracing::warn!(
                        uid = uid.as_str(),
                        error = format!("{error:#}"),
                        "couldn't confirm a backfilled slug"
                    );
                    stored
                }
            }
        }
        // Two listings loading at once both backfill, so the one that loses
        // must not release the slug the other just stored.
        _ => {
            storage::settings::try_release_unused_repo_name(backend.as_ref(), &cipher, &new_full_name, uid).await;
            reread_config(backend.as_ref(), &cipher, uid, config).await
        }
    }
}

/// `uid`'s config as stored now, or `read`, an earlier read of it, if it can't
/// be read again.
async fn reread_config(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, read: RepoConfig) -> RepoConfig {
    storage::settings::get_repo_config(backend, uid.as_str(), cipher)
        .await
        .map_or(read, |(current, _etag)| current)
}

/// Topics are cosmetic (discovery/categorization), so unlike
/// `set_protected_branches`/`set_protected_tags` there's nothing to
/// validate against — instead each one gets normalized to lowercase
/// `[a-z0-9-]`, capped at 32 chars, so it's always safe to drop straight
/// into a `?q=` link on the index page without extra escaping there. A
/// token that normalizes to nothing (e.g. all punctuation) is just
/// dropped, not an error — this is a convenience field, not one worth
/// rejecting typos on.
pub async fn set_topics(ctx: &AppContext, resolved: &ResolvedRepo, raw_csv: &str) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let topics: BTreeSet<String> = raw_csv.split(',').filter_map(normalize_topic).collect();
    config.topics = topics.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, topics))
}

/// Whether `username` names an account holding a grant on the repo
/// (`full_name`, `uid`). Callers that take a typed name (assignee, reviewer)
/// reject on `false` with one message, so a nonexistent account and an
/// existing one with no stake in the repo are indistinguishable and the
/// field can't be used to enumerate accounts.
pub(crate) async fn holds_grant(ctx: &AppContext, full_name: &str, uid: &Uid, username: &str) -> Result<bool> {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
    match user {
        Some(user) => access::holds_repo_grant(ctx.backend().as_ref(), &ctx.cipher, &user, full_name, uid).await,
        None => Ok(false),
    }
}

/// [`holds_grant`] for someone asked to approve merges: whether their approval
/// would count ([`access::approval_counts`]).
pub(crate) async fn can_approve(ctx: &AppContext, full_name: &str, uid: &Uid, username: &str) -> Result<bool> {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
    match user {
        Some(user) => access::approval_counts(ctx.backend().as_ref(), &ctx.cipher, &user, full_name, uid).await,
        None => Ok(false),
    }
}

/// The `required_reviewers` of `config` who hold no grant on the repo `uid`
/// any more, or only as guests, sorted. They still have to approve before a merge: dropping the
/// requirement here would let through what the repo's owner asked to have
/// reviewed. This is for telling whoever can edit the list that an approval by
/// a name on it doesn't count (on a private repo it can't even be given).
///
/// # Errors
///
/// When an account or the repo's group chain can't be read.
pub async fn required_reviewers_without_grant(
    ctx: &AppContext,
    uid: &Uid,
    config: &RepoConfig,
) -> Result<BTreeSet<String>> {
    let mut without = BTreeSet::new();
    for username in &config.required_reviewers {
        if !can_approve(ctx, &config.full_name, uid, username).await? {
            without.insert(username.clone());
        }
    }
    Ok(without)
}

/// Parses `"alice, bob, ..."`, hard-validating each name not already stored
/// is an account whose approval counts on the repo — unlike [`set_topics`]'s
/// silently-drop-the-bad-token tolerance, a typo'd required reviewer would
/// make every future MR on this repo permanently unmergeable
/// (`domain::merge_request::missing_required_reviewers` has no way to know
/// "nobody by that name can ever satisfy this"), so this bails on the first
/// name that doesn't qualify and names it, same as `domain::issue::edit`'s
/// assignee validation. A stored name is kept even after losing its grant,
/// so that it can't block saving the rest of the list; it keeps blocking
/// merges until it is taken off (see [`required_reviewers_without_grant`]).
pub async fn set_required_reviewers(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw_csv: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let mut required_reviewers = BTreeSet::new();
    for username in raw_csv.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if !config.required_reviewers.contains(username)
            && !can_approve(ctx, &config.full_name, &resolved.uid, username).await?
        {
            bail!("{}", gitquarry_i18n::shared::repo::invalid_assignee(locale, username));
        }
        required_reviewers.insert(username.to_string());
    }
    config.required_reviewers = required_reviewers.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, required_reviewers))
}

/// Parses `"name:#color, name:#color, ..."`, hard-validating each color via
/// [`crate::validate::validate_hex_color`] — unlike [`normalize_topic`],
/// which silently drops a bad token, this bails on the first malformed
/// entry and names it: a broken color isn't cosmetic, it breaks the label
/// pill's rendering outright. A duplicate name (case-sensitive) just keeps
/// the last one, same "last write wins" a plain form re-submit would give
/// either way.
fn parse_labels_csv(raw_csv: &str) -> Result<Vec<Label>> {
    let mut by_name: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for entry in raw_csv.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let Some((name, color)) = entry.rsplit_once(':') else {
            bail!("invalid label entry (expected name:#color): {entry}");
        };
        let name = name.trim();
        let color = color.trim();
        if name.is_empty() {
            bail!("invalid label entry (empty name): {entry}");
        }
        crate::validate::validate_hex_color(color)?;
        by_name.insert(name.to_string(), color.to_string());
    }
    Ok(by_name.into_iter().map(|(name, color)| Label { name, color }).collect())
}

/// Replaces the repo's whole label vocabulary in one CAS write — same
/// single-attempt, full-replace shape as [`set_topics`], parsing via
/// [`parse_labels_csv`].
pub async fn set_labels(ctx: &AppContext, resolved: &ResolvedRepo, raw_csv: &str) -> Result<(Cas, Vec<Label>)> {
    let labels = parse_labels_csv(raw_csv)?;

    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    config.labels = labels.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, labels))
}

/// `value: None` turns the feature off for this repo (the default); `Some`
/// is validated with `mirror::gc::parse_size` up front, same as
/// `settings::web`'s global `mirrors_max_size` field, so a typo shows up as
/// a form error instead of silently never rejecting anything. Enforcement
/// is `mirror::hook::run_pre_receive_hook`, not here — this only validates
/// and stores the string.
pub async fn set_lfs_max_blob_size(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    value: Option<String>,
) -> Result<(Cas, Option<String>)> {
    if let Some(raw) = &value {
        crate::mirror::gc::parse_size(raw)?;
    }
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    config.lfs_max_blob_size = value.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, value))
}

pub async fn set_close_issues_on(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    value: storage::entities::CloseIssuesOn,
) -> Result<Cas> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    config.close_issues_on = value;
    storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
}

/// Sets (or, `perm: None`, clears) one user's explicit `Permission` for
/// `repo_uid`, leaving every other repo in their `repos` map and every
/// other user untouched — unlike `auth::domain::user`'s bulk repo-field parser,
/// this only ever touches the one (user, repo) cell a permission-grid row
/// represents. `Err` if `username` doesn't name an existing user. A caller
/// passing on a name a non-admin typed must check it with
/// `auth::domain::user::check_named_user` first.
pub async fn set_permission(
    ctx: &AppContext,
    repo_uid: &Uid,
    username: &str,
    perm: Option<Permission>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (user, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
    let mut user = user.with_context(|| gitquarry_i18n::shared::auth::user_not_found(locale, username))?;
    match perm {
        Some(p) => {
            user.repos.insert(repo_uid.clone(), p);
        }
        None => {
            user.repos.remove(repo_uid);
        }
    }
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    if cas == Cas::Ok {
        match perm {
            Some(_) => {
                access::add_repo_permission_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid, &user.uid).await
            }
            None => {
                access::remove_repo_permission_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid, &user.uid).await
            }
        }
    }
    Ok(cas)
}

/// Toggles `username`'s star on `repo_uid`: read/modify/CAS-write the user
/// plus a best-effort ±1 on the repo's own `star_count`. `None` if the user
/// vanished between the caller's own session check and this call (rare —
/// `auth::web::favorites` re-reads the etag right before this for the same
/// reason). The visibility leak-guard (don't let a new star fingerprint a
/// private repo's existence) is a session/authorization concern and stays
/// in `auth::web::favorites`, checked before this is ever called.
pub async fn toggle_star(ctx: &AppContext, username: &str, repo_uid: &Uid) -> Result<Option<(Cas, bool)>> {
    // Bounded retry, unlike most CAS writes in this codebase (best-effort,
    // a lost race just drifts a display counter by one -- see
    // `bump_star_count`'s own doc comment): a lost race here would
    // silently drop the actual toggle a rapid double-click represents,
    // while `auth::web::favorites` still reports success back to the
    // browser as if it had taken. `starred` is a single user's own small
    // set, so a fresh read + retry is cheap and just resolves the race
    // instead of misreporting it.
    const MAX_ATTEMPTS: u8 = 5;
    for _ in 0..MAX_ATTEMPTS {
        let (Some(mut user), etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await? else {
            return Ok(None);
        };
        let now_starred = if user.starred.remove(repo_uid) {
            false
        } else {
            user.starred.insert(repo_uid.clone());
            true
        };
        let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
        if cas == Cas::Ok {
            bump_star_count(ctx, repo_uid, now_starred).await;
            return Ok(Some((Cas::Ok, now_starred)));
        }
    }
    Ok(Some((Cas::Conflict, false)))
}

/// Best-effort ±1 on the repo's own `star_count` — same pattern as
/// [`bump_fork_count`]. A lost race under concurrent star/unstar just
/// drifts by one (see the field's own doc comment); not worth a retry loop
/// for a display counter. A soft-deleted repo's config is left alone: only
/// removing a star reaches one, and the count comes back one too high if the
/// repo is restored.
async fn bump_star_count(ctx: &AppContext, repo_uid: &Uid, now_starred: bool) {
    let Ok((mut config, etag)) =
        storage::settings::get_repo_config(ctx.backend().as_ref(), repo_uid.as_str(), &ctx.cipher).await
    else {
        return;
    };
    if config.deleted_at.is_some() {
        return;
    }
    if now_starred {
        config.star_count = config.star_count.saturating_add(1);
    } else {
        config.star_count = config.star_count.saturating_sub(1);
    }
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        repo_uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
}

/// Best-effort refresh of `RepoConfig::primary_language` after a push —
/// same "read config, mutate, CAS put, drop the result" shape as
/// [`bump_star_count`], just called from `git::ssh`/`git::http` right after
/// a successful `receive-pack` instead of a star/watch toggle. Callers
/// `tokio::spawn` this detached (a full tree walk —
/// `git::browse::language_stats` — has no business delaying the push
/// response the client is already waiting on) which is exactly why this
/// takes its own fresh `ctx.locks` guard on `repo_uid` rather than
/// borrowing the caller's already-held `Mirror` guard: that one's lifetime
/// ends with the caller's own scope, which returns to the client long
/// before a detached task like this one is guaranteed to finish, and
/// reading a mirror after its lock's already been released (a concurrent
/// push or `mirror::gc` eviction could be touching it by then) is exactly
/// what the lock exists to prevent. Silently does nothing for an empty
/// repo (`resolve_head` returns `None`) or a repo with no
/// recognized-extension files (`language_stats` returns `[]`) — leaves
/// `primary_language` however it was, not forced back to `None`.
pub async fn update_primary_language(ctx: &AppContext, repo_uid: &Uid, git_dir: &std::path::Path) {
    let _guard = ctx.locks.lock(repo_uid.as_str()).await;
    let Ok(Some(head)) = crate::git::browse::resolve_head(git_dir).await else {
        return;
    };
    let Ok(stats) = crate::git::browse::language_stats(git_dir, &head).await else {
        return;
    };
    let Some((top_language, _bytes)) = stats.into_iter().max_by_key(|(_, bytes)| *bytes) else {
        return;
    };
    let Ok((mut config, etag)) =
        storage::settings::get_repo_config(ctx.backend().as_ref(), repo_uid.as_str(), &ctx.cipher).await
    else {
        return;
    };
    config.primary_language = Some(top_language);
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        repo_uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
}

/// Rebuilds `repo_uid`'s file list, and appends whatever commits are new
/// since [`crate::storage::search_index::SearchIndex::last_indexed_sha`] (or, on a
/// first-ever build, up to [`crate::storage::search_index::MAX_INDEXED_COMMITS`]) —
/// see that module's own doc comment for why this exists at all
/// (`webui::search` reads the result instead of shelling out to `git` on
/// every query) and why this runs detached after a push, same call site
/// and same "no client is waiting on this" reasoning as
/// [`update_primary_language`]. A no-op if `git_dir` is empty
/// (`resolve_head` returns `None`) or already indexed at the current HEAD.
pub async fn update_search_index(ctx: &AppContext, repo_uid: &Uid, git_dir: &std::path::Path) {
    let _guard = ctx.locks.lock(repo_uid.as_str()).await;
    // `resolve_head` only gives the symbolic ref name (`refs/heads/main`),
    // never a commit sha — needed here so `last_indexed_sha` actually
    // changes across pushes instead of comparing the same ref-name string
    // to itself every time, which would look like "nothing changed" even
    // when new commits landed.
    let Ok(Some(head_ref)) = crate::git::browse::resolve_head(git_dir).await else {
        return;
    };
    let Ok(Some(head)) = crate::git::browse::resolve_commit(git_dir, &head_ref).await else {
        return;
    };
    let (existing, etag) = storage::search_index::get_search_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid)
        .await
        .unwrap_or((None, None));
    let existing = existing.unwrap_or_default();
    if existing.last_indexed_sha.as_deref() == Some(head.as_str()) {
        return;
    }
    let Ok(files) = crate::git::browse::search_filenames(git_dir, &head, "").await else {
        return;
    };
    let range = match &existing.last_indexed_sha {
        Some(prev) => format!("{prev}..{head}"),
        None => head.clone(),
    };
    let Ok(new_commits) =
        crate::git::browse::log(git_dir, &range, storage::search_index::MAX_INDEXED_COMMITS, None).await
    else {
        return;
    };
    let mut commits: Vec<storage::search_index::IndexedCommit> = new_commits
        .into_iter()
        .map(|c| storage::search_index::IndexedCommit {
            sha: c.sha,
            subject: c.subject,
        })
        .collect();
    commits.extend(existing.commits);
    commits.truncate(storage::search_index::MAX_INDEXED_COMMITS);

    let index = storage::search_index::SearchIndex {
        last_indexed_sha: Some(head),
        files,
        commits,
    };
    let stored =
        storage::search_index::put_search_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid, &index, etag.as_deref())
            .await;
    // An error doesn't say that nothing was written.
    if !matches!(stored, Ok(Cas::Conflict))
        && let Err(e) = drop_index_if_purged(ctx, repo_uid).await
    {
        tracing::warn!(target: "gitquarry::repo", repo = %repo_uid, error = %format!("{e:#}"),
            "couldn't tell whether the repo was purged while it was being indexed, or delete that index");
    }
}

/// A purge that listed the repo before its index was written leaves the index
/// behind, and nothing else would ever look there again.
async fn drop_index_if_purged(ctx: &AppContext, repo_uid: &Uid) -> Result<()> {
    if ctx.remote_for_uid(repo_uid).discard_if_purged(&BTreeSet::new()).await? {
        storage::search_index::delete_search_index(ctx.backend().as_ref(), repo_uid).await?;
    }
    Ok(())
}

/// Toggles `username`'s watch on `repo_uid` — exact mirror of
/// [`toggle_star`], down to the same `None`-if-user-vanished and
/// leak-guard-stays-in-the-caller reasoning. Watching a repo doesn't
/// currently make anything happen beyond this toggle and the visible
/// count: no notification delivery exists in this codebase yet.
pub async fn toggle_watch(ctx: &AppContext, username: &str, repo_uid: &Uid) -> Result<Option<(Cas, bool)>> {
    // Bounded retry -- see `toggle_star`'s own doc comment on why this one
    // isn't left best-effort like the count it drives.
    const MAX_ATTEMPTS: u8 = 5;
    for _ in 0..MAX_ATTEMPTS {
        let (Some(mut user), etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await? else {
            return Ok(None);
        };
        let now_watched = if user.watched.remove(repo_uid) {
            false
        } else {
            user.watched.insert(repo_uid.clone());
            true
        };
        let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
        if cas == Cas::Ok {
            bump_watcher_count(ctx, repo_uid, now_watched).await;
            return Ok(Some((Cas::Ok, now_watched)));
        }
    }
    Ok(Some((Cas::Conflict, false)))
}

/// Best-effort ±1 on the repo's own `watcher_count` — exact mirror of
/// [`bump_star_count`], a deleted repo included.
async fn bump_watcher_count(ctx: &AppContext, repo_uid: &Uid, now_watched: bool) {
    let Ok((mut config, etag)) =
        storage::settings::get_repo_config(ctx.backend().as_ref(), repo_uid.as_str(), &ctx.cipher).await
    else {
        return;
    };
    if config.deleted_at.is_some() {
        return;
    }
    if now_watched {
        config.watcher_count = config.watcher_count.saturating_add(1);
    } else {
        config.watcher_count = config.watcher_count.saturating_sub(1);
    }
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        repo_uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
}
