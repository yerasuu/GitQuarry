//! Data migration 1: folds a bucket's pre-[`Group::members`] membership —
//! `owners` and `teams`, still readable as
//! [`Group::legacy_owners`]/[`Group::legacy_teams`] — into the direct member
//! map, and fills the `user-group` index those groups never wrote.
//!
//! Nothing is broken before it runs: [`Group::role_of`] still honors both
//! legacy fields, so access keeps working exactly as it did. What doesn't
//! work is everything that reads `members` as the whole truth — the member
//! table on a group's page, and "the groups I belong to" (`/_groups`, the
//! repos dashboard's group tab, a group offered as a subgroup's parent),
//! which reads the index rather than scanning every group in the bucket.
//!
//! The one non-obvious step is a team scoped to a *subset* of the group's
//! repos (`Team::repos: Some(..)`): folding it into a group-wide role would
//! silently hand its members that tier on every other repo in the group too.
//! Those become explicit per-repo grants on each member's own `User::repos`
//! instead — the same thing a repo's settings tab writes, and the only
//! lossless home for "this tier, on these repos, for this person". A repo
//! moved out of the group since gets none: the team stopped reaching it then,
//! because a group only answers for repos in its own namespace.
//!
//! Idempotent, as every migration here must be (see [`super`]): a group with
//! no legacy fields left is skipped, an index entry that already exists is a
//! no-op write, and a per-repo grant is only ever *raised*, so re-running
//! after an interrupted pass can't undo anything. The one grant a pass lowers is
//! its own, when the membership behind it went away while it ran.

use super::{Mode, Outcome};
use crate::auth::access;
use crate::auth::entities::{Group, Permission};
use crate::crypto::Cipher;
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, cas_retry_backoff, settings};
use anyhow::{Result, bail};
use gitquarry_wire::without_contents;
use std::sync::Arc;
use tracing::{info, warn};

const TAKE_BACK_ATTEMPTS: u32 = 8;

pub async fn run(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, mode: Mode) -> Result<Outcome> {
    let names = access::list_group_names(backend.as_ref()).await?;
    let (groups, unreadable) = super::read_every(names, |name| async move {
        access::get_group(backend.as_ref(), cipher, &name).await
    })
    .await;
    let mut legacy_groups = 0usize;
    let mut grants = 0usize;
    let mut missing_index = 0usize;
    let mut incomplete = unreadable;

    for group in &groups {
        let members = group.effective_members();
        let has_legacy = !group.legacy_owners.is_empty() || !group.legacy_teams.is_empty();
        if has_legacy {
            legacy_groups += 1;
        }
        for member_uid in members.keys() {
            let indexed = access::list_user_group_uids(backend.as_ref(), member_uid).await?;
            if !indexed.contains(&group.uid) {
                missing_index += 1;
                if mode == Mode::Apply
                    && let Err(e) = access::index_user_group(backend.as_ref(), cipher, member_uid, &group.uid).await
                {
                    warn!(group = %group.uid, user = %member_uid, error = %without_contents(&e), "couldn't index a member");
                    incomplete += 1;
                }
            }
        }
        let mut ungranted = 0usize;
        let mut raised = Vec::new();
        for (user_uid, repo_uid, perm) in scoped_team_grants(group) {
            match has_left(backend.as_ref(), cipher, group, &repo_uid).await {
                Ok(false) => {}
                Ok(true) => {
                    info!(group = %group.uid, user = %user_uid, repo = %repo_uid, "a scoped team's repo left its group, no grant made");
                    continue;
                }
                Err(e) => {
                    warn!(group = %group.uid, user = %user_uid, repo = %repo_uid, error = %without_contents(&e), "couldn't tell whether a scoped team's repo is still in its group, no grant made");
                    ungranted += 1;
                    continue;
                }
            }
            grants += 1;
            match grant_repo_permission(backend, cipher, &user_uid, &repo_uid, perm, &mode).await {
                Ok(Grant::Unneeded) => {}
                Ok(Grant::Raised { previous }) => raised.push(Raised {
                    user_uid,
                    repo_uid,
                    given: perm,
                    previous,
                }),
                Ok(Grant::Lost) => ungranted += 1,
                Err(e) => {
                    warn!(group = %group.uid, user = %user_uid, repo = %repo_uid, error = %without_contents(&e), "a scoped team's grant can't be made");
                    ungranted += 1;
                }
            }
        }
        incomplete += ungranted;
        // Folding clears `legacy_teams`, the only record of a grant that still
        // has to be made: the next pass would find nothing left to do.
        if !has_legacy || mode == Mode::Report {
            continue;
        }
        if ungranted > 0 {
            incomplete += take_back_outdated(backend.as_ref(), cipher, &group.name, raised).await;
            continue;
        }
        match fold_members(backend, cipher, group).await {
            Ok(true) => {}
            Ok(false) => {
                incomplete += 1 + take_back_outdated(backend.as_ref(), cipher, &group.name, raised).await;
            }
            // Not fatal even when the bucket refuses writes: the legacy fields
            // go on granting what they did, and a bucket already migrated
            // starts in that state too.
            Err(e) => {
                warn!(group = %group.uid, error = %without_contents(&e), "couldn't fold a group's owners and teams into its members");
                incomplete += 1;
            }
        }
    }

    let summary = format!(
        "{} group(s) checked -- {legacy_groups} with pre-members owners/teams, {grants} scoped-team grant(s), \
         {missing_index} missing user-group index pointer(s)",
        groups.len()
    );
    Ok(Outcome {
        summary,
        changed: legacy_groups + grants + missing_index,
        incomplete,
    })
}

/// Rewrites one group with its legacy membership folded in. `false` if a
/// concurrent edit won the CAS, or changed the teams since `group` was listed —
/// the group's legacy fields are then still intact and still granting, so the
/// caller reports it as incomplete and the next pass picks it up. So if the group
/// was deleted, and with it the reason for the grants just made.
///
/// Re-reads the group instead of writing the copy the caller already has:
/// the listing that produced it is a bulk read with no etag, and folding is
/// a pure function of whatever the current record says.
///
/// # Errors
///
/// The group can't be read again, or can't be written.
async fn fold_members(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, group: &Group) -> Result<bool> {
    let (fresh, etag) = access::get_group(backend.as_ref(), cipher, &group.name).await?;
    let Some(mut fresh) = fresh else {
        return Ok(false);
    };
    if fresh.legacy_owners.is_empty() && fresh.legacy_teams.is_empty() {
        return Ok(true);
    }
    // The scoped teams' grants were made from `group`: clearing teams that
    // aren't those would drop the only record of a grant nobody made.
    if fresh.legacy_teams != group.legacy_teams {
        warn!(group = %group.uid, "a group's teams changed while they were being migrated, left for the next pass");
        return Ok(false);
    }
    fresh.members = fresh.effective_members();
    fresh.legacy_owners.clear();
    fresh.legacy_teams.clear();
    Ok(matches!(
        access::put_group(backend.as_ref(), cipher, &fresh, etag.as_deref()).await?,
        Cas::Ok
    ))
}

/// A grant this pass wrote, and what it replaced.
struct Raised {
    user_uid: Uid,
    repo_uid: Uid,
    given: Permission,
    previous: Option<Permission>,
}

/// Puts back what each of `raised` replaced, unless a scoped team of the group as
/// it is now still gives it: whoever was removed meanwhile would keep the access
/// for good. Another instance's pass may count on the others.
///
/// Returns how many may still be there without a reason, each logged for the
/// operator: nothing else would remove them.
async fn take_back_outdated(backend: &dyn Backend, cipher: &Cipher, group: &str, raised: Vec<Raised>) -> usize {
    let fresh = match access::get_group(backend, cipher, group).await {
        Ok((fresh, _etag)) => fresh,
        Err(e) => {
            for Raised { user_uid, repo_uid, .. } in &raised {
                warn!(group, user = %user_uid, repo = %repo_uid, error = %without_contents(&e), "couldn't tell whether a grant just made is still due, review it");
            }
            return raised.len();
        }
    };
    // Folded by another instance, from the grants it found in place.
    if fresh
        .as_ref()
        .is_some_and(|group| group.legacy_owners.is_empty() && group.legacy_teams.is_empty())
    {
        return 0;
    }
    let current = fresh.as_ref().map(scoped_team_grants).unwrap_or_default();
    let mut left = 0;
    // Last first: two teams may have raised one grant in turn.
    for grant in raised.into_iter().rev() {
        let is_current = current
            .iter()
            .any(|(user, repo, perm)| (user, repo, perm) == (&grant.user_uid, &grant.repo_uid, &grant.given));
        if !is_current && let Err(e) = take_back(backend, cipher, &grant).await {
            warn!(group, user = %grant.user_uid, repo = %grant.repo_uid, error = %without_contents(&e), "a grant whose group membership ended during the migration is still there, remove it");
            left += 1;
        }
    }
    left
}

/// One changed since is left alone: whoever changed it decided what it should be.
///
/// # Errors
///
/// The bucket failed, or the user's record kept changing.
async fn take_back(backend: &dyn Backend, cipher: &Cipher, grant: &Raised) -> Result<()> {
    let Raised {
        user_uid,
        repo_uid,
        given,
        previous,
    } = grant;
    for attempt in 1..=TAKE_BACK_ATTEMPTS {
        let Some(user) = access::resolve_user_uid(backend, cipher, user_uid).await? else {
            return Ok(());
        };
        let (stored, etag) = access::get_user(backend, cipher, &user.username).await?;
        let Some(mut stored) = stored.filter(|user| user.repos.get(repo_uid) == Some(given)) else {
            return Ok(());
        };
        match previous {
            Some(previous) => stored.repos.insert(repo_uid.clone(), *previous),
            None => stored.repos.remove(repo_uid),
        };
        if access::put_user(backend, cipher, &stored, etag.as_deref()).await? == Cas::Ok {
            if previous.is_none() {
                access::remove_repo_permission_index(backend, cipher, repo_uid, user_uid).await;
            }
            info!(user = %user_uid, repo = %repo_uid, "took back a grant whose group membership ended meanwhile");
            return Ok(());
        }
        cas_retry_backoff(attempt).await;
    }
    bail!("the user's record kept changing for {TAKE_BACK_ATTEMPTS} attempts")
}

/// The `(user, repo, tier)` triples a group's subset-scoped legacy teams
/// grant. A team with `repos: None` covered the whole group and is already
/// folded into the member map by [`Group::effective_members`], so it produces
/// nothing here.
pub fn scoped_team_grants(group: &Group) -> Vec<(Uid, Uid, Permission)> {
    let mut out = Vec::new();
    for team in &group.legacy_teams {
        let Some(repos) = &team.repos else { continue };
        for member in &team.members {
            for repo_uid in repos {
                out.push((member.clone(), repo_uid.clone(), team.permission));
            }
        }
    }
    out
}

/// Whether the repo is known to be outside `group`, where its teams grant
/// nothing. A repo whose config is missing, or has no name in it, is not known
/// to be: it opens for nobody meanwhile, and folding the group drops the only
/// record of the grant it needs once the config is put back.
///
/// # Errors
///
/// The config can't be read. The repo may have left, so no grant can be made.
async fn has_left(backend: &dyn Backend, cipher: &Cipher, group: &Group, repo_uid: &Uid) -> Result<bool> {
    let Some((config, _etag)) = settings::find_repo_config(backend, repo_uid.as_str(), cipher).await? else {
        return Ok(false);
    };
    if config.full_name.is_empty() {
        return Ok(false);
    }
    let namespace = config
        .full_name
        .rsplit_once('/')
        .map_or("", |(namespace, _slug)| namespace);
    Ok(!access::ancestor_group_names(namespace).contains(&group.name))
}

/// What became of one user's grant.
enum Grant {
    Raised {
        previous: Option<Permission>,
    },
    /// They have as much already, or are gone, or nothing is to be written.
    Unneeded,
    /// A concurrent edit to the user won the CAS.
    Lost,
}

/// Raises `user_uid`'s explicit grant on `repo_uid` to at least `perm`, never
/// lowering one they already hold: this migration only ever preserves
/// access, so a user separately granted `Maintainer` on a repo their old team
/// saw as `Reporter` keeps the higher tier. That's also what makes it safe to
/// re-run.
///
/// [`Mode::Report`] writes nothing, but fails on the same unreadable records.
///
/// # Errors
///
/// The user, or what the groups above the repo already give them, can't be read,
/// or the user can't be written. No grant is made.
async fn grant_repo_permission(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    user_uid: &Uid,
    repo_uid: &Uid,
    perm: Permission,
    mode: &Mode,
) -> Result<Grant> {
    let Some(user) = access::resolve_user_uid(backend.as_ref(), cipher, user_uid).await? else {
        // A team member whose account is gone: nothing to grant, and the
        // group rewrite drops the orphaned uid anyway.
        return Ok(Grant::Unneeded);
    };
    let (stored, etag) = access::get_user(backend.as_ref(), cipher, &user.username).await?;
    let Some(mut stored) = stored else {
        return Ok(Grant::Unneeded);
    };
    if stored.repos.get(repo_uid).copied() >= Some(perm) {
        return Ok(Grant::Unneeded);
    }
    // An explicit grant wins over the group chain's, even a higher one, so
    // writing this would take access away from who already has more.
    if inherited(backend.as_ref(), cipher, user_uid, repo_uid).await? >= Some(perm) {
        return Ok(Grant::Unneeded);
    }
    if *mode == Mode::Report {
        return Ok(Grant::Unneeded);
    }
    let previous = stored.repos.insert(repo_uid.clone(), perm);
    if !matches!(
        access::put_user(backend.as_ref(), cipher, &stored, etag.as_deref()).await?,
        Cas::Ok
    ) {
        return Ok(Grant::Lost);
    }
    access::add_repo_permission_index(backend.as_ref(), cipher, repo_uid, user_uid).await;
    Ok(Grant::Raised { previous })
}

/// The highest group-wide tier `user_uid` holds on `repo_uid` through the
/// groups of its namespace ([`access::groups_over`]). `None` also for a repo with no config.
async fn inherited(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
    repo_uid: &Uid,
) -> Result<Option<Permission>> {
    let Some((config, _etag)) = settings::find_repo_config(backend, repo_uid.as_str(), cipher).await? else {
        return Ok(None);
    };
    let Some((namespace, _slug)) = config.full_name.rsplit_once('/') else {
        return Ok(None);
    };
    let chain = access::ancestor_group_chain(backend, cipher, namespace).await?;
    let over = access::groups_over(&chain, &config.full_name, Some(&config));
    Ok(over.iter().filter_map(|group| group.role_of(user_uid)).max())
}
