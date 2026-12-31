//! Whether whoever moves a ref may move a protected one: the lower of what
//! their account is on the repo and what the credential they act by allows
//! has to be an owner's.

use crate::app::FederationLink;
use crate::auth::access;
use crate::auth::entities::{Permission, PersonalAccessToken, User};
use crate::crypto::Cipher;
use crate::git::http::Credential;
use crate::storage::Backend;
use crate::storage::entities::OwnerRef;
use crate::storage::uid::Uid;
use anyhow::Result;
use std::sync::Arc;

/// Who moves a ref, and by what. Whoever acts by a token has to be named by
/// it, never by [`Self::account`]: the token's ceiling is lost otherwise.
pub struct RefActor {
    username: String,
    credential: ActsBy,
}

/// Holds what finds a token again, not its ceiling, which may be lowered while
/// the objects of a push are stored.
enum ActsBy {
    Account,
    ApiToken {
        uid: Uid,
        token_hash: String,
    },
    Git {
        credential: Arc<Credential>,
        federation: Option<FederationLink>,
    },
}

/// Whether a protected ref may be pushed to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protection {
    Lets,
    OwnersOnly,
    /// The account may, the token it acts by doesn't reach that far.
    TokenBelowOwner,
}

impl RefActor {
    /// The account itself, by a session or an SSH key, which have no ceiling.
    pub fn account(username: &str) -> Self {
        RefActor {
            username: username.to_string(),
            credential: ActsBy::Account,
        }
    }

    pub(crate) fn api_token(username: &str, token: &PersonalAccessToken) -> Self {
        RefActor {
            username: username.to_string(),
            credential: ActsBy::ApiToken {
                uid: token.uid.clone(),
                token_hash: token.token_hash.clone(),
            },
        }
    }

    pub(crate) fn git(username: &str, credential: Arc<Credential>, federation: Option<FederationLink>) -> Self {
        RefActor {
            username: username.to_string(),
            credential: ActsBy::Git { credential, federation },
        }
    }

    /// What the protected refs of the repo `repo_uid`, of `owner`, let this actor
    /// do, by the account, the group and the token `backend` has. On the account's
    /// side only the user who owns the repo or an [`Permission::Owner`] of the
    /// group that does counts, never a grant on the repo alone, and a global admin
    /// unless they act by a token, which never carries that privilege.
    ///
    /// # Errors
    ///
    /// Storage failures. A credential that no longer counts is no error: it has
    /// no ceiling, so nothing protected is let.
    pub(crate) async fn on_protected(
        &self,
        backend: &dyn Backend,
        cipher: &Cipher,
        repo_uid: &Uid,
        owner: Option<&OwnerRef>,
    ) -> Result<Protection> {
        let (user, _etag) = access::get_user(backend, cipher, &self.username).await?;
        let Some(user) = user else {
            return Ok(Protection::OwnersOnly);
        };
        let is_admin = user.is_admin && !self.is_by_token();
        if !is_admin && !runs_namespace(backend, cipher, &user, owner).await? {
            return Ok(Protection::OwnersOnly);
        }
        Ok(match self.ceiling(backend, cipher, &user, repo_uid).await? {
            Some(Permission::Owner) => Protection::Lets,
            Some(_) => Protection::TokenBelowOwner,
            // Revoked, or a password changed since: not a low ceiling, so not told as one.
            None => Protection::OwnersOnly,
        })
    }

    fn is_by_token(&self) -> bool {
        match &self.credential {
            ActsBy::Account => false,
            ActsBy::ApiToken { .. } => true,
            ActsBy::Git { credential, .. } => credential.is_token(),
        }
    }

    async fn ceiling(
        &self,
        backend: &dyn Backend,
        cipher: &Cipher,
        user: &User,
        repo_uid: &Uid,
    ) -> Result<Option<Permission>> {
        match &self.credential {
            ActsBy::Account => Ok(Some(Permission::Owner)),
            ActsBy::ApiToken { uid, token_hash } => {
                let token = access::reread_pat(backend, cipher, uid, token_hash).await?;
                match token.filter(|token| token.owner_uid == user.uid) {
                    Some(token) => access::token_ceiling(backend, cipher, &token, repo_uid).await,
                    None => Ok(None),
                }
            }
            ActsBy::Git { credential, federation } => {
                credential
                    .ceiling_for(user, backend, cipher, federation.as_ref(), repo_uid)
                    .await
            }
        }
    }
}

async fn runs_namespace(backend: &dyn Backend, cipher: &Cipher, user: &User, owner: Option<&OwnerRef>) -> Result<bool> {
    Ok(match owner {
        Some(OwnerRef::User(uid)) => user.uid == *uid,
        Some(OwnerRef::Group(uid)) => access::resolve_group_uid(backend, cipher, uid)
            .await?
            .is_some_and(|group| group.role_of(&user.uid) >= Some(Permission::Owner)),
        None => false,
    })
}
