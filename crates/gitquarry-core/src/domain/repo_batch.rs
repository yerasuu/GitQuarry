//! Bulk repo actions in two steps: [`plan`] reads a [`Selector`]'s repos and
//! says what one [`BatchAction`] would do to each, without writing; [`apply`]
//! plans again from scratch and acts only if that fresh plan has the digest
//! the caller confirmed, then writes each repo by CAS on the etag the plan
//! read it at. Nothing the caller hands back is trusted except the digest,
//! so a plan edited or replayed after the bucket moved is refused whole.
//!
//! Authorizes nothing: [`repo_select::select`] reads private repos too, and
//! every caller must already have decided its actor may act on everything
//! the selector can match (an instance admin, or a selector narrowed to what
//! the actor may manage), and for a move also that the actor may put repos
//! in the destination ([`repo::transfer_target`]); [`plan`] only checks that
//! it exists. Granting or revoking takes what managing one repo's members
//! takes (`access::can_manage_repo_members`) on every repo selected, and an
//! action that is [`BatchAction::admin_only`] an instance admin. Purge is not
//! an action here on purpose: a
//! [`BatchAction`] is something its opposite undoes, and purge isn't. The
//! bulk purge lives in the operator CLI (`gitquarry repos purge`, in
//! `gitquarry-domain`'s `commands::repos::purge`), which adds what makes it
//! safe there: only soft-deleted repos past their grace window unless asked
//! otherwise, an explicit acknowledgement on top of the digest, at most
//! [`MAX_BATCH_ITEMS`] repos, each wiped only at its planned etag by
//! [`repo::purge_over`], and audit entries around every wipe.

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::auth::entities::Permission;
use crate::domain::repo::{self, ConfPatch};
use crate::domain::repo_select::{self, RepoRow, Selector};
use crate::storage::entities::{OwnerRef, RepoConfig, Visibility};
use crate::storage::uid::Uid;
use crate::storage::{self, Cas};
use crate::validate;
use gitquarry_wire::without_contents;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

/// Largest plan [`plan`] returns; a selection with more repos to change is
/// refused rather than truncated, so the caller narrows it instead of
/// silently acting on an arbitrary first slice.
pub const MAX_BATCH_ITEMS: usize = 1000;

/// Prefix of every digest input, so a digest can never be replayed against
/// a later change to the encoding.
const DIGEST_DOMAIN: &str = "gitquarry.repo-batch.v1";

#[derive(Debug, Clone, PartialEq)]
pub enum BatchAction {
    Archive,
    Unarchive,
    SetVisibility(Visibility),
    /// Same soft delete as [`repo::delete`], with its grace window.
    SoftDelete,
    Restore,
    /// Keeps each repo's last path segment and moves it under `namespace`,
    /// an existing user or group, which also becomes its owner.
    ///
    /// The permissions users were given on the repo itself are keyed by its
    /// uid and stay, unless `drop_grants`: then every one of them is removed
    /// once the repo has moved, for good. A repo already under `namespace`
    /// that still has some is in the plan too, so that a batch stopped
    /// half-way is finished by planning it again. What its new namespace
    /// grants (the owner, the group's members) is never touched.
    Move {
        namespace: String,
        drop_grants: bool,
    },
    /// Gives `username` exactly `permission` on each repo, over whatever they
    /// were given on it before.
    Grant {
        username: String,
        permission: Permission,
    },
    /// Takes away what `username` was given on each repo itself. What they
    /// hold through its namespace stays.
    Revoke {
        username: String,
    },
}

impl BatchAction {
    /// The `<action>` of the `repo.batch.<action>` audit entry; stable,
    /// since it also feeds the plan digest.
    pub fn slug(&self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Unarchive => "unarchive",
            Self::SetVisibility(_) => "set_visibility",
            Self::SoftDelete => "soft_delete",
            Self::Restore => "restore",
            Self::Move { .. } => "move",
            Self::Grant { .. } => "grant",
            Self::Revoke { .. } => "revoke",
        }
    }

    /// Whether only an instance admin may run it, whatever they hold on the
    /// repos selected: [`Permission::Owner`] in bulk hands over every one of
    /// them, their deletion and transfer included.
    #[must_use]
    pub fn admin_only(&self) -> bool {
        matches!(
            self,
            Self::Grant {
                permission: Permission::Owner,
                ..
            }
        )
    }
}

fn permission_slug(permission: Permission) -> &'static str {
    match permission {
        Permission::Guest => "guest",
        Permission::Reporter => "reporter",
        Permission::Developer => "developer",
        Permission::Maintainer => "maintainer",
        Permission::Owner => "owner",
    }
}

/// One repo the plan will write.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanItem {
    pub uid: Uid,
    pub full_name: String,
    /// The write is a CAS on this etag; anything newer is a conflict.
    pub config_etag: String,
    /// Destination full name, for [`BatchAction::Move`] only; `None` there
    /// for a repo already at its destination whose grants are to be dropped.
    pub target_full_name: Option<String>,
    /// The users whose grant on the repo a [`BatchAction::Move`] with
    /// `drop_grants` removes, sorted; empty for anything else.
    pub drops_grants_of: Vec<String>,
}

/// Why a selected repo is left out of the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The repo is already in the state the action leads to.
    AlreadyDone,
    /// Soft-deleted repos only take [`BatchAction::Restore`].
    Deleted,
    /// [`BatchAction::Restore`] on a live repo.
    NotDeleted,
    /// The move destination is held by another repo or a group namespace,
    /// or by another repo of the same plan.
    TargetTaken,
    /// The move destination isn't a valid repo path.
    InvalidTarget,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skipped {
    pub uid: Uid,
    pub full_name: String,
    pub reason: SkipReason,
}

/// What [`apply`] would do right now. Only [`plan`] builds one.
#[derive(Debug, Clone)]
pub struct Plan {
    pub action: BatchAction,
    /// Ordered by uid.
    pub items: Vec<PlanItem>,
    pub skipped: Vec<Skipped>,
    /// SHA-256, lowercase hex, over the action (with its parameter and, for
    /// a move, the resolved owner) and each item's uid, etag and target, in
    /// order. Skipped repos don't enter it: one becoming eligible changes
    /// `items`, and so the digest, anyway.
    pub digest: String,
    owner: Option<OwnerRef>,
}

/// The grants an action is about, as [`plan`] read them.
enum Grants {
    Untouched,
    /// What the user of a [`BatchAction::Grant`] or [`BatchAction::Revoke`]
    /// holds, by repo.
    Of {
        user_uid: Uid,
        held: BTreeMap<Uid, Permission>,
    },
    /// Who holds a grant on each repo, for a move that drops them. Read from
    /// the users rather than from the per-repo index, which is best-effort and
    /// would leave in the grants it misses.
    Holders(BTreeMap<Uid, Vec<String>>),
}

impl Grants {
    async fn read(ctx: &AppContext, action: &BatchAction) -> Result<Self, BatchError> {
        match action {
            BatchAction::Grant { username, .. } | BatchAction::Revoke { username } => {
                let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
                let user = user.ok_or_else(|| BatchError::UserNotFound(username.clone()))?;
                Ok(Self::Of {
                    user_uid: user.uid,
                    held: user.repos,
                })
            }
            BatchAction::Move { drop_grants: true, .. } => {
                let mut holders = BTreeMap::<Uid, Vec<String>>::new();
                for user in access::read_every_user(ctx.backend().as_ref(), &ctx.cipher).await? {
                    for repo_uid in user.repos.into_keys() {
                        holders.entry(repo_uid).or_default().push(user.username.clone());
                    }
                }
                Ok(Self::Holders(holders))
            }
            _ => Ok(Self::Untouched),
        }
    }

    /// What the user of the action holds on `repo_uid` itself.
    fn held_on(&self, repo_uid: &Uid) -> Option<Permission> {
        match self {
            Self::Of { held, .. } => held.get(repo_uid).copied(),
            Self::Untouched | Self::Holders(_) => None,
        }
    }

    /// The users to take off `repo_uid` when its move drops the grants.
    fn holders_of(&self, repo_uid: &Uid) -> &[String] {
        match self {
            Self::Holders(holders) => holders.get(repo_uid).map_or(&[], Vec::as_slice),
            Self::Untouched | Self::Of { .. } => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ItemOutcome {
    Applied,
    /// The repo's config moved past the planned etag; nothing was written.
    Conflict,
    /// The move destination was claimed after the plan was made.
    TargetTaken,
    /// The repo doesn't fit in what is left of the destination owner's
    /// storage quota ([`repo::MoveOverQuota`]).
    OverQuota,
    /// A storage failure on this repo; the rest of the batch still ran.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ItemResult {
    pub uid: Uid,
    pub full_name: String,
    pub outcome: ItemOutcome,
}

#[derive(Debug, Clone)]
pub struct ApplyReport {
    pub digest: String,
    /// One per plan item, in plan order.
    pub results: Vec<ItemResult>,
    pub skipped: Vec<Skipped>,
}

#[derive(Debug)]
pub enum BatchError {
    /// More than [`MAX_BATCH_ITEMS`] repos would change.
    TooManyItems {
        count: usize,
    },
    /// [`BatchAction::Move`] names no existing user or group.
    NamespaceNotFound(String),
    /// [`BatchAction::Grant`] or [`BatchAction::Revoke`] names no user.
    UserNotFound(String),
    /// The bucket no longer matches the confirmed plan; nothing was written.
    DigestMismatch {
        confirmed: String,
        current: String,
    },
    Storage(anyhow::Error),
}

impl std::fmt::Display for BatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyItems { count } => {
                write!(
                    f,
                    "{count} repos would change, more than the {MAX_BATCH_ITEMS} a batch takes"
                )
            }
            Self::NamespaceNotFound(ns) => write!(f, "no user or group named {ns}"),
            Self::UserNotFound(username) => write!(f, "no user named {username}"),
            Self::DigestMismatch { .. } => f.write_str("the repos changed since the plan was made; plan again"),
            Self::Storage(e) => f.write_str(&without_contents(e)),
        }
    }
}

impl std::error::Error for BatchError {}

impl From<anyhow::Error> for BatchError {
    fn from(e: anyhow::Error) -> Self {
        Self::Storage(e)
    }
}

/// Reads the selection and decides, per repo, whether `action` changes it.
/// Writes nothing; the same bucket state always yields the same plan and
/// digest.
///
/// # Errors
///
/// [`BatchError::NamespaceNotFound`] for a move to a namespace that doesn't
/// exist, [`BatchError::UserNotFound`] for a grant to or from nobody,
/// [`BatchError::TooManyItems`] past [`MAX_BATCH_ITEMS`], and
/// [`BatchError::Storage`] when the selection can't be read in full, or, for a
/// move that drops the grants, any user's record.
pub async fn plan(ctx: &AppContext, selector: &Selector, action: &BatchAction) -> Result<Plan, BatchError> {
    let owner = match action {
        BatchAction::Move { namespace, .. } => Some(
            repo::resolve_owner_ref(ctx, namespace)
                .await?
                .ok_or_else(|| BatchError::NamespaceNotFound(namespace.clone()))?,
        ),
        _ => None,
    };
    let grants = Grants::read(ctx, action).await?;
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let mut targets = HashSet::new();
    for row in repo_select::select(ctx, selector).await? {
        match decide(ctx, action, &row, &grants, &mut targets).await? {
            Ok(target_full_name) => items.push(PlanItem {
                drops_grants_of: grants.holders_of(&row.uid).to_vec(),
                uid: row.uid,
                full_name: row.full_name,
                config_etag: row.config_etag,
                target_full_name,
            }),
            Err(reason) => skipped.push(Skipped {
                uid: row.uid,
                full_name: row.full_name,
                reason,
            }),
        }
    }
    if items.len() > MAX_BATCH_ITEMS {
        return Err(BatchError::TooManyItems { count: items.len() });
    }
    let digest = digest(action, owner.as_ref(), &grants, &items);
    Ok(Plan {
        action: action.clone(),
        items,
        skipped,
        digest,
        owner,
    })
}

/// Plans again and, if the fresh digest equals `confirmed_digest`, writes
/// each item by CAS on its planned etag, in order. A conflict or failure on
/// one repo is reported and the batch goes on. Each repo written records a
/// `repo.batch.<action>` audit entry for `actor`, carrying the digest, one that
/// moved and is reported as failed for its names ([`repo::MoveUnsettled`]) or
/// for the grants it was to drop included.
///
/// # Errors
///
/// [`BatchError::DigestMismatch`] when the fresh plan differs, before any
/// write; otherwise the same errors as [`plan`].
pub async fn apply(
    ctx: &AppContext,
    selector: &Selector,
    action: &BatchAction,
    confirmed_digest: &str,
    actor: &str,
) -> Result<ApplyReport, BatchError> {
    let plan = plan(ctx, selector, action).await?;
    if plan.digest != confirmed_digest {
        return Err(BatchError::DigestMismatch {
            confirmed: confirmed_digest.to_string(),
            current: plan.digest,
        });
    }
    let audit_action = format!("repo.batch.{}", action.slug());
    let mut results = Vec::with_capacity(plan.items.len());
    // One repo at a time: a move rewrites the destination owner's index and
    // the name claims, and a sequential batch keeps those writes, and the
    // audit trail, in plan order.
    for item in &plan.items {
        let applied = apply_one(ctx, &plan, item).await;
        let audit_note = match &applied {
            Ok(ItemOutcome::Applied) => Some(String::new()),
            Ok(_) => None,
            Err(e) if e.is::<GrantsLeft>() => Some(String::new()),
            Err(e) => repo::MoveUnsettled::of(e).map(repo::MoveUnsettled::audit_note),
        };
        let grants_dropped = matches!(applied, Ok(ItemOutcome::Applied));
        let outcome = applied.unwrap_or_else(|e| ItemOutcome::Failed(without_contents(&e)));
        if let Some(note) = audit_note {
            storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                &audit_action,
                &item.full_name,
                Some(audit_detail(&plan, item, grants_dropped) + &note),
            )
            .await;
        }
        results.push(ItemResult {
            uid: item.uid.clone(),
            full_name: item.full_name.clone(),
            outcome,
        });
    }
    Ok(ApplyReport {
        digest: plan.digest,
        results,
        skipped: plan.skipped,
    })
}

/// `Ok(target)` puts the row in the plan; `Err(reason)` skips it.
async fn decide(
    ctx: &AppContext,
    action: &BatchAction,
    row: &RepoRow,
    grants: &Grants,
    targets: &mut HashSet<String>,
) -> anyhow::Result<Result<Option<String>, SkipReason>> {
    let deleted = row.deleted_at.is_some();
    let verdict = match action {
        BatchAction::Restore if !deleted => Err(SkipReason::NotDeleted),
        BatchAction::Restore => Ok(None),
        BatchAction::SoftDelete if deleted => Err(SkipReason::AlreadyDone),
        BatchAction::SoftDelete => Ok(None),
        _ if deleted => Err(SkipReason::Deleted),
        BatchAction::Archive if row.archived => Err(SkipReason::AlreadyDone),
        BatchAction::Unarchive if !row.archived => Err(SkipReason::AlreadyDone),
        BatchAction::SetVisibility(v) if row.visibility == *v => Err(SkipReason::AlreadyDone),
        BatchAction::Grant { permission, .. } if grants.held_on(&row.uid) == Some(*permission) => {
            Err(SkipReason::AlreadyDone)
        }
        BatchAction::Revoke { .. } if grants.held_on(&row.uid).is_none() => Err(SkipReason::AlreadyDone),
        BatchAction::Archive
        | BatchAction::Unarchive
        | BatchAction::SetVisibility(_)
        | BatchAction::Grant { .. }
        | BatchAction::Revoke { .. } => Ok(None),
        BatchAction::Move { namespace, .. } => {
            let target = move_target(ctx, namespace, &row.full_name, targets).await?;
            // Nothing left to move, but the grants a batch stopped before
            // dropping are still to go.
            if target == Err(SkipReason::AlreadyDone) && !grants.holders_of(&row.uid).is_empty() {
                Ok(None)
            } else {
                target
            }
        }
    };
    Ok(verdict)
}

async fn move_target(
    ctx: &AppContext,
    namespace: &str,
    full_name: &str,
    targets: &mut HashSet<String>,
) -> anyhow::Result<Result<Option<String>, SkipReason>> {
    let local = full_name.rsplit_once('/').map_or(full_name, |(_, name)| name);
    let Ok(target) = validate::sanitize_path(&format!("{namespace}/{local}")) else {
        return Ok(Err(SkipReason::InvalidTarget));
    };
    if target == full_name {
        return Ok(Err(SkipReason::AlreadyDone));
    }
    let backend = ctx.backend();
    if targets.contains(&target)
        || storage::settings::repo_name_claim(backend.as_ref(), &ctx.cipher, &target)
            .await?
            .is_some()
        || crate::auth::access::namespace_reserved(backend.as_ref(), &ctx.cipher, &target).await?
    {
        return Ok(Err(SkipReason::TargetTaken));
    }
    targets.insert(target.clone());
    Ok(Ok(Some(target)))
}

async fn apply_one(ctx: &AppContext, plan: &Plan, item: &PlanItem) -> anyhow::Result<ItemOutcome> {
    let resolved = ResolvedRepo {
        uid: item.uid.clone(),
        remote: ctx.remote_for_uid(&item.uid),
    };
    let found = storage::settings::find_repo_config(ctx.backend().as_ref(), item.uid.as_str(), &ctx.cipher).await?;
    let Some((current, _etag)) = found.filter(|(_, etag)| *etag == item.config_etag) else {
        return Ok(ItemOutcome::Conflict);
    };
    let etag = item.config_etag.as_str();
    let cas = match &plan.action {
        BatchAction::Archive => set_conf(ctx, &resolved, current, etag, |p| p.archived = true).await?,
        BatchAction::Unarchive => set_conf(ctx, &resolved, current, etag, |p| p.archived = false).await?,
        BatchAction::SetVisibility(v) => set_conf(ctx, &resolved, current, etag, |p| p.visibility = *v).await?,
        BatchAction::SoftDelete => repo::delete_over(ctx, &resolved, current, etag).await?,
        BatchAction::Restore => repo::restore_over(ctx, &resolved, current, etag).await?,
        BatchAction::Move { .. } => {
            let cas = match (&item.target_full_name, &plan.owner) {
                (Some(target), Some(owner)) => {
                    let moved = repo::rename_over(
                        ctx,
                        &resolved,
                        &item.full_name,
                        target,
                        owner.clone(),
                        current.display_name,
                        etag,
                    )
                    .await;
                    match moved {
                        Ok(Some(cas)) => cas,
                        Ok(None) => return Ok(ItemOutcome::TargetTaken),
                        Err(e) if repo::MoveOverQuota::of(&e).is_some() => return Ok(ItemOutcome::OverQuota),
                        Err(e) => return Err(e),
                    }
                }
                (None, Some(_)) if !item.drops_grants_of.is_empty() => Cas::Ok,
                _ => anyhow::bail!("move plan item without a destination"),
            };
            // Only once the repo is where the plan put it: a move that didn't
            // happen must not cost anybody their access.
            if cas == Cas::Ok {
                drop_grants(ctx, &item.uid, &item.drops_grants_of).await?;
            }
            cas
        }
        BatchAction::Grant { username, permission } => set_grant(ctx, &item.uid, username, Some(*permission)).await?,
        BatchAction::Revoke { username } => set_grant(ctx, &item.uid, username, None).await?,
    };
    Ok(match cas {
        Cas::Ok => ItemOutcome::Applied,
        Cas::Conflict => ItemOutcome::Conflict,
    })
}

/// [`repo::set_permission`], again while the user's record changes under it:
/// every repo of a batch writes the same record, and so may anyone else.
/// `Conflict` if it never stopped changing.
async fn set_grant(
    ctx: &AppContext,
    repo_uid: &Uid,
    username: &str,
    permission: Option<Permission>,
) -> anyhow::Result<Cas> {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        let locale = gitquarry_i18n::Locale::DEFAULT;
        if repo::set_permission(ctx, repo_uid, username, permission, locale).await? == Cas::Ok {
            return Ok(Cas::Ok);
        }
        storage::cas_retry_backoff(attempt).await;
    }
    Ok(Cas::Conflict)
}

/// A repo that did move, with grants on it that were to go and are still
/// there. Planning the same move again takes them.
#[derive(Debug)]
struct GrantsLeft;

impl std::fmt::Display for GrantsLeft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the repo is at its destination, but not every grant on it could be removed; plan the move again")
    }
}

impl std::error::Error for GrantsLeft {}

/// Takes `holders` off the repo, then empties its permission index.
///
/// # Errors
///
/// [`GrantsLeft`] as soon as one of them can't be removed.
async fn drop_grants(ctx: &AppContext, repo_uid: &Uid, holders: &[String]) -> anyhow::Result<()> {
    for username in holders {
        match set_grant(ctx, repo_uid, username, None).await {
            Ok(Cas::Ok) => {}
            Ok(Cas::Conflict) => {
                return Err(anyhow::anyhow!("the record of {username} kept changing").context(GrantsLeft));
            }
            Err(e) => return Err(e.context(GrantsLeft)),
        }
    }
    if holders.is_empty() {
        return Ok(());
    }
    // Entries of users whose own record no longer names the repo.
    access::clear_repo_permission_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid)
        .await
        .map_err(|e| e.context(GrantsLeft))
}

/// [`repo::set_conf_over`] with every field of the general form kept as
/// stored except what `change` sets.
async fn set_conf(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current: RepoConfig,
    etag: &str,
    change: impl FnOnce(&mut ConfPatch),
) -> anyhow::Result<Cas> {
    let mut patch = ConfPatch {
        description: current.description.clone(),
        owner: current.owner.clone(),
        visibility: current.visibility,
        archived: current.archived,
        is_template: current.is_template,
    };
    change(&mut patch);
    Ok(repo::set_conf_over(ctx, resolved, current, Some(etag), patch).await?.0)
}

/// `grants_dropped` is whether a move that was to drop the grants did.
fn audit_detail(plan: &Plan, item: &PlanItem, grants_dropped: bool) -> String {
    let mut detail = format!("plan={}", plan.digest);
    match &plan.action {
        BatchAction::SetVisibility(v) => {
            let _ = write!(detail, " visibility={v}");
        }
        BatchAction::Move { drop_grants, .. } => {
            // Before the name: `to=` and what follows it is read back as the
            // repo's new name (`gitquarry fsck`).
            if *drop_grants {
                let _ = write!(detail, " grants={}", if grants_dropped { "dropped" } else { "left" });
            }
            if let Some(target) = &item.target_full_name {
                let _ = write!(detail, " to={target}");
            }
        }
        BatchAction::Grant { username, permission } => {
            let _ = write!(detail, " user={username} permission={}", permission_slug(*permission));
        }
        BatchAction::Revoke { username } => {
            let _ = write!(detail, " user={username}");
        }
        BatchAction::Archive | BatchAction::Unarchive | BatchAction::SoftDelete | BatchAction::Restore => {}
    }
    detail
}

fn digest(action: &BatchAction, owner: Option<&OwnerRef>, grants: &Grants, items: &[PlanItem]) -> String {
    let mut hasher = Sha256::new();
    // Each field is length-prefixed so no two different plans can
    // concatenate to the same bytes.
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    field(DIGEST_DOMAIN.as_bytes());
    field(action.slug().as_bytes());
    match action {
        BatchAction::SetVisibility(v) => field(v.to_string().as_bytes()),
        BatchAction::Move { namespace, drop_grants } => {
            field(namespace.as_bytes());
            field(if *drop_grants { b"drop_grants" } else { b"keep_grants" });
        }
        BatchAction::Grant { username, permission } => {
            field(username.as_bytes());
            field(permission_slug(*permission).as_bytes());
        }
        BatchAction::Revoke { username } => field(username.as_bytes()),
        BatchAction::Archive | BatchAction::Unarchive | BatchAction::SoftDelete | BatchAction::Restore => field(b""),
    }
    // The account behind the name, which may have gone to another one since.
    if let Grants::Of { user_uid, .. } = grants {
        field(user_uid.as_str().as_bytes());
    }
    match owner {
        Some(OwnerRef::User(uid)) => {
            field(b"user");
            field(uid.as_str().as_bytes());
        }
        Some(OwnerRef::Group(uid)) => {
            field(b"group");
            field(uid.as_str().as_bytes());
        }
        None => field(b""),
    }
    field(&(items.len() as u64).to_le_bytes());
    for item in items {
        field(item.uid.as_str().as_bytes());
        field(item.config_etag.as_bytes());
        field(item.target_full_name.as_deref().unwrap_or("").as_bytes());
        // Whose access the reviewed plan takes away.
        field(&(item.drops_grants_of.len() as u64).to_le_bytes());
        for username in &item.drops_grants_of {
            field(username.as_bytes());
        }
    }
    hasher.finalize().iter().fold(String::with_capacity(64), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}
