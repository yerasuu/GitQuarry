//! How many repos one account may have: `max_repos_per_account` in
//! `gitquarry.toml`, no limit unless an operator sets one.
//!
//! An account is a user, or a top-level group with all its subgroups, and it is
//! charged for every repo under its name, whoever made it. Only an instance
//! admin makes top-level groups, while a group's owners make subgroups freely,
//! so a subgroup with a count of its own would let them go past any limit.
//! Repos with no namespace count together, as one more account.
//!
//! The claims in the repo-name index are what is counted, as no repo is made
//! without one. A soft-deleted repo keeps its claim until it is purged, and so
//! counts: it still takes room in the bucket, and bringing it back adds nothing.
//!
//! A claim alone doesn't tell a creation under way from one that was cut, so
//! each one is written down in [`UNDER_WAY`] before it starts. That record is
//! only changed by compare-and-swap, over a count made after reading it: of two
//! creations at once, in this process or in another over the same bucket, one
//! sees the other or loses the swap and counts again. The limit is therefore
//! exact, unless a creation takes longer than [`ABANDONED_AFTER`] or a process
//! that has no limit set, an operator's command included, creates meanwhile.

use crate::app::AppContext;
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, cas_retry_backoff, settings};
use anyhow::{Result, bail};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;

/// One object per account with the creations it has under way.
const UNDER_WAY: Collection = Collection::new(".conf/index/repo-creations").without_history();

/// What a repo with no namespace counts under. No namespace starts with `-`
/// (`validate::sanitize_path`).
const NO_NAMESPACE: &str = "-";

/// When a creation that was never crossed out stops counting: its process died.
/// Far longer than the copy of the largest repo takes, since one that outlives
/// this could let another past the limit.
const ABANDONED_AFTER: u64 = 24 * 60 * 60;

tokio::task_local! {
    static IS_ADMIN: bool;
}

/// Runs `make`, which creates or moves a repo, without the limit if whoever
/// asked for it `is_admin`. What runs outside of this is held to the limit, so a
/// caller that forgets refuses an admin and lets nobody else through. It doesn't
/// reach into a task that `make` spawns.
pub async fn exempt_if<T>(is_admin: bool, make: impl Future<Output = T>) -> T {
    IS_ADMIN.scope(is_admin, make).await
}

/// The account has as many repos as it may; nothing was created or moved.
/// `Display` is the [`gitquarry_i18n::Locale::DEFAULT`] sentence.
#[derive(Debug)]
pub struct TooManyRepos {
    pub account: String,
    pub limit: u32,
}

impl TooManyRepos {
    pub fn message(&self, locale: gitquarry_i18n::Locale) -> String {
        gitquarry_i18n::shared::repo::too_many_repos(locale, &self.account, self.limit)
    }
}

impl std::fmt::Display for TooManyRepos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message(gitquarry_i18n::Locale::DEFAULT))
    }
}

impl std::error::Error for TooManyRepos {}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Creation {
    full_name: String,
    since: u64,
}

/// By an id of its own, because two instances may be creating the same name.
type Creations = BTreeMap<Uid, Creation>;

/// The account that a repo called `full_name` counts for.
pub(crate) fn account_of(full_name: &str) -> &str {
    full_name.split_once('/').map_or(NO_NAMESPACE, |(account, _)| account)
}

fn limit(ctx: &AppContext) -> Option<u32> {
    let is_admin = IS_ADMIN.try_with(|is_admin| *is_admin).unwrap_or(false);
    ctx.max_repos_per_account.map(u32::from).filter(|_| !is_admin)
}

/// Whether a repo called `full_name` could be created now, for a dry run:
/// nothing is kept for it.
///
/// # Errors
///
/// [`TooManyRepos`], or the account's repos couldn't be counted.
pub(crate) async fn check(ctx: &AppContext, full_name: &str) -> Result<()> {
    let Some(limit) = limit(ctx) else {
        return Ok(());
    };
    let backend = ctx.latest_backend();
    let (creations, _etag) = under_way(ctx, backend.as_ref(), account_of(full_name)).await?;
    require_room(ctx, backend.as_ref(), &creations, full_name, limit).await
}

/// Runs `make`, which gives the account of `full_name` a repo it didn't have,
/// if it has room for one more, and counts it from before `make` starts. Pinned
/// by the caller, because a whole creation held in line by each future around it
/// overflows the stack of a debug build.
///
/// # Errors
///
/// [`TooManyRepos`] or a failure to count, with `make` never run, or its own.
pub(crate) async fn within<T>(
    ctx: &AppContext,
    full_name: &str,
    make: Pin<Box<impl Future<Output = Result<T>>>>,
) -> Result<T> {
    let Some(limit) = limit(ctx) else {
        return make.await;
    };
    let id = write_down(ctx, full_name, limit).await?;
    let made = make.await;
    // The repo has its claim and its config by now, or never will.
    if let Err(e) = cross_out(ctx, account_of(full_name), &id).await {
        tracing::warn!(target: "gitquarry::repo", full_name, error = %without_contents(&e),
            "couldn't cross out a finished repo creation, which may count against the limit for a day");
    }
    made
}

/// The creations `account` has under way, without the abandoned ones, and the
/// etag to write them back at.
async fn under_way(ctx: &AppContext, backend: &dyn Backend, account: &str) -> Result<(Creations, Option<String>)> {
    let (mut creations, etag) = UNDER_WAY
        .get_or_default::<Creations>(backend, &ctx.cipher, account)
        .await?;
    let now = unix_secs();
    creations.retain(|_, creation| now.saturating_sub(creation.since) < ABANDONED_AFTER);
    Ok((creations, etag))
}

/// Attempts to swap an account's record. Creations of this process take turns,
/// so what it loses to is another instance, or a creation that ended.
const MAX_ATTEMPTS: u32 = 10;

async fn write_down(ctx: &AppContext, full_name: &str, limit: u32) -> Result<Uid> {
    let account = account_of(full_name);
    let _turn = ctx.locks.lock(&format!("repo-quota/{account}")).await;
    let id = Uid::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let backend = ctx.latest_backend();
        // Before the claims are listed: a creation that ends in between is then
        // in both, never in neither.
        let (mut creations, etag) = under_way(ctx, backend.as_ref(), account).await?;
        require_room(ctx, backend.as_ref(), &creations, full_name, limit).await?;
        let creation = Creation {
            full_name: full_name.to_string(),
            since: unix_secs(),
        };
        creations.insert(id.clone(), creation);
        let stored = UNDER_WAY
            .put(backend.as_ref(), &ctx.cipher, account, &creations, etag.as_deref())
            .await?;
        match stored {
            Cas::Ok => return Ok(id),
            Cas::Conflict => cas_retry_backoff(attempt).await,
        }
    }
    bail!("too many repos are being created in {account} at once, try again")
}

async fn cross_out(ctx: &AppContext, account: &str, id: &Uid) -> Result<()> {
    let _turn = ctx.locks.lock(&format!("repo-quota/{account}")).await;
    for attempt in 1..=MAX_ATTEMPTS {
        let backend = ctx.latest_backend();
        let (mut creations, etag) = under_way(ctx, backend.as_ref(), account).await?;
        if creations.remove(id).is_none() {
            return Ok(());
        }
        let stored = UNDER_WAY
            .put(backend.as_ref(), &ctx.cipher, account, &creations, etag.as_deref())
            .await?;
        match stored {
            Cas::Ok => return Ok(()),
            Cas::Conflict => cas_retry_backoff(attempt).await,
        }
    }
    bail!("the creations under way in {account} kept changing")
}

/// [`TooManyRepos`] unless the account of `full_name` has fewer than `limit`
/// repos besides that one, `creations` included.
async fn require_room(
    ctx: &AppContext,
    backend: &dyn Backend,
    creations: &Creations,
    full_name: &str,
    limit: u32,
) -> Result<()> {
    let account = account_of(full_name);
    let most = usize::try_from(limit).unwrap_or(usize::MAX);
    let under_way: BTreeSet<&str> = creations
        .values()
        .map(|creation| creation.full_name.as_str())
        .filter(|name| *name != full_name)
        .collect();
    let mut claimed = settings::claimed_repo_names(backend).await?;
    claimed.retain(|name| account_of(name) == account && name != full_name && !under_way.contains(name.as_str()));
    if under_way.len() + claimed.len() < most {
        return Ok(());
    }
    // A claim may be left of a creation that was cut or of a move. Telling takes
    // two reads each, so only an account about to be refused pays for it.
    let mut taken = under_way.len();
    for name in &claimed {
        if taken >= most {
            break;
        }
        if settings::claim_has_repo(backend, &ctx.cipher, name).await? {
            taken += 1;
        }
    }
    if taken >= most {
        let account = account.to_string();
        return Err(TooManyRepos { account, limit }.into());
    }
    Ok(())
}
