//! Room in an owner's storage quota for a whole repo about to become theirs:
//! a fork, a repo from a template, a fork from a peer or a move. Its size is
//! known before anything is stored, so unlike the "already over" gate of a
//! push ([`crate::auth::access::check_quota`]) it is weighed against the room
//! left.

use crate::app::AppContext;
use crate::auth::access;
use crate::storage::entities::OwnerRef;
use crate::storage::settings::sum_owner_repo_bytes;
use anyhow::Result;

/// The repo doesn't fit in what is left of its new owner's quota; nothing was
/// stored. `Display` is the [`gitquarry_i18n::Locale::DEFAULT`] sentence, for
/// someone who may see the owner's usage.
#[derive(Debug)]
pub struct OverQuota {
    /// The repo's size, or 0 when the owner had no room for any.
    pub incoming: u64,
    pub used: u64,
    pub limit: u64,
}

impl OverQuota {
    pub fn message(&self, locale: gitquarry_i18n::Locale) -> String {
        gitquarry_i18n::shared::repo::copy_over_quota(locale, self.used, self.limit)
    }
}

impl std::fmt::Display for OverQuota {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message(gitquarry_i18n::Locale::DEFAULT))
    }
}

impl std::error::Error for OverQuota {}

/// Refuses a repo of `incoming` bytes that `owner` has no room for. `incoming`
/// is only awaited if the owner has a limit, as finding it out may take a
/// listing.
///
/// # Errors
///
/// [`OverQuota`], a failed read of the limit or the usage, or `incoming`'s own.
pub(crate) async fn check_room(
    ctx: &AppContext,
    owner: &OwnerRef,
    incoming: impl Future<Output = Result<u64>>,
) -> Result<()> {
    let backend = ctx.backend();
    let Some(limit) = access::quota_limit(backend.as_ref(), &ctx.cipher, owner).await? else {
        return Ok(());
    };
    let incoming = incoming.await?;
    let used = sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, owner).await?;
    if used.saturating_add(incoming) > limit {
        return Err(OverQuota { incoming, used, limit }.into());
    }
    Ok(())
}
