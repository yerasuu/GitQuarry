//! Federation-issued fine-grained-token resolution for git-smart-HTTP
//! Basic-Auth. Split out of `webui::federation_client` (peer-browse
//! informational lookups, presentation-only, moving to its own crate) since
//! [`crate::git::http`]'s auth path needs this one specifically — `git::http`
//! stays in core, so this can't live in a crate core would have to depend
//! back on.

use crate::app::FederationLink;
use crate::auth::entities::User;
use crate::auth::revoked_tokens::{self, HashedToken};
use crate::storage::INDEX_PREFIX;
use anyhow::Context;
use gitquarry_wire::Uid;
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use gitquarry_wire::time::{format_unix_secs, unix_secs};
use s3db::{Backend, Cipher, Collection, Entity, ErrorKind};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Serialize)]
struct TokenResolveRequest<'a> {
    secret: &'a str,
    repo_uid: &'a Uid,
}

#[derive(Deserialize)]
pub struct TokenResolveOutcome {
    pub ok: bool,
    pub username: Option<String>,
    /// The account that made the token. `username` may be another's by now.
    pub owner_uid: Option<Uid>,
    /// `false` = read-only, capped at `Permission::Reporter` regardless of
    /// the owner's real tier. `true` = read+write, capped only at the
    /// owner's own real permission — [`crate::git::http`]'s own doc comment
    /// on why fine-grained-token auth needs this two-step split now that
    /// `AccessToken` storage lives in `gitquarry-federation`.
    pub write: Option<bool>,
}

impl TokenResolveOutcome {
    /// Whether the token is good and `user` made it. A federation that doesn't
    /// say which account did has told nothing about `user`.
    pub(crate) fn is_of(&self, user: &User) -> bool {
        self.ok
            && self.username.as_ref() == Some(&user.username)
            && self
                .owner_uid
                .as_ref()
                .is_some_and(|uid| !uid.is_empty() && uid == &user.uid)
    }
}

/// Whether `secret` has the shape federation gives the tokens it issues
/// (`token_` and 40 hexadecimal digits, `access::tokens::generate_secret`
/// there), and so is no username somebody sent with a password.
pub fn is_token_shaped(secret: &str) -> bool {
    secret
        .strip_prefix("token_")
        .is_some_and(|raw| raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `POST /_internal-out/tokens/resolve` — [`crate::git::http`]'s
/// fine-grained-token-as-git-credential path. `ok: false` for an unknown/
/// expired/revoked secret, or one that doesn't list `repo_uid`: either way
/// this credential doesn't authorize this repo.
///
/// # Errors
///
/// Federation unreachable, or unable to look the token up (a bucket it can't
/// read, a wire version it doesn't speak). It says nothing about the secret:
/// the caller must refuse it, and must not count it as a wrong one.
pub async fn resolve_token(
    federation: &FederationLink,
    secret: &str,
    repo_uid: &Uid,
) -> anyhow::Result<TokenResolveOutcome> {
    let url = format!(
        "{}/_internal-out/tokens/resolve",
        federation.base_url.trim_end_matches('/')
    );
    let resp = federation
        .http
        .post(&url)
        .signed(&federation.internal_token)
        .json(&TokenResolveRequest { secret, repo_uid })
        .send()
        .await
        .context("federation is unreachable")?;
    if !resp.status().is_success() {
        anyhow::bail!("federation answered {}", resp.status());
    }
    resp.json().await.context("reading federation's answer about a token")
}

#[derive(Serialize)]
struct RevokeOwnerRequest<'a> {
    owner: &'a str,
}

/// Everything optional: a federation that predates a field answers without it.
#[derive(Default, Deserialize)]
#[serde(default)]
struct RevokeOwnerAnswer {
    tokens: Vec<Uid>,
    copies_kept: bool,
    /// `None` if the answer has no such field, `Some(None)` if it is `null`:
    /// only then does federation say that no token but `tokens` may be revoked.
    #[serde(deserialize_with = "present")]
    unconfirmed: Option<Option<Uid>>,
}

/// Keeps a `null` apart from a field that isn't there.
fn present<'de, D: Deserializer<'de>>(field: D) -> Result<Option<Option<Uid>>, D::Error> {
    Option::deserialize(field).map(Some)
}

/// Whether the bucket still has an archived copy of a revoked federation token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchivedCopies {
    Purged,
    Kept,
}

/// In the chain of an error of [`revoke_tokens_of`] or
/// [`revoke_stored_tokens_of`] after which tokens may be revoked that neither
/// added to its list. Whoever asked has to audit that
/// ([`crate::auth::domain::token_revocations`]): no retry finds them again.
#[derive(Debug)]
pub enum RevocationUnconfirmed {
    /// Any of the owner's: federation didn't tell which.
    ByFederation,
    /// This one, whose delete the bucket didn't confirm.
    ByBucket(Uid),
}

impl std::fmt::Display for RevocationUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ByFederation => f.write_str(
                "federation didn't confirm it: some of the tokens may be revoked already, its log says which",
            ),
            Self::ByBucket(uid) => write!(f, "the bucket didn't confirm it: token {uid} may be revoked already"),
        }
    }
}

/// `POST /_internal-out/tokens/revoke-owner` — revokes every federation
/// token `owner` holds, before `user::delete` and `user::create` do anything
/// else. Adds to `revoked` those federation says it revoked, also when it fails.
///
/// # Errors
///
/// Federation unreachable or answering anything but 200: some of `owner`'s
/// tokens may still be live. A 200 that can't be read is an error too.
/// [`RevocationUnconfirmed::ByBucket`] if federation says that the one it stopped
/// at may be gone all the same, and [`RevocationUnconfirmed::ByFederation`] if it
/// may have got the request and never said that much: it goes on revoking
/// without core, and only its log names those tokens.
pub async fn revoke_tokens_of(
    federation: &FederationLink,
    owner: &str,
    revoked: &mut Vec<Uid>,
) -> anyhow::Result<ArchivedCopies> {
    let url = format!(
        "{}/_internal-out/tokens/revoke-owner",
        federation.base_url.trim_end_matches('/')
    );
    let resp = federation
        .http
        .post(&url)
        .signed(&federation.internal_token)
        .json(&RevokeOwnerRequest { owner })
        .send()
        .await
        .map_err(|e| {
            // Without a connection federation never got the request.
            if e.is_connect() {
                anyhow::Error::new(e).context("federation is unreachable")
            } else {
                anyhow::Error::new(e).context(RevocationUnconfirmed::ByFederation)
            }
        })?;
    let status = resp.status();
    let answer = resp.json::<RevokeOwnerAnswer>().await;
    if !status.is_success() {
        let refused = anyhow::anyhow!("federation answered {status}");
        let answer = answer.unwrap_or_default();
        revoked.extend(answer.tokens);
        return Err(match answer.unconfirmed {
            Some(Some(uid)) => refused.context(RevocationUnconfirmed::ByBucket(uid)),
            // It failed half-way without saying whether at a token that may be
            // gone: its task panicked, or it is an older one.
            None if status.is_server_error() => refused.context(RevocationUnconfirmed::ByFederation),
            Some(None) | None => refused,
        });
    }
    let answer = answer
        .context("reading federation's answer about revoked tokens")
        .context(RevocationUnconfirmed::ByFederation)?;
    revoked.extend(answer.tokens);
    Ok(if answer.copies_kept {
        ArchivedCopies::Kept
    } else {
        ArchivedCopies::Purged
    })
}

/// What [`revoke_stored_tokens_of`] needs of
/// `gitquarry_federation::entities::AccessToken`, which this crate can't
/// depend on. Read and deleted here, never written.
#[derive(Default, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/tokens", without_history)]
pub(crate) struct StoredToken {
    #[entity(key)]
    uid: Uid,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    #[entity(index)]
    token_hash: String,
}

/// The tokens of `owner`, as `gitquarry_federation::access` indexes them.
pub(crate) fn owner_index(owner: &str) -> Collection {
    Collection::new_owned(format!("{INDEX_PREFIX}/token-owner/{owner}")).without_history()
}

impl HashedToken for StoredToken {
    fn hash(&self) -> &str {
        &self.token_hash
    }

    async fn release_hash(&self, backend: &dyn Backend, cipher: &Cipher) -> anyhow::Result<bool> {
        self.release_token_hash(backend, cipher).await
    }
}

/// A federation token as the request it let in names it to core, to tell later
/// whether it still counts.
#[derive(Deserialize)]
pub(crate) struct TokenInUse {
    uid: Uid,
    token_hash: String,
    #[serde(default)]
    expires_at: Option<String>,
}

impl TokenInUse {
    /// Whether `backend` still has it and it hasn't expired.
    pub(crate) async fn is_live(&self, backend: &dyn Backend, cipher: &Cipher) -> anyhow::Result<bool> {
        let now = format_unix_secs(unix_secs());
        if self.expires_at.as_ref().is_some_and(|at| *at <= now) {
            return Ok(false);
        }
        let (stored, _etag) = StoredToken::get(backend, cipher, self.uid.as_str()).await?;
        Ok(stored.is_some_and(|stored| stored.token_hash == self.token_hash))
    }
}

/// [`revoke_tokens_of`] for a server without federation: its tokens stay in
/// the bucket both share, and would work again once it is turned back on.
/// Same steps as `gitquarry_federation::domain::token::revoke_all_for_owner`,
/// with the archived copies, and the index entries it can't release, left to
/// [`forget_revoked_tokens`]. Adds to `revoked`
/// every token it deletes, also when it fails.
///
/// # Errors
///
/// The tokens couldn't be listed, read or deleted, so some of `owner`'s may
/// still be there. [`RevocationUnconfirmed::ByBucket`] if the one it stopped at
/// may be gone all the same.
pub async fn revoke_stored_tokens_of(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &str,
    revoked: &mut Vec<Uid>,
) -> anyhow::Result<()> {
    let by_owner = owner_index(owner);
    for uid in StoredToken::list_keys(backend).await? {
        let (Some(token), _etag) = StoredToken::get(backend, cipher, &uid).await? else {
            continue;
        };
        if token.owner != owner {
            continue;
        }
        if let Err(e) = StoredToken::COLLECTION.delete(backend, cipher, &uid).await {
            // Any other kind says that nothing was deleted. A lost answer has no
            // kind of its own: the driver leaves it unclassified.
            let may_be_gone = matches!(ErrorKind::of(&e), ErrorKind::Unconfirmed | ErrorKind::Other);
            return Err(if may_be_gone {
                e.context(RevocationUnconfirmed::ByBucket(token.uid))
            } else {
                e
            });
        }
        revoked.push(token.uid.clone());
        // Found again by the archived copy.
        let _ = token.release_token_hash(backend, cipher).await;
        // Only a listing hint, and with no archived copy, as in federation itself.
        let _ = by_owner.delete_without_archive(backend, cipher, &uid).await;
    }
    Ok(())
}

/// Purges what is left of revoked federation tokens, whoever owned them: their
/// archived copies, each holding a token's hash, and the index entries that
/// only those copies still name.
///
/// # Errors
///
/// Some of them, copies or index entries, are still in the bucket.
pub async fn forget_revoked_tokens(backend: &dyn Backend, cipher: &Cipher) -> anyhow::Result<()> {
    revoked_tokens::forget_revoked::<StoredToken>(backend, cipher).await
}
