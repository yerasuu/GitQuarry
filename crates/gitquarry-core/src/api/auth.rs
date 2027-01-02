//! `Authorization: Bearer` for `/_api/v1`.
//!
//! The credential is a local personal access token (`gqpat_…`,
//! [`PersonalAccessToken`]) minted for the API, with `ApiGrant` permissions and
//! optional per-repo path lists (decision #144); a git-smart-HTTP token is
//! refused here as git refuses an API one. Federation's own tokens are
//! federation's API, and a session cookie is never accepted, so a browser
//! tab can't be driven into this API by a cross-site request.
//!
//! [`ApiPrincipal::ceiling`] is the one place a token's own limit on a repo
//! is asked for, and [`ApiPrincipal::permission_on`] always takes the minimum of
//! it and the owner's live permission, so no scope can raise what the owner
//! has.

use super::error::{ApiError, ErrorCode};
use super::token_version::VersionSlot;
use super::{idempotency, limits};
use crate::app::{AppContext, REQUEST_BACKEND, ResolvedRepo};
use crate::auth::access;
use crate::auth::domain::pat::path_covers;
use crate::auth::entities::{Group, Permission, PersonalAccessToken, User};
use crate::auth::token_permissions::{CreateIn, Level, Place, Reach, Subject, Within};
use crate::mirror::{Protection, RefActor};
use crate::storage::entities::{OwnerRef, RepoConfig};
use crate::storage::remote::{AccessLost, WriteGuard};
use crate::storage::uid::Uid;
use crate::validate;
use anyhow::Result;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{Method, header};
use std::collections::BTreeSet;
use std::sync::Arc;

/// `gqpat_` and 40 lowercase hex, as `access::generate_secret` mints them.
pub(crate) fn well_formed_secret(secret: &str) -> bool {
    secret
        .strip_prefix("gqpat_")
        .is_some_and(|hex| hex.len() == 40 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The bearer secret, or why there is none. The scheme is matched without
/// regard to case (RFC 7235 section 2.1).
fn bearer_secret(parts: &Parts) -> Result<&str, ApiError> {
    let missing = || {
        ApiError::new(ErrorCode::Unauthenticated, "this endpoint needs a bearer token")
            .with_hint("send `Authorization: Bearer <token>` with an API access token")
    };
    let value = parts
        .headers
        .get(header::AUTHORIZATION)
        .ok_or_else(missing)?
        .to_str()
        .map_err(|_| invalid_token())?;
    let (scheme, secret) = value.split_once(' ').ok_or_else(missing)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(missing());
    }
    Ok(secret.trim())
}

fn invalid_token() -> ApiError {
    ApiError::new(ErrorCode::InvalidToken, "the bearer token is not valid")
        .with_hint("check that it is an API token, not a git one, copied whole and not expired or revoked")
}

/// Which part of a repo a permission is asked for. Each is capped by its own
/// permissions, so a token that files issues need not push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    /// The repo itself: that it is there, what it is called and its settings.
    Repo,
    Contents,
    /// Its branches and tags as names: making and deleting them. Apart from
    /// [`Self::Contents`], whose write moves a branch and never deletes one.
    Refs,
    /// Its rules: the default branch, topics, template, LFS limit, protections,
    /// signatures and reviewers. Apart from [`Self::Repo`], whose permission only
    /// closes a repo, while whoever writes here can take a protection off.
    Rules,
    /// Its tracker's labels, states, priorities, kinds and board columns. Apart
    /// from [`Self::Tracker`], whose write files issues and never says what they
    /// can be.
    TrackerSettings,
    /// Its webhooks. With the level, as whoever only lists them has to be a
    /// maintainer there too, and a write has to ask again for write.
    Webhooks(Level),
    /// Who was given access to it. With the level, as [`Self::Webhooks`].
    Members(Level),
    MergeRequests,
    /// Landing a merge request. Apart from [`Self::MergeRequests`], where
    /// writing reaches the tier merging asks for.
    Merge,
    Releases,
    Tracker,
}

/// The highest tier `reach` allows in `area`. Whoever may change a repo's
/// settings writes to it as `Owner`, not `Developer`, so that it is the
/// token's ceiling on the repo ([`PersonalAccessToken::scopes`]) that decides
/// there, as in what a protected branch asks for. The tracker has no such
/// tier.
fn tier(reach: &Reach, area: Area) -> Option<Permission> {
    let runs = reach.holds(Subject::Settings, Level::Write);
    let writer = if runs { Permission::Owner } else { Permission::Developer };
    match area {
        Area::Repo if runs => Some(Permission::Owner),
        Area::Repo | Area::Contents => read_or(reach, Subject::Contents, writer),
        Area::Refs => reach.holds(Subject::Refs, Level::Write).then_some(writer),
        Area::Rules => reach.holds(Subject::Rules, Level::Write).then_some(Permission::Owner),
        Area::TrackerSettings => reach
            .holds(Subject::TrackerSettings, Level::Write)
            .then_some(Permission::Maintainer),
        Area::Webhooks(level) => reach.holds(Subject::Webhooks, level).then_some(Permission::Maintainer),
        Area::Members(level) => reach.holds(Subject::Members, level).then_some(Permission::Maintainer),
        Area::MergeRequests => read_or(reach, Subject::MergeRequests, writer),
        Area::Merge => reach.holds(Subject::Merge, Level::Write).then_some(writer),
        Area::Releases => read_or(reach, Subject::Releases, writer),
        Area::Tracker => read_or(reach, Subject::Issues, Permission::Developer),
    }
}

/// `writer` with write on `subject`, `Reporter` with read alone.
fn read_or(reach: &Reach, subject: Subject, writer: Permission) -> Option<Permission> {
    if reach.holds(subject, Level::Write) {
        Some(writer)
    } else {
        reach.holds(subject, Level::Read).then_some(Permission::Reporter)
    }
}

/// Who a `/_api/v1` request acts as: a live API token and its live owner.
/// Never carries the secret, and nothing here logs it.
///
/// Nothing here applies the owner's global-admin bypass: a token is held by
/// an agent, and an admin's token gets only what its permissions and repos
/// say. The instance administration ones reach users, groups and tokens
/// ([`Self::may`]), never a repo.
#[derive(Debug, Clone)]
pub struct ApiPrincipal {
    user: User,
    /// Shared with the principal of each read of a batch it runs.
    token: Arc<PersonalAccessToken>,
    /// What `token` holds. Always read from it, by [`Self::new`].
    reach: Arc<Reach>,
    request_id: Option<String>,
    version: VersionSlot,
}

impl ApiPrincipal {
    /// `None` for a git token.
    fn new(user: User, token: PersonalAccessToken, request_id: Option<String>) -> Option<Self> {
        let reach = Reach::from(token.api.as_ref()?);
        Some(ApiPrincipal {
            user,
            token: Arc::new(token),
            reach: Arc::new(reach),
            request_id,
            version: VersionSlot::default(),
        })
    }

    /// This principal for another request of the same batch.
    fn without_request_id(&self) -> Self {
        ApiPrincipal {
            user: self.user.clone(),
            token: Arc::clone(&self.token),
            reach: Arc::clone(&self.reach),
            request_id: None,
            version: VersionSlot::default(),
        }
    }

    /// The principal of the token `uid` for a request it opened earlier, by the
    /// backend in scope; `None` unless it is a live API token of `user`. A uid is
    /// no credential: only for one that core itself handed out.
    ///
    /// # Errors
    ///
    /// The token can't be read.
    pub(crate) async fn of_token(ctx: &AppContext, uid: &Uid, user: User) -> Result<Option<Self>> {
        let token = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, uid.as_str()).await?;
        Ok(token
            .filter(|token| token.owner_uid == user.uid && !access::has_expired(token))
            .and_then(|token| ApiPrincipal::new(user, token, None)))
    }

    pub fn user(&self) -> &User {
        &self.user
    }

    pub fn token(&self) -> &PersonalAccessToken {
        &self.token
    }

    /// Who moves a ref for this request, held to the token's ceiling on the repo.
    pub(super) fn ref_actor(&self) -> RefActor {
        RefActor::api_token(&self.user.username, &self.token)
    }

    /// The request's `Idempotency-Key`, the id the token's own audit trail
    /// (`storage::token_audit`) files its events under. `None` without one,
    /// or with one [`super::write::WriteRequest`] refuses.
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }

    /// The most this token allows in `area` on `repo_uid` by itself,
    /// ignoring what its owner can do: the lower of its ceiling on the repo
    /// ([`access::token_ceiling`]) and what its permissions allow there. `None`
    /// if the token neither names the repo nor has a place holding it, or holds
    /// no permission in `area`. Reads nothing for a token without places.
    ///
    /// # Errors
    ///
    /// Storage failures reading where the repo is.
    pub async fn ceiling(&self, ctx: &AppContext, area: Area, repo_uid: &Uid) -> Result<Option<Permission>> {
        let Some(tier) = tier(&self.reach, area) else {
            return Ok(None);
        };
        let repo = access::token_ceiling(ctx.backend().as_ref(), &ctx.cipher, &self.token, repo_uid).await?;
        Ok(repo.map(|repo| tier.min(repo)))
    }

    /// The most this token's permissions allow in `area` on any repo, before
    /// its ceiling on one applies; `None` without one in `area`. Never enough
    /// by itself to act on a repo.
    pub fn scope_ceiling(&self, area: Area) -> Option<Permission> {
        tier(&self.reach, area)
    }

    /// The most this token's permission on packages allows, before where it is
    /// held applies; `None` without one. Never enough by itself to act on a
    /// package: that takes [`Self::packages_ceiling_in`].
    pub fn packages_ceiling(&self) -> Option<Permission> {
        // What pushing to the namespace's repos takes and what cloning them
        // does, the tiers `gitquarry-artifacts` asks core for when it
        // publishes and downloads.
        read_or(&self.reach, Subject::Packages, Permission::Developer)
    }

    /// The most this token allows over the packages of `namespace` by itself;
    /// `None` without a permission on packages, or with one held elsewhere. Not
    /// tied to the repos the token names: a package belongs to a user or group.
    /// The caller still needs the owner's own permission over the namespace, and
    /// acts on the lower of the two.
    ///
    /// # Errors
    ///
    /// Storage failures reading the group or those it is inside.
    pub async fn packages_ceiling_in(&self, ctx: &AppContext, namespace: &OwnerRef) -> Result<Option<Permission>> {
        let Some(places) = self.reach.packages_in() else {
            return Ok(None);
        };
        let within = access::is_place_within(ctx.backend().as_ref(), &ctx.cipher, places, namespace).await?;
        Ok(self.packages_ceiling().filter(|_| within))
    }

    /// [`Self::packages_ceiling_in`] the last group of `chain`, which is its whole
    /// `access::ancestor_group_chain`. Reads nothing.
    pub fn packages_ceiling_over(&self, chain: &[Group]) -> Option<Permission> {
        let is_within = match (self.reach.packages_in()?, chain.last()) {
            (Within::Own, group) => group.is_some(),
            (Within::Listed(places), Some(group)) => access::linked_groups(chain, &group.uid)
                .iter()
                .any(|group| places.contains(&group.uid)),
            (Within::Listed(_), None) => false,
        };
        self.packages_ceiling().filter(|_| is_within)
    }

    /// What this request may do in `area` on the repo: the owner's current
    /// permission on `full_name`, capped by [`Self::ceiling`] on `repo_uid`.
    /// The caller passes both because a token names repos by uid and
    /// permissions are granted by name; they must be the same repo.
    ///
    /// # Errors
    ///
    /// Storage failures reading where the repo is or the owner's grants.
    pub async fn permission_on(
        &self,
        ctx: &AppContext,
        area: Area,
        repo_uid: &Uid,
        full_name: &str,
    ) -> Result<Option<Permission>> {
        let Some(ceiling) = self.ceiling(ctx, area, repo_uid).await? else {
            return Ok(None);
        };
        let owner =
            access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, &self.user, full_name).await?;
        Ok(owner.map(|p| p.min(ceiling)))
    }

    /// [`Self::permission_on`] for the repo `repo_uid` whose `config` has just been
    /// read, asking for nothing but that and the groups in its name.
    ///
    /// # Errors
    ///
    /// As [`Self::permission_on`].
    pub(super) async fn permission_by_config(
        &self,
        ctx: &AppContext,
        area: Area,
        repo_uid: &Uid,
        config: &RepoConfig,
    ) -> Result<Option<Permission>> {
        let Some(ceiling) = self.ceiling(ctx, area, repo_uid).await? else {
            return Ok(None);
        };
        let backend = ctx.backend();
        let held = access::permission_by_config(
            backend.as_ref(),
            &ctx.cipher,
            &self.user,
            &config.full_name,
            repo_uid,
            Some(config),
        );
        Ok(held.await?.map(|p| p.min(ceiling)))
    }

    /// Whether the token may have anything to do with the repo `repo_uid`, as far as
    /// can be told without reading it.
    pub(super) fn may_reach(&self, area: Area, repo_uid: &Uid) -> bool {
        self.scope_ceiling(area).is_some()
            && (!self.token.namespaces.is_empty() || self.token.scopes.contains_key(repo_uid))
    }

    /// [`Self::permission_on`], as the gate an endpoint puts before acting:
    /// the permission when it reaches `needed`. A repo the request can't
    /// even read is `not_found`, as a private repo is to a stranger, so a
    /// token can't probe which repos exist; one it can read but not act on
    /// this way is `forbidden`.
    ///
    /// # Errors
    ///
    /// `not_found` or `forbidden` as above, `internal` on storage failures.
    pub async fn require(
        &self,
        ctx: &AppContext,
        area: Area,
        repo_uid: &Uid,
        full_name: &str,
        needed: Permission,
    ) -> Result<Permission, ApiError> {
        let permission = self
            .permission_on(ctx, area, repo_uid, full_name)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        enough(permission, needed)
    }

    /// Whether the token opens `path` in `repo_uid`, as [`Self::require_path`]
    /// asks; never for one that isn't a tree path.
    fn opens_path(&self, repo_uid: &Uid, path: &str) -> bool {
        self.token.api.is_some()
            && validate::validate_tree_path(path).is_ok()
            && self
                .confined_to(repo_uid)
                .is_none_or(|allowed| allowed.iter().any(|prefix| path_covers(prefix, path)))
    }

    /// The paths of `repo_uid` the token is confined to, wherever the repo is now;
    /// `None` when it opens all of the repo, or none of it.
    pub fn confined_to(&self, repo_uid: &Uid) -> Option<&BTreeSet<String>> {
        self.token.api.as_ref().and_then(|grant| grant.paths.get(repo_uid))
    }

    /// Checks that `path` (a tree path in `repo_uid`, `""` for the root) is
    /// inside the token's path list for that repo, if it has one, also when a
    /// place of the token's holds the repo. A listed
    /// path covers itself and everything under it, matched by whole
    /// segments: `src/api` covers `src/api/v1.rs`, never `src/apis`. With a
    /// list, the root is outside it, since listing it would show the names
    /// of the subtrees the token is kept out of.
    ///
    /// # Errors
    ///
    /// `invalid_parameter` for a path `validate::validate_tree_path`
    /// rejects; `forbidden` for a path outside the list.
    pub fn require_path(&self, repo_uid: &Uid, path: &str) -> Result<(), ApiError> {
        validate::validate_tree_path(path).map_err(|e| ApiError::new(ErrorCode::InvalidParameter, e.to_string()))?;
        if self.opens_path(repo_uid, path) {
            Ok(())
        } else {
            Err(ApiError::new(
                ErrorCode::Forbidden,
                "this token is confined to other paths in this repo",
            )
            .with_hint("ask for a path under one of the token's paths, listed by whoami"))
        }
    }

    /// [`Self::require_path`] for what a path list can't narrow. `spans` says what
    /// that is, as in `a release spans`.
    ///
    /// # Errors
    ///
    /// `forbidden` for a token confined to paths there.
    pub fn require_whole_repo(&self, repo_uid: &Uid, spans: &str) -> Result<(), ApiError> {
        if self.opens_path(repo_uid, "") {
            return Ok(());
        }
        Err(ApiError::new(
            ErrorCode::Forbidden,
            format!("this token is confined to paths in this repo, and {spans} all of it"),
        )
        .with_hint("use a token without a path list for this repo"))
    }

    /// Whether the token holds `subject` at `level`. One of the instance's
    /// counts only while the token's owner is an instance admin, right now.
    ///
    /// Says nothing of where: on a repo, ask [`Self::permission_on`], and on
    /// a group, [`Self::may_on_group`].
    pub fn may(&self, subject: Subject, level: Level) -> bool {
        self.reach.holds(subject, level) && (subject.place() != Place::Instance || self.user.is_admin)
    }

    /// Whether the token holds its permission on groups, at `level`, over the
    /// last group of `chain`, which is its whole `access::ancestor_group_chain`.
    /// Whether its owner sees or runs that group is still to be asked.
    pub fn may_on_group(&self, level: Level, chain: &[Group]) -> bool {
        self.may(Subject::Groups, level) && self.reach.is_over_group(chain)
    }

    /// The groups [`Self::may_on_group`] is about; `None` for none.
    pub fn groups(&self) -> Option<&Within> {
        self.reach.groups()
    }

    /// Where the token makes repos, `None` for nowhere. Whether its owner may
    /// make them there is still to be asked.
    pub fn create_in(&self) -> Option<&CreateIn> {
        self.reach.create_in()
    }

    /// Whether the token may name, by itself, the repos it made.
    pub fn adds_created(&self) -> bool {
        self.reach.adds_created()
    }

    /// This principal, for [`super::batch`] to hand each of its reads.
    pub(super) fn delegate(&self) -> Delegated {
        Delegated(Arc::new(self.without_request_id()))
    }

    /// This principal by the token and the account stored now, past every
    /// cache: what authenticated a request before its body arrived may have
    /// been taken away since, and the sender decides how long that takes.
    ///
    /// # Errors
    ///
    /// `invalid_token` when the token was revoked or expired, or its owner
    /// deleted, `internal` on storage failures.
    pub async fn as_stored_now(&self, ctx: &AppContext) -> Result<ApiPrincipal, ApiError> {
        let mut principal = REQUEST_BACKEND
            .scope(ctx.latest_backend(), self.reread(ctx))
            .await
            .map_err(|e| ApiError::internal(&e))?
            .ok_or_else(invalid_token)?;
        // Not in `reread`: the guards that use it can only refuse what this
        // principal was let do, never allow more.
        principal.version = self.version.clone();
        principal.version.set(&principal.user, &principal.token);
        Ok(principal)
    }

    /// [`Self::as_stored_now`] by the backend in scope; `None` for a principal
    /// that is one no longer.
    async fn reread(&self, ctx: &AppContext) -> Result<Option<ApiPrincipal>> {
        let backend = ctx.backend();
        // The account first: its tokens lose the creation of repos in any namespace
        // before it is made an instance admin, so a token read before the account
        // could have the one and the account the other.
        let (user, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, &self.user.username).await?;
        let token = access::reread_pat(backend.as_ref(), &ctx.cipher, &self.token.uid, &self.token.token_hash).await?;
        Ok(token
            // Not whoever has taken the name since.
            .zip(user.filter(|user| user.uid == self.user.uid))
            .and_then(|(token, user)| ApiPrincipal::new(user, token, self.request_id.clone())))
    }

    /// `resolved` for a write of this request that lands in `area` and touches `paths`
    /// (`""` for the whole repo): each publication asks again whether the request may
    /// make it, at [`Permission::Developer`], at [`Permission::Maintainer`] in
    /// [`Area::TrackerSettings`], [`Area::Webhooks`] and [`Area::Members`], or at
    /// [`Permission::Owner`] in [`Area::Rules`], whose only ref is the default branch.
    /// What it needs packed and uploaded first can take hours.
    pub(super) fn guarded(
        &self,
        ctx: &Arc<AppContext>,
        resolved: &ResolvedRepo,
        area: Area,
        paths: Vec<String>,
    ) -> ResolvedRepo {
        let (ctx, uid) = (Arc::clone(ctx), resolved.uid.clone());
        let principal = Arc::new(self.clone());
        let paths: Arc<[String]> = paths.into();
        let guard = WriteGuard::new(move || {
            let (ctx, uid, principal, paths) = (
                Arc::clone(&ctx),
                uid.clone(),
                Arc::clone(&principal),
                Arc::clone(&paths),
            );
            let latest = ctx.latest_backend();
            REQUEST_BACKEND.scope(
                latest,
                async move { principal.check_write(&ctx, area, &uid, &paths).await },
            )
        });
        ResolvedRepo {
            uid: resolved.uid.clone(),
            remote: resolved.remote.clone().guarded_by(guard),
        }
    }

    /// A guard that this request may still change the settings `area` covers of
    /// the repo `uid`, which takes `needed` over the whole repo, archived or not.
    pub(super) fn settings_guard(
        &self,
        ctx: &Arc<AppContext>,
        area: Area,
        uid: &Uid,
        needed: Permission,
    ) -> WriteGuard {
        let (ctx, asked) = (Arc::clone(ctx), Arc::new((self.clone(), uid.clone())));
        WriteGuard::new(move || {
            let (ctx, asked) = (Arc::clone(&ctx), Arc::clone(&asked));
            REQUEST_BACKEND.scope(ctx.latest_backend(), async move {
                let (principal, uid) = asked.as_ref();
                let whole_repo = [String::new()];
                let checked = principal.check_repo(&ctx, area, uid, &whole_repo, needed);
                checked.await.map(drop)
            })
        })
    }

    /// A guard that this request's token and account still are live, and then
    /// that `allowed` holds for them as they are stored now.
    pub(super) fn account_guard<F>(
        &self,
        ctx: &Arc<AppContext>,
        allowed: impl Fn(Arc<AppContext>, ApiPrincipal) -> F + Send + Sync + 'static,
    ) -> WriteGuard
    where
        F: Future<Output = Result<bool, ApiError>> + Send + 'static,
    {
        let asked = Arc::new((Arc::clone(ctx), self.clone(), allowed));
        WriteGuard::new(move || {
            let asked = Arc::clone(&asked);
            let latest = asked.0.latest_backend();
            REQUEST_BACKEND.scope(latest, async move {
                let (ctx, principal, allowed) = asked.as_ref();
                let principal = principal.reread(ctx).await?.ok_or(AccessLost::Credential)?;
                match allowed(Arc::clone(ctx), principal).await {
                    Ok(true) => Ok(()),
                    Err(e) if e.code() == ErrorCode::Internal => Err(AccessLost::Unchecked.into()),
                    // What can't be seen any more is refused as an error.
                    Ok(false) | Err(ApiError { .. }) => Err(AccessLost::Permission.into()),
                }
            })
        })
    }

    /// Whether this principal can do all that `before`, the same one read
    /// earlier, could, and no more.
    pub(super) fn is_as_able_as(&self, before: &ApiPrincipal) -> bool {
        let (now, then) = (&self.token, &before.token);
        self.user.is_admin == before.user.is_admin
            && now.api == then.api
            && now.scopes == then.scopes
            && now.namespaces == then.namespaces
            && now.expires_at == then.expires_at
            && now.renewable_until == then.renewable_until
    }

    async fn check_write(&self, ctx: &AppContext, area: Area, uid: &Uid, paths: &[String]) -> Result<()> {
        let needed = match area {
            Area::Rules => Permission::Owner,
            Area::TrackerSettings | Area::Webhooks(_) | Area::Members(_) => Permission::Maintainer,
            Area::Repo
            | Area::Contents
            | Area::Refs
            | Area::MergeRequests
            | Area::Merge
            | Area::Releases
            | Area::Tracker => Permission::Developer,
        };
        let (_, config) = self.check_repo(ctx, area, uid, paths, needed).await?;
        if config.archived {
            return Err(AccessLost::Archived.into());
        }
        Ok(())
    }

    /// This principal and the config of the repo `uid`, by the backend in scope,
    /// if the request still has `needed` in `area` and may touch `paths`.
    ///
    /// [`Permission::Owner`] is what pushing to the repo's protected refs takes, which a
    /// grant on the repo alone doesn't give: whoever is kept from them must not be able
    /// to take the protection off either.
    ///
    /// # Errors
    ///
    /// [`AccessLost`], or a storage failure.
    pub(super) async fn check_repo(
        &self,
        ctx: &AppContext,
        area: Area,
        uid: &Uid,
        paths: &[String],
        needed: Permission,
    ) -> Result<(ApiPrincipal, RepoConfig)> {
        let principal = self.reread(ctx).await?.ok_or(AccessLost::Credential)?;
        let config = ctx.remote_for_uid(uid).find_repo_config().await?;
        let (config, _etag) = config
            .filter(|(config, _etag)| config.deleted_at.is_none())
            .ok_or(AccessLost::Repo)?;
        let permission = principal.permission_on(ctx, area, uid, &config.full_name).await?;
        if permission < Some(Permission::Reporter) {
            return Err(AccessLost::Repo.into());
        }
        if permission < Some(needed) {
            return Err(AccessLost::Permission.into());
        }
        if needed == Permission::Owner {
            let (backend, actor) = (ctx.backend(), principal.ref_actor());
            let protection = actor.on_protected(backend.as_ref(), &ctx.cipher, uid, config.owner.as_ref());
            if protection.await? != Protection::Lets {
                return Err(AccessLost::Permission.into());
            }
        }
        for path in paths {
            if !principal.opens_path(uid, path) {
                return Err(AccessLost::Permission.into());
            }
        }
        Ok((principal, config))
    }

    /// This principal, for [`super::write::after_body`] to hand the handler.
    pub(super) fn admitted(self) -> Admitted {
        Admitted(Arc::new(self))
    }
}

/// Who sent a write whose body has just arrived, put in the request's
/// extensions once it was authenticated and counted against its token's rate:
/// the handler's own [`ApiPrincipal`] is then
/// [`ApiPrincipal::as_stored_now`] and counts nothing.
#[derive(Clone)]
pub(super) struct Admitted(Arc<ApiPrincipal>);

/// A principal already authenticated by the batch a sub-request belongs
/// to, put in the sub-request's extensions in place of a credential. Only
/// this module can make one and a client can't put anything into a
/// request's extensions, so it never comes from the wire. It stands for
/// the credential and nothing else: the token's rate limit, scopes, ceilings
/// and path lists still apply to the sub-request as to any request.
#[derive(Clone)]
pub(super) struct Delegated(Arc<ApiPrincipal>);

/// The principal `parts` carry, or why it has none.
async fn authenticate(parts: &Parts, ctx: &AppContext) -> Result<ApiPrincipal, ApiError> {
    let secret = bearer_secret(parts)?;
    // Checked before any lookup, so a malformed header costs no S3 read.
    if !well_formed_secret(secret) {
        return Err(invalid_token());
    }
    let backend = ctx.backend();
    let token = access::resolve_by_secret(backend.as_ref(), &ctx.cipher, secret)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(invalid_token)?;
    // Answered as any other bad secret, so the API never confirms that a
    // secret it refuses opens git.
    if token.api.is_none() {
        return Err(invalid_token());
    }
    let user = access::resolve_user_uid(backend.as_ref(), &ctx.cipher, &token.owner_uid)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(invalid_token)?;
    access::touch_pat_last_used(backend.as_ref(), &ctx.cipher, &token).await;
    let request_id = parts
        .headers
        .get(idempotency::HEADER)
        .and_then(|value| idempotency::parse_key(value).ok());
    ApiPrincipal::new(user, token, request_id).ok_or_else(invalid_token)
}

const TOO_MANY_FAILURES: &str = "too many requests without a valid token from this address";

/// Rate-limited as [`limits`] describes: a client address past its failed
/// credentials is refused before its token is looked up, a missing or
/// refused token counts as one more failure, and an accepted one counts
/// against its own quota. A batch's sub-request carries [`Delegated`]
/// instead of a credential and counts against the same quota.
impl FromRequestParts<Arc<AppContext>> for ApiPrincipal {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, ctx: &Arc<AppContext>) -> Result<Self, Self::Rejection> {
        if let Some(Delegated(principal)) = parts.extensions.get::<Delegated>() {
            // A batch only reads; a delegated write would run without the
            // `Idempotency-Key` and audit id its own request carries.
            if parts.method != Method::GET {
                return Err(ApiError::new(ErrorCode::MethodNotAllowed, "a batch only reads"));
            }
            return admit(ctx, parts, principal.without_request_id());
        }
        if let Some(Admitted(principal)) = parts.extensions.get::<Admitted>().cloned() {
            return principal.as_stored_now(ctx).await;
        }
        let client = limits::client(ctx, &parts.headers, &parts.extensions);
        if ctx.api_limits.failures(&client).exceeded() {
            return Err(limits::rate_limited(TOO_MANY_FAILURES));
        }
        match authenticate(parts, ctx).await {
            Ok(principal) => admit(ctx, parts, principal),
            Err(e) if matches!(e.code(), ErrorCode::Unauthenticated | ErrorCode::InvalidToken) => {
                if ctx.api_limits.record_failure(&client).exceeded() {
                    Err(limits::rate_limited(TOO_MANY_FAILURES))
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }
}

/// Counts the request against `principal`'s token, and lets it through if
/// that keeps the token within its rate.
fn admit(ctx: &AppContext, parts: &Parts, mut principal: ApiPrincipal) -> Result<ApiPrincipal, ApiError> {
    if let Some(slot) = parts.extensions.get::<VersionSlot>() {
        slot.set(&principal.user, &principal.token);
        principal.version = slot.clone();
    }
    let quota = ctx.api_limits.hit_token(principal.token.uid.as_str());
    if let Some(slot) = parts.extensions.get::<limits::TokenQuota>() {
        slot.set(quota);
    }
    if quota.exceeded() {
        Err(limits::rate_limited("this token is over its request rate"))
    } else {
        Ok(principal)
    }
}

/// `permission` when it reaches `needed`, or the refusal [`ApiPrincipal::require`] says.
pub(super) fn enough(permission: Option<Permission>, needed: Permission) -> Result<Permission, ApiError> {
    match permission {
        Some(p) if p >= needed => Ok(p),
        Some(p) if p >= Permission::Reporter => Err(ApiError::new(
            ErrorCode::Forbidden,
            "this token does not allow that on this repo",
        )
        .with_hint("the token's permissions, its ceiling on the repo, or its owner's permission are too low")),
        _ => Err(super::repos::no_such_repo()),
    }
}
