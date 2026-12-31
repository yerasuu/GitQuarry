//! What an accepted smart-HTTP or LFS credential was, kept to judge a write by it again.

use super::auth::{Denial, refusal, warn_federation_unavailable};
use crate::app::FederationLink;
use crate::auth::access;
use crate::auth::entities::{Permission, PersonalAccessToken, User};
use crate::auth::federation_token;
use crate::crypto::Cipher;
use crate::storage::entities::RepoConfig;
use crate::storage::remote::AccessLost;
use crate::storage::uid::Uid;
use crate::storage::{Backend, settings};
use anyhow::Result;
use gitquarry_wire::hex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Whose a credential is, and what tells whether it still counts. The hook of a push gets it from the
/// server ([`crate::mirror::spawn_git_subcommand_http`]), so it holds no password and nothing one
/// could be guessed from; a federation token has to go whole, as federation knows it by nothing else.
#[derive(Serialize, Deserialize)]
pub(crate) struct Credential {
    username: String,
    uid: Uid,
    proof: Proof,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Proof {
    /// SHA-256 of the stored hash the password matched, which carries a random salt.
    Password {
        matched: String,
    },
    FederationToken {
        secret: String,
    },
    Pat {
        uid: Uid,
        token_hash: String,
    },
}

impl Proof {
    /// That a password matched `user`'s.
    pub(super) fn password_of(user: &User) -> Proof {
        let hash = user.password_hash.as_deref().unwrap_or_default();
        Proof::Password {
            matched: hex::encode(&Sha256::digest(hash.as_bytes())),
        }
    }

    pub(super) fn pat(token: &PersonalAccessToken) -> Proof {
        Proof::Pat {
            uid: token.uid.clone(),
            token_hash: token.token_hash.clone(),
        }
    }
}

/// What `token` gives its owner on the repo `repo_uid` over git, if anything.
/// An API token is never a git credential (decision #144), so it is refused
/// like any other secret that isn't one.
///
/// # Errors
///
/// The repo, or a group it is in, can't be read.
pub(super) async fn git_ceiling(
    backend: &dyn Backend,
    cipher: &Cipher,
    token: &PersonalAccessToken,
    repo_uid: &Uid,
) -> Result<Option<Permission>> {
    match token.api {
        Some(_) => Ok(None),
        None => access::token_ceiling(backend, cipher, token, repo_uid).await,
    }
}

/// The most a federation token gives its owner.
pub(super) fn federation_ceiling(write: bool) -> Permission {
    if write { Permission::Owner } else { Permission::Reporter }
}

impl Credential {
    pub(super) fn new(user: &User, proof: Proof) -> Self {
        Credential {
            username: user.username.clone(),
            uid: user.uid.clone(),
            proof,
        }
    }

    /// Whether it is a token, which is only good for the repos it covers.
    pub(crate) fn is_token(&self) -> bool {
        match self.proof {
            Proof::Password { .. } => false,
            Proof::FederationToken { .. } | Proof::Pat { .. } => true,
        }
    }

    /// Whether the credential, the account, the grants and the repo that `backend` has still allow
    /// `required` on the repo. `backend` must not answer from a cache. Neither the password nor a rate
    /// limit is checked again.
    ///
    /// Returns the repo's config, for what else the write depends on.
    pub(super) async fn judge(
        &self,
        backend: &dyn Backend,
        cipher: &Cipher,
        federation: Option<&FederationLink>,
        repo_uid: &Uid,
        required: Permission,
    ) -> Result<Result<RepoConfig, Denial>> {
        let (user, _etag) = access::get_user(backend, cipher, &self.username).await?;
        // Not whoever has taken the name since.
        let Some(user) = user.filter(|user| user.uid == self.uid) else {
            return Ok(Err(Denial::Unauthorized));
        };
        let ceiling = match self.ceiling(&user, backend, cipher, federation, repo_uid).await? {
            Ok(ceiling) => ceiling,
            Err(denial) => return Ok(Err(denial)),
        };
        let config = settings::find_repo_config(backend, repo_uid.as_str(), cipher).await?;
        let Some((config, _etag)) = config.filter(|(config, _etag)| config.deleted_at.is_none()) else {
            return Ok(Err(Denial::NotFound));
        };
        // By the name it has now: a repo renamed meanwhile is still the same one.
        let held = access::effective_permission_for_user(backend, cipher, &user, &config.full_name).await?;
        Ok(
            match refusal(held.map(|p| p.min(ceiling)), required, config.visibility) {
                None => Ok(config),
                Some(denial) => Err(denial),
            },
        )
    }

    /// The most the credential gives `user` on the repo `repo_uid`; `None` if it
    /// isn't theirs or no longer counts, or if federation can't say whether it does.
    ///
    /// # Errors
    ///
    /// Storage failures.
    pub(crate) async fn ceiling_for(
        &self,
        user: &User,
        backend: &dyn Backend,
        cipher: &Cipher,
        federation: Option<&FederationLink>,
        repo_uid: &Uid,
    ) -> Result<Option<Permission>> {
        if user.uid != self.uid {
            return Ok(None);
        }
        Ok(self.ceiling(user, backend, cipher, federation, repo_uid).await?.ok())
    }

    /// The most the credential gives `user`, as whom it was accepted.
    async fn ceiling(
        &self,
        user: &User,
        backend: &dyn Backend,
        cipher: &Cipher,
        federation: Option<&FederationLink>,
        repo_uid: &Uid,
    ) -> Result<Result<Permission, Denial>> {
        let ceiling = match &self.proof {
            Proof::Password { matched } => match Proof::password_of(user) {
                Proof::Password { matched: now } if now == *matched => {
                    if user.totp_enabled {
                        return Ok(Err(Denial::NeedsToken));
                    }
                    Some(Permission::Owner)
                }
                _ => None,
            },
            Proof::FederationToken { secret } => {
                let Some(federation) = federation else {
                    return Ok(Err(Denial::Unauthorized));
                };
                match federation_token::resolve_token(federation, secret, repo_uid).await {
                    Ok(now) => (now.ok && now.username.as_ref() == Some(&user.username))
                        .then(|| federation_ceiling(now.write.unwrap_or(false))),
                    Err(e) => {
                        warn_federation_unavailable(&e);
                        return Ok(Err(Denial::Unavailable));
                    }
                }
            }
            Proof::Pat { uid, token_hash } => match access::reread_pat(backend, cipher, uid, token_hash).await? {
                Some(token) => git_ceiling(backend, cipher, &token, repo_uid).await?,
                None => None,
            },
        };
        Ok(ceiling.ok_or(Denial::Unauthorized))
    }

    /// [`Self::judge`] as the answer of a [`crate::storage::remote::WriteGuard`] of a write to the
    /// repo's git data, which an archived repo takes none of.
    ///
    /// # Errors
    ///
    /// [`AccessLost`], or a storage failure.
    pub(crate) async fn check(
        &self,
        backend: &dyn Backend,
        cipher: &Cipher,
        federation: Option<&FederationLink>,
        repo_uid: &Uid,
    ) -> Result<()> {
        let judged = self
            .judge(backend, cipher, federation, repo_uid, Permission::Developer)
            .await?;
        let lost = match judged {
            Ok(config) if config.archived => AccessLost::Archived,
            Ok(_) => return Ok(()),
            Err(Denial::Unauthorized | Denial::NeedsToken | Denial::TooManyAttempts) => AccessLost::Credential,
            Err(Denial::Forbidden) => AccessLost::Permission,
            Err(Denial::NotFound) => AccessLost::Repo,
            Err(Denial::Unavailable) => AccessLost::Unchecked,
        };
        Err(lost.into())
    }
}
