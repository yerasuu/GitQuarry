//! Federation-issued fine-grained-token resolution for git-smart-HTTP
//! Basic-Auth. Split out of `webui::federation_client` (peer-browse
//! informational lookups, presentation-only, moving to its own crate) since
//! [`crate::git::http`]'s auth path needs this one specifically — `git::http`
//! stays in core, so this can't live in a crate core would have to depend
//! back on.

use crate::app::FederationLink;
use anyhow::Context;
use gitquarry_wire::Uid;
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct TokenResolveRequest<'a> {
    secret: &'a str,
    repo_uid: &'a Uid,
}

#[derive(Deserialize)]
pub struct TokenResolveOutcome {
    pub ok: bool,
    pub username: Option<String>,
    /// `false` = read-only, capped at `Permission::Reporter` regardless of
    /// the owner's real tier. `true` = read+write, capped only at the
    /// owner's own real permission — [`crate::git::http`]'s own doc comment
    /// on why fine-grained-token auth needs this two-step split now that
    /// `AccessToken` storage lives in `gitquarry-federation`.
    pub write: Option<bool>,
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

/// `POST /_internal-out/tokens/revoke-owner` — revokes every federation
/// token `owner` holds; see `user::delete` for why it runs first.
///
/// # Errors
///
/// Federation unreachable or answering anything but 200: some of `owner`'s
/// tokens may still be live.
pub async fn revoke_tokens_of(federation: &FederationLink, owner: &str) -> anyhow::Result<()> {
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
        .context("federation is unreachable")?;
    if !resp.status().is_success() {
        anyhow::bail!("federation answered {}", resp.status());
    }
    Ok(())
}
