//! Changing a stored token without making a new secret.
//!
//! A secret may already be copied somewhere its owner doesn't know of, so an
//! edit that gives it more than it has is told apart from one that doesn't:
//! [`edit`] writes the first only for a caller that has confirmed who asks.

use super::{
    ADMIN_DEFAULT_LIFETIME_DAYS, GrantError, Lifetime, LifetimeError, RenewalError, ceiling, check_grant, expiry_after,
    extended_expires_at, lifetime_for,
};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{ApiGrant, Permission, PersonalAccessToken};
use crate::auth::token_permissions::Permissions;
use crate::storage::Cas;
use crate::storage::audit::format_unix_secs;
use crate::storage::uid::Uid;
use anyhow::Result;
use gitquarry_wire::time::unix_secs;
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// What to change; what is left out stays as it is. The kind of a token is
/// not here: a git token never becomes an API one, nor the reverse.
#[derive(Debug, Default)]
pub struct Edit {
    pub label: Option<String>,
    /// Every repo the token is to name, instead of those it names now.
    pub repos: Option<BTreeMap<Uid, Permission>>,
    /// Every permission it is to have, and where.
    pub permissions: Option<Permissions>,
    /// The path lists of the repos named here, an empty one opening the whole
    /// repo. A repo that isn't here keeps its own.
    pub paths: BTreeMap<Uid, BTreeSet<String>>,
    /// Counted from now, as for a new token.
    pub lifetime: Option<Lifetime>,
}

/// Why [`plan_edit`] refuses an [`Edit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// An expired token is never brought back, whatever the edit asks.
    Expired,
    /// Permissions or paths for a git token, which has neither.
    GitToken,
    /// Holds why `access::validate_pat_label` refused it.
    Label(String),
    /// Holds why `validate::validate_tree_path` refused it.
    Path(String),
    Grant(GrantError),
    Expiry(RenewalError),
    /// More than `max` days from now, or no expiry, for a token that
    /// administers the instance.
    AdminLifetime {
        max: u32,
    },
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::Expired => write!(f, "this token has expired, and an expired token can't be edited"),
            EditError::GitToken => write!(f, "a git token has no scopes or paths"),
            EditError::Label(why) | EditError::Path(why) => f.write_str(why),
            EditError::Grant(refused) => refused.fmt(f),
            EditError::Expiry(refused) => refused.fmt(f),
            EditError::AdminLifetime { max } => write!(
                f,
                "an edit gives a token that administers the instance at most {max} days from now"
            ),
        }
    }
}

impl std::error::Error for EditError {}

impl From<LifetimeError> for EditError {
    fn from(refused: LifetimeError) -> Self {
        EditError::Expiry(RenewalError::Lifetime(refused))
    }
}

/// A token before and after an [`Edit`], written or not.
#[derive(Debug)]
pub struct Edited {
    pub before: PersonalAccessToken,
    pub after: PersonalAccessToken,
}

impl Edited {
    pub fn is_change(&self) -> bool {
        let (before, after) = (&self.before, &self.after);
        before.label != after.label || self.changes_reach() || before.expires_at != after.expires_at
    }

    fn changes_reach(&self) -> bool {
        let (before, after) = (&self.before, &self.after);
        let grant = |token: &PersonalAccessToken| token.api.as_ref().map(|grant| grant.translated().into_owned());
        before.scopes != after.scopes || before.namespaces != after.namespaces || grant(before) != grant(after)
    }

    /// Whether whoever holds the secret gets anything they didn't have: a
    /// scope, a repo, a higher ceiling, a path, or more time.
    pub fn widens(&self) -> bool {
        self.widens_reach() || lasts_longer(self.after.expires_at.as_deref(), self.before.expires_at.as_deref())
    }

    fn widens_reach(&self) -> bool {
        !covers(&self.before, &self.after)
    }

    /// Each thing that changes, as `what: before -> after`, for the audit
    /// trail and an operator's terminal. Repos go by uid, which no rename
    /// changes.
    pub fn changes(&self) -> Vec<String> {
        let (before, after) = (&self.before, &self.after);
        let mut changes = Vec::new();
        if before.label != after.label {
            changes.push(format!("label: {:?} -> {:?}", before.label, after.label));
        }
        let (had, has) = (scopes(before), scopes(after));
        if had != has {
            changes.push(format!("scopes: {had} -> {has}"));
        }
        let repos: BTreeSet<_> = before.scopes.keys().chain(after.scopes.keys()).collect();
        for repo in repos {
            let (had, has) = (repo_access(before, repo), repo_access(after, repo));
            if had != has {
                changes.push(format!("repo {repo}: {had} -> {has}"));
            }
        }
        if before.expires_at != after.expires_at {
            let stamp = |token: &PersonalAccessToken| token.expires_at.clone().unwrap_or_else(|| "never".to_string());
            changes.push(format!("expires_at: {} -> {}", stamp(before), stamp(after)));
        }
        if before.renewable_until != after.renewable_until {
            let cut = |token: &PersonalAccessToken| token.renewable_until.clone().unwrap_or_else(|| "any".to_string());
            changes.push(format!("renewable_until: {} -> {}", cut(before), cut(after)));
        }
        changes
    }

    /// The `detail` of the `pat.edit` entry every surface writes.
    pub fn audit_detail(&self) -> String {
        format!(
            "token={} owner={} widened={} {}",
            self.after.uid,
            self.after.owner_uid,
            self.widens(),
            self.changes().join("; ")
        )
    }
}

/// Empty for a git token.
fn scopes(token: &PersonalAccessToken) -> String {
    token.api.as_ref().map(ApiGrant::described).unwrap_or_default()
}

/// `None` when the whole repo is open to the token.
fn paths<'a>(token: &'a PersonalAccessToken, repo: &Uid) -> Option<&'a BTreeSet<String>> {
    token.api.as_ref().and_then(|grant| grant.paths.get(repo))
}

fn repo_access(token: &PersonalAccessToken, repo: &Uid) -> String {
    let Some(ceiling) = token.scopes.get(repo) else {
        return "none".to_string();
    };
    let ceiling = format!("{ceiling:?}").to_lowercase();
    match paths(token, repo) {
        Some(paths) => format!("{ceiling} in {paths:?}"),
        None => ceiling,
    }
}

/// `None` is a token that never expires.
fn lasts_longer(expiry: Option<&str>, than: Option<&str>) -> bool {
    match (expiry, than) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(expiry), Some(than)) => expiry > than,
    }
}

/// Whether `path` is `prefix` or under it, by whole segments: `src/api`
/// covers `src/api/v1.rs`, never `src/apis`.
pub(crate) fn path_covers(prefix: &str, path: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether `inner` reaches nothing `outer` doesn't: both are of the same kind,
/// every permission of `inner` is one of `outer`, in every place, and every repo
/// and namespace it names is one `outer` names, at no lower a ceiling and with
/// no path left out. Expiry is not looked at.
///
/// The one answer to that question, for an edit that would widen a token and
/// for a token that renews another.
pub fn covers(outer: &PersonalAccessToken, inner: &PersonalAccessToken) -> bool {
    let permitted = match (&outer.api, &inner.api) {
        (None, None) => true,
        (Some(outer), Some(inner)) => outer.permits_all_of(inner),
        (Some(_), None) | (None, Some(_)) => false,
    };
    permitted && covers_repos(outer, inner) && covers_namespaces(outer, inner)
}

fn covers_namespaces(outer: &PersonalAccessToken, inner: &PersonalAccessToken) -> bool {
    inner
        .namespaces
        .iter()
        .all(|(namespace, ceiling)| outer.namespaces.get(namespace) >= Some(ceiling))
}

fn covers_repos(outer: &PersonalAccessToken, inner: &PersonalAccessToken) -> bool {
    inner.scopes.iter().all(|(repo, ceiling)| {
        let within = outer.scopes.get(repo).is_some_and(|most| most >= ceiling);
        within
            && paths(outer, repo).is_none_or(|allowed| {
                paths(inner, repo).is_some_and(|paths| {
                    paths
                        .iter()
                        .all(|path| allowed.iter().any(|prefix| path_covers(prefix, path)))
                })
            })
    })
}

fn administers(token: &PersonalAccessToken) -> bool {
    token.api.as_ref().is_some_and(ApiGrant::administers_instance)
}

/// What `change` makes of `token` now, writing nothing.
///
/// What a new token couldn't be given, an edited one can't either. More time
/// is held to the operator's limits on a renewal, while less only has to be a
/// lifetime the operator allows, and becomes the most the token can be renewed
/// for ([`PersonalAccessToken::renewable_until`]), or it would undo the cut by
/// itself. More than that lifts it. A token that gets more reach
/// can't outlive a new one: without an expiry, or with one past the operator
/// maximum, it needs a new expiry in the same edit. One that gets its first
/// instance administration scope lives [`ADMIN_DEFAULT_LIFETIME_DAYS`] from
/// now at most, and one that has such a scope is extended no further: unlike
/// a new token, whose secret nobody has yet, not even when more is asked for.
///
/// # Errors
///
/// [`EditError`] as above.
pub fn plan_edit(ctx: &AppContext, token: PersonalAccessToken, change: &Edit) -> Result<Edited, EditError> {
    if access::has_expired(&token) {
        return Err(EditError::Expired);
    }
    let mut after = token.clone();
    if let Some(label) = &change.label {
        access::validate_pat_label(label).map_err(|e| EditError::Label(e.to_string()))?;
        after.label.clone_from(label);
    }
    if let Some(repos) = &change.repos {
        after.scopes.clone_from(repos);
    }
    match after.api.as_mut() {
        Some(grant) => change_grant(grant, &after.scopes, change)?,
        None if change.permissions.is_some() || !change.paths.is_empty() => return Err(EditError::GitToken),
        None => {}
    }
    let mut edited = Edited { before: token, after };
    // A token stored under older rules can still be renamed.
    if edited.changes_reach() {
        check_grant(&edited.after.scopes, edited.after.api.as_ref()).map_err(|e| {
            e.downcast::<GrantError>()
                .map_or_else(|e| EditError::Path(e.to_string()), EditError::Grant)
        })?;
    }
    edited.after.expires_at = new_expiry(ctx, &edited, change.lifetime)?;
    edited.after.renewable_until = new_cut(&edited, change.lifetime);
    if edited.is_change() {
        edited.after.updated_at = Some(format_unix_secs(unix_secs()));
    }
    Ok(edited)
}

fn change_grant(grant: &mut ApiGrant, repos: &BTreeMap<Uid, Permission>, change: &Edit) -> Result<(), EditError> {
    *grant = match change.permissions.clone() {
        Some(Permissions {
            levels,
            create_in,
            packages_in,
            groups,
            adds_created,
        }) => ApiGrant {
            scopes: BTreeSet::new(),
            permissions: levels,
            paths: std::mem::take(&mut grant.paths),
            create_in,
            packages_in,
            groups,
            adds_created,
        },
        None => grant.translated().into_owned(),
    };
    grant.paths.retain(|repo, _| repos.contains_key(repo));
    for (repo, paths) in &change.paths {
        if !repos.contains_key(repo) {
            return Err(EditError::Grant(GrantError::PathRepoNotNamed));
        }
        if paths.is_empty() {
            grant.paths.remove(repo);
        } else {
            grant.paths.insert(repo.clone(), paths.clone());
        }
    }
    Ok(())
}

/// [`PersonalAccessToken::renewable_until`] with the expiry the token has after
/// the edit. One cut short only because of what the token is now given isn't
/// a cut anybody asked for.
fn new_cut(edited: &Edited, asked: Option<Lifetime>) -> Option<String> {
    let Edited { before, after } = edited;
    let expiry = after.expires_at.as_deref();
    if asked.is_some() && lasts_longer(before.expires_at.as_deref(), expiry) {
        return after.expires_at.clone();
    }
    let cut = before.renewable_until.as_deref();
    cut.filter(|cut| !lasts_longer(expiry, Some(cut))).map(str::to_string)
}

fn new_expiry(ctx: &AppContext, edited: &Edited, asked: Option<Lifetime>) -> Result<Option<String>, EditError> {
    let Edited { before, after } = edited;
    let max = ctx.api_limits.max_token_lifetime_days();
    let current = before.expires_at.as_deref();
    let admin_days = ADMIN_DEFAULT_LIFETIME_DAYS.min(ceiling(max));
    let becomes_admin = administers(after) && !administers(before);
    let expiry = match asked {
        Some(asked) => {
            let days = lifetime_for(ctx, after.api.as_ref(), asked).days(max)?;
            let wanted = days.map(expiry_after);
            let gives_more = becomes_admin || lasts_longer(wanted.as_deref(), current);
            if administers(after) && gives_more && days.is_none_or(|days| days > admin_days) {
                return Err(EditError::AdminLifetime { max: admin_days });
            }
            if days.is_some() && lasts_longer(wanted.as_deref(), current) {
                Some(extended_expires_at(ctx, before, days).map_err(EditError::Expiry)?)
            } else {
                wanted
            }
        }
        None if becomes_admin => {
            let longest = expiry_after(admin_days);
            if lasts_longer(current, Some(&longest)) {
                Some(longest)
            } else {
                before.expires_at.clone()
            }
        }
        None => before.expires_at.clone(),
    };
    let longest = expiry_after(ceiling(max));
    if max.is_some() && edited.widens_reach() && lasts_longer(expiry.as_deref(), Some(&longest)) {
        return Err(LifetimeError::ExpiryRequired { max: ceiling(max) }.into());
    }
    Ok(expiry)
}

/// Whether [`edit`] may give the token more than it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Widening {
    Refused,
    /// The caller has confirmed that whoever asks is the token's owner, or
    /// the operator.
    Confirmed,
}

/// How [`edit`] ended. Nothing is written unless it is
/// [`EditOutcome::Edited`], and not even then if nothing changes.
#[derive(Debug)]
pub enum EditOutcome {
    /// To be audited, if [`Edited::is_change`].
    Edited(Box<Edited>),
    /// It would give the token more, with [`Widening::Refused`].
    Widens(Box<Edited>),
    Refused(EditError),
    /// `owner_uid` has no such token.
    Gone,
    /// Every attempt lost its race with another write to the token.
    Conflict,
}

/// Applies `change` to the token `token_uid` of `owner_uid`, which is stored by
/// permissions from then on if it is an API one. The secret stays the same, and
/// every request made with it is judged by the new terms as soon as it would
/// have been refused by a revocation.
///
/// Read-modify-write under the token's etag, retried on a lost race: whether
/// it widens, and whether it has expired, is decided on the very record the
/// write replaces, and a token revoked meanwhile is never written back.
///
/// # Errors
///
/// Storage or decryption failures; the outcomes a caller answers differently
/// are [`EditOutcome`] variants.
pub async fn edit(
    ctx: &AppContext,
    owner_uid: &Uid,
    token_uid: &str,
    change: &Edit,
    widening: Widening,
) -> Result<EditOutcome> {
    const MAX_ATTEMPTS: u32 = 5;
    let backend = ctx.backend();
    for attempt in 1..=MAX_ATTEMPTS {
        let (Some(token), etag) = PersonalAccessToken::get(backend.as_ref(), &ctx.cipher, token_uid).await? else {
            return Ok(EditOutcome::Gone);
        };
        if &token.owner_uid != owner_uid {
            return Ok(EditOutcome::Gone);
        }
        let edited = match plan_edit(ctx, token, change) {
            Ok(edited) => Box::new(edited),
            Err(refused) => return Ok(EditOutcome::Refused(refused)),
        };
        if widening == Widening::Refused && edited.widens() {
            return Ok(EditOutcome::Widens(edited));
        }
        if !edited.is_change() {
            return Ok(EditOutcome::Edited(edited));
        }
        access::admit_form(backend.as_ref(), &ctx.cipher, &edited.after).await?;
        // Before the write, as `add_created_repos` counts on: the token could
        // otherwise name a repo it made again, right after losing it.
        for repo in edited.before.scopes.keys() {
            if !edited.after.scopes.contains_key(repo) {
                access::forget_created_repo(backend.as_ref(), &ctx.cipher, &edited.before.uid, repo).await?;
            }
        }
        match edited.after.put(backend.as_ref(), &ctx.cipher, etag.as_deref()).await? {
            Cas::Ok => return Ok(EditOutcome::Edited(edited)),
            Cas::Conflict => crate::storage::cas_retry_backoff(attempt).await,
        }
    }
    Ok(EditOutcome::Conflict)
}
