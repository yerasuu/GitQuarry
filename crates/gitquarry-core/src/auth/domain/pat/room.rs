//! How many tokens one account may have. An unbounded number is room in the
//! bucket that anybody with an account can fill, and tokens nobody remembers
//! that still open something (CWE-770).
//!
//! The tokens are counted after the new one is stored as well as before: of two
//! made at once, in this process or in others over the same bucket, the last one
//! stored counts the other. It is then taken back before anybody has its secret,
//! so no token that was given out is past the limit, without a counter that a
//! process could die holding. One that dies between storing a token and counting
//! leaves it there, with a secret nobody knows.

use super::expired::is_overdue;
use super::{EXPIRED_KEPT_DAYS, delete_confirmed, store_new, try_forget_revoked};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::PersonalAccessToken;
use crate::storage::cas_retry_backoff;
use crate::storage::uid::Uid;
use anyhow::{Context, Result};
use std::fmt;

/// The most tokens one account has, git and API ones together. Expired ones
/// count for as long as they are kept ([`EXPIRED_KEPT_DAYS`]). An account that
/// already had more keeps them, and gets no other until it is below.
pub const MAX_TOKENS_PER_ACCOUNT: usize = 100;

/// The account has as many tokens as it may; none was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManyTokens {
    pub max: usize,
}

impl fmt::Display for TooManyTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "this account already has {} tokens, the most it may have: revoke one that is no longer used to make room \
             (on /_account/pat, with `gq token revoke UID`, or with `gitquarry token revoke UID --user NAME` on the \
             server); expired ones count too, until they are deleted {EXPIRED_KEPT_DAYS} days after they expire",
            self.max
        )
    }
}

impl std::error::Error for TooManyTokens {}

/// Stores `token` under a new uid and secret if its owner has room for it.
/// `None` if nothing was stored and trying again may work.
///
/// # Errors
///
/// [`TooManyTokens`]; or a storage failure, after which it may be stored, with a
/// secret nobody has.
pub(super) async fn store_within(
    ctx: &AppContext,
    mut token: PersonalAccessToken,
) -> Result<Option<(PersonalAccessToken, String)>> {
    /// Creations of this process take turns, so only other ones use these up.
    const MAX_ATTEMPTS: u32 = 5;
    let owner = token.owner_uid.clone();
    let _turn = ctx.locks.lock(&format!("token-limit/{owner}")).await;
    for attempt in 1..=MAX_ATTEMPTS {
        if has_more_than(ctx, &owner, MAX_TOKENS_PER_ACCOUNT - 1).await? {
            return Err(TooManyTokens {
                max: MAX_TOKENS_PER_ACCOUNT,
            }
            .into());
        }
        access::admit_form(ctx.backend().as_ref(), &ctx.cipher, &token).await?;
        let Some(secret) = store_new(ctx, &mut token).await? else {
            return Ok(None);
        };
        let past = has_more_than(ctx, &owner, MAX_TOKENS_PER_ACCOUNT).await;
        if matches!(past, Ok(false)) {
            return Ok(Some((token, secret)));
        }
        delete_confirmed(ctx, &token)
            .await
            .with_context(|| format!("taking back token {}, whose secret nobody has", token.uid))?;
        try_forget_revoked(ctx).await;
        past?;
        // Whoever else was making one may have taken theirs back too.
        cas_retry_backoff(attempt).await;
    }
    Ok(None)
}

/// Whether `owner` has more than `most` tokens, leaving out those the next sweep
/// deletes. Past the caches: another process may have made one a moment ago.
async fn has_more_than(ctx: &AppContext, owner: &Uid, most: usize) -> Result<bool> {
    let backend = ctx.latest_backend();
    let uids = access::indexed_token_uids(backend.as_ref(), owner).await?;
    if uids.len() <= most {
        return Ok(false);
    }
    // The index may name some that are gone.
    let tokens = access::read_tokens(backend.as_ref(), &ctx.cipher, uids).await?;
    Ok(tokens.iter().filter(|token| !is_overdue(token)).count() > most)
}
