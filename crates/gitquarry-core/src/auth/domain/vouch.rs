//! An operator's word for the accounts from before their creation was recorded.
//!
//! What was written by name alone is theirs only if they had the name by then
//! ([`gitquarry_wire::authorship`]), which nothing tells of such an account. An
//! operator who knows may say since when ([`User::vouched_since`]), within what
//! the bucket still shows of whoever had the name before ([`Evidence`]). It is
//! kept apart from [`User::created_at`], so a date later than the true one gives
//! fewer rights and never makes what is theirs somebody else's, which would let
//! them approve their own merge requests.

use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::User;
use crate::domain::repo_select::{self, RepoRow, Selector};
use crate::storage::entities::OwnerRef;
use crate::storage::{Cas, audit};
use anyhow::{Result, bail, ensure};
use gitquarry_wire::time::{format_unix_secs, now_stamp};
use std::collections::HashMap;

/// What the bucket tells of who has had the names of accounts.
#[derive(Debug)]
pub struct Evidence {
    /// The last entry of the trail that says a name was given or left, by name.
    changes: HashMap<String, NameChange>,
    /// When the last damaged entry of the trail is from, which could be of any name.
    damaged: Option<String>,
    trail_starts: Option<String>,
    repos: Vec<RepoRow>,
}

#[derive(Debug)]
struct NameChange {
    at: String,
    /// Whether it is of an account created, rather than of a name left.
    created: bool,
    what: String,
}

/// The first moment an account may be vouched for since: until then the name was,
/// or may have been, somebody else's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earliest {
    /// As [`format_unix_secs`] writes it.
    pub at: String,
    /// What the bucket has from then, for the operator to read.
    pub why: String,
}

impl Evidence {
    /// Reads the whole audit trail and the config of every repo. Of the
    /// accounts it is asked about later, [`vouch`] needs the record as it was
    /// before this.
    ///
    /// # Errors
    ///
    /// The trail or a repo can't be read, so somebody could be missed; only a
    /// damaged entry of the trail is held against every name instead.
    pub async fn gather(ctx: &AppContext) -> Result<Self> {
        let mut changes: HashMap<String, NameChange> = HashMap::new();
        let (mut damaged, mut trail_starts) = (None, None);
        audit::visit_all(ctx.latest_backend().as_ref(), &ctx.cipher, |at, entry| {
            trail_starts = Some(at.clone());
            let Some(entry) = entry else {
                damaged.get_or_insert(at);
                return;
            };
            let what = match entry.action.as_str() {
                "user.add_user" => "an account of this name was created",
                "user.delete_user" => "an account of this name was deleted",
                "user.unconfirmed" => "an account of this name may have been created",
                action if action.starts_with("group.") => "a group had this name",
                _ => return,
            };
            changes
                .entry(entry.target.trim().to_string())
                .or_insert_with(|| NameChange {
                    at,
                    created: entry.action == "user.add_user",
                    what: format!("{what} ({} in the audit trail)", entry.action),
                });
        })
        .await?;
        Ok(Evidence {
            changes,
            damaged,
            trail_starts,
            repos: repo_select::select(ctx, &Selector::default()).await?,
        })
    }

    /// When the oldest entry of the audit trail is from: who had a name before is
    /// for the operator to know. `None` for an empty trail.
    pub fn trail_starts(&self) -> Option<&str> {
        self.trail_starts.as_deref()
    }

    /// `None` if the bucket shows nobody else with the name of `user`, which is no
    /// proof that there was nobody.
    pub fn earliest(&self, user: &User) -> Option<Earliest> {
        let change = self.changes.get(user.username.trim()).map(|change| Earliest {
            at: change.at.clone(),
            why: change.what.clone(),
        });
        let damaged = self.damaged.as_ref().map(|at| Earliest {
            at: at.clone(),
            why: "an entry of the audit trail can't be read".to_string(),
        });
        let repos = self.others_repos(user).filter_map(|repo| {
            Some(Earliest {
                at: format_unix_secs(repo.created_at?),
                why: format!("{} was made then, and it is somebody else's", repo.full_name),
            })
        });
        // The first of two from the same moment, which says more.
        repos
            .chain(damaged)
            .chain(change)
            .max_by(|one, other| one.at.cmp(&other.at))
    }

    /// When the audit trail says `user` was created, if nothing in the bucket
    /// speaks against it.
    pub fn creation(&self, user: &User) -> Option<&str> {
        let change = self.changes.get(user.username.trim()).filter(|change| change.created)?;
        let contested = self.others_undated_repos(user).next().is_some()
            || self.earliest(user).is_some_and(|earliest| earliest.at != change.at);
        (!contested).then_some(change.at.as_str())
    }

    /// The repos in the namespace of `user` that are somebody else's and don't
    /// say when they were made: the name has changed hands, and when isn't known.
    pub fn others_undated_repos<'a>(&'a self, user: &'a User) -> impl Iterator<Item = &'a str> {
        self.others_repos(user)
            .filter(|repo| repo.created_at.is_none())
            .map(|repo| repo.full_name.as_str())
    }

    /// The repos with no owner on record that `user` would own if vouched for
    /// since `since`, in seconds of the Unix epoch.
    pub fn repos_gained<'a>(&'a self, user: &'a User, since: u64) -> impl Iterator<Item = &'a str> {
        self.repos_under(user)
            .filter(move |repo| recorded_owner(repo).is_none() && repo.created_at.is_some_and(|made| since < made))
            .map(|repo| repo.full_name.as_str())
    }

    fn others_repos<'a>(&'a self, user: &'a User) -> impl Iterator<Item = &'a RepoRow> {
        self.repos_under(user)
            .filter(|repo| recorded_owner(repo).is_some_and(|owner| *owner != OwnerRef::User(user.uid.clone())))
    }

    fn repos_under<'a>(&'a self, user: &'a User) -> impl Iterator<Item = &'a RepoRow> {
        self.repos.iter().filter(|repo| {
            let namespace = repo.full_name.rsplit_once('/').map(|(namespace, _)| namespace);
            namespace == Some(user.username.as_str())
        })
    }
}

fn recorded_owner(repo: &RepoRow) -> Option<&OwnerRef> {
    let owner = repo.owner.as_ref();
    owner.filter(|(OwnerRef::User(uid) | OwnerRef::Group(uid))| !uid.is_empty())
}

/// Whether `user` may be vouched for since `since`, in seconds of the Unix epoch.
///
/// # Errors
///
/// Why not: the account has its creation date or is vouched for already, or the
/// date is yet to come or before [`Evidence::earliest`].
pub fn check(user: &User, since: u64, evidence: &Evidence) -> Result<()> {
    let name = &user.username;
    if let Some(created_at) = &user.created_at {
        bail!("'{name}' is known to be from {created_at}, which is never changed");
    }
    if let Some(vouched) = &user.vouched_since {
        bail!("'{name}' is already vouched for since {vouched}: take that back first");
    }
    let since = format_unix_secs(since);
    ensure!(since <= now_stamp(), "{since} is yet to come");
    if let Some(Earliest { at, why }) = evidence.earliest(user)
        && since < at
    {
        bail!(
            "'{name}' can't be vouched for since {since}, as the name may have been somebody else's until {at}: {why}"
        );
    }
    Ok(())
}

/// Vouches for `user`, whose record was read at `etag` before `evidence` was
/// gathered, once [`check`] has nothing against it. [`Cas::Conflict`] if the
/// account has changed since, or is another one by now.
///
/// # Errors
///
/// Those of [`check`], or the bucket failed.
pub async fn vouch(ctx: &AppContext, mut user: User, etag: &str, since: u64, evidence: &Evidence) -> Result<Cas> {
    check(&user, since, evidence)?;
    user.vouched_since = Some(format_unix_secs(since));
    access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, Some(etag)).await
}

/// Takes back what [`vouch`] gave `user`, whose record was read at `etag`. Whoever
/// was let in to a confidential issue meanwhile stays, as the issue names them.
/// [`Cas::Conflict`] as there.
///
/// # Errors
///
/// Nobody vouched for the account, or the bucket failed.
pub async fn withdraw(ctx: &AppContext, mut user: User, etag: &str) -> Result<Cas> {
    ensure!(
        user.vouched_since.take().is_some(),
        "nobody vouched for '{}'",
        user.username
    );
    access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, Some(etag)).await
}
