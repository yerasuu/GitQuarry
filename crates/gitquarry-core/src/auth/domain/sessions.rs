//! Ending the web sessions of a whole instance, as when a replica takes over from its
//! source: it holds the epochs of its last backup, so a session that ended after that
//! one opens there again until its cookie expires (see #1606).

use crate::app::AppContext;
use crate::auth::access;
use crate::storage::Cas;
use anyhow::{Context, Result, bail};
use gitquarry_wire::without_contents;

const ATTEMPTS: usize = 5;

/// An epoch for an account some of whose former ones aren't known, which the next one
/// after the last known could be. Epochs are only compared for equality, and half of
/// the range is left for the bumps to come.
pub(crate) fn unknown_epoch() -> u64 {
    rand::random::<u64>() >> 1
}

/// What [`revoke_all`] did.
#[derive(Debug, Default)]
pub struct EndedSessions {
    pub accounts: u64,
    /// `name: error` for each account whose sessions may still be open.
    pub failures: Vec<String>,
}

/// Ends every web session of every account, also those that this bucket doesn't know
/// to have ended.
///
/// # Errors
///
/// The accounts can't be listed. What fails for one of them doesn't stop the rest and
/// goes to [`EndedSessions::failures`].
pub async fn revoke_all(ctx: &AppContext) -> Result<EndedSessions> {
    let names = access::list_usernames(ctx.backend().as_ref())
        .await
        .context("listing the accounts")?;
    let mut ended = EndedSessions::default();
    for name in names {
        match revoke(ctx, &name).await {
            Ok(true) => ended.accounts += 1,
            Ok(false) => {}
            Err(e) => ended.failures.push(format!("{name}: {}", without_contents(&e))),
        }
    }
    Ok(ended)
}

/// `false` if the account was deleted meanwhile.
async fn revoke(ctx: &AppContext, name: &str) -> Result<bool> {
    let backend = ctx.backend();
    for _ in 0..ATTEMPTS {
        let (Some(mut user), etag) = access::get_user(backend.as_ref(), &ctx.cipher, name).await? else {
            return Ok(false);
        };
        user.session_epoch = unknown_epoch();
        if access::put_user(backend.as_ref(), &ctx.cipher, &user, etag.as_deref()).await? == Cas::Ok {
            return Ok(true);
        }
    }
    bail!("the account kept changing")
}
