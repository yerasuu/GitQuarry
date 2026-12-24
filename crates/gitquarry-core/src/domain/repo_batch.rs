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
//! it exists. Purge is not an action here on purpose: a
//! [`BatchAction`] is something its opposite undoes, and purge isn't. The
//! bulk purge lives in the operator CLI (`gitquarry repos purge`, in
//! `gitquarry-domain`'s `commands::repos::purge`), which adds what makes it
//! safe there: only soft-deleted repos past their grace window unless asked
//! otherwise, an explicit acknowledgement on top of the digest, at most
//! [`MAX_BATCH_ITEMS`] repos, each wiped only at its planned etag by
//! [`repo::purge_over`], and audit entries around every wipe.

use crate::app::{AppContext, ResolvedRepo};
use crate::domain::repo::{self, ConfPatch};
use crate::domain::repo_select::{self, RepoRow, Selector};
use crate::storage::entities::{OwnerRef, RepoConfig, Visibility};
use crate::storage::uid::Uid;
use crate::storage::{self, Cas};
use crate::validate;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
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
    Move {
        namespace: String,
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
        }
    }
}

/// One repo the plan will write.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanItem {
    pub uid: Uid,
    pub full_name: String,
    /// The write is a CAS on this etag; anything newer is a conflict.
    pub config_etag: String,
    /// Destination full name, for [`BatchAction::Move`] only.
    pub target_full_name: Option<String>,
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
            Self::DigestMismatch { .. } => f.write_str("the repos changed since the plan was made; plan again"),
            Self::Storage(e) => write!(f, "{e:#}"),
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
/// exist, [`BatchError::TooManyItems`] past [`MAX_BATCH_ITEMS`], and
/// [`BatchError::Storage`] when the selection can't be read in full.
pub async fn plan(ctx: &AppContext, selector: &Selector, action: &BatchAction) -> Result<Plan, BatchError> {
    let owner = match action {
        BatchAction::Move { namespace } => Some(
            repo::resolve_owner_ref(ctx, namespace)
                .await?
                .ok_or_else(|| BatchError::NamespaceNotFound(namespace.clone()))?,
        ),
        _ => None,
    };
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let mut targets = HashSet::new();
    for row in repo_select::select(ctx, selector).await? {
        match decide(ctx, action, &row, &mut targets).await? {
            Ok(target_full_name) => items.push(PlanItem {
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
    let digest = digest(action, owner.as_ref(), &items);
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
/// moved and is reported as failed for its names included
/// ([`repo::MoveUnsettled`]).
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
            Err(e) => repo::MoveUnsettled::of(e).map(repo::MoveUnsettled::audit_note),
        };
        let outcome = applied.unwrap_or_else(|e| ItemOutcome::Failed(format!("{e:#}")));
        if let Some(note) = audit_note {
            storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                &audit_action,
                &item.full_name,
                Some(audit_detail(&plan, item) + &note),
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
        BatchAction::Archive | BatchAction::Unarchive | BatchAction::SetVisibility(_) => Ok(None),
        BatchAction::Move { namespace } => return move_target(ctx, namespace, &row.full_name, targets).await,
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
            let (Some(target), Some(owner)) = (&item.target_full_name, &plan.owner) else {
                anyhow::bail!("move plan item without a destination");
            };
            match repo::rename_over(
                ctx,
                &resolved,
                &item.full_name,
                target,
                owner.clone(),
                current.display_name,
                etag,
            )
            .await
            {
                Ok(Some(cas)) => cas,
                Ok(None) => return Ok(ItemOutcome::TargetTaken),
                Err(e) if repo::MoveOverQuota::of(&e).is_some() => return Ok(ItemOutcome::OverQuota),
                Err(e) => return Err(e),
            }
        }
    };
    Ok(match cas {
        Cas::Ok => ItemOutcome::Applied,
        Cas::Conflict => ItemOutcome::Conflict,
    })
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

fn audit_detail(plan: &Plan, item: &PlanItem) -> String {
    let mut detail = format!("plan={}", plan.digest);
    match (&plan.action, &item.target_full_name) {
        (BatchAction::SetVisibility(v), _) => {
            let _ = write!(detail, " visibility={v}");
        }
        (BatchAction::Move { .. }, Some(target)) => {
            let _ = write!(detail, " to={target}");
        }
        _ => {}
    }
    detail
}

fn digest(action: &BatchAction, owner: Option<&OwnerRef>, items: &[PlanItem]) -> String {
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
        BatchAction::Move { namespace } => field(namespace.as_bytes()),
        _ => field(b""),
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
    }
    hasher.finalize().iter().fold(String::with_capacity(64), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}
