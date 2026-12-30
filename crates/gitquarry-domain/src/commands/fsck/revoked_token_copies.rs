//! `gitquarry fsck --revoked-token-copies`: the front of
//! [`gitquarry_core::auth::domain::pat::ArchivedTraces`], which decides what may
//! be deleted.

use crate::commands::operator;
use anyhow::{Result, bail};
use gitquarry_core::auth::domain::pat::{ArchivedTraces, TokenKind};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::Backend;
use tracing::{info, warn};

pub(super) async fn run(backend: &dyn Backend, cipher: &Cipher, apply: bool) -> Result<()> {
    let found = ArchivedTraces::find(backend, cipher).await?;
    report(&found);
    // Before the shortcut below, so that a replica is refused whatever it holds.
    if apply {
        let purged = found.purge(backend, cipher, &operator::actor()).await?;
        for uid in &purged.back {
            warn!("  - token {uid} is back since it was listed: its copies were left alone");
        }
        for (uid, e) in &purged.failed {
            warn!("  - the copies of token {uid} couldn't all be deleted: {e}");
        }
        if purged.copies > 0 {
            info!(
                "gitquarry: {} archived copies of {} revoked token(s) deleted.",
                purged.copies, purged.tokens
            );
        }
        if !purged.failed.is_empty() {
            bail!(
                "the copies of {} revoked token(s) weren't all deleted, see above; run it again",
                purged.failed.len()
            );
        }
        let left = ArchivedTraces::find(backend, cipher).await?.copies();
        if left > 0 {
            bail!("{left} archived copies of revoked tokens are still there; run it again");
        }
        if found.revoked.is_empty() {
            info!("nothing to delete, nothing was changed");
        }
    } else if found.revoked.is_empty() {
        info!("nothing to delete, nothing was changed");
    } else {
        info!("(dry-run -- nothing was deleted; run again with --apply to delete the copies of the revoked tokens)");
    }
    Ok(())
}

fn report(found: &ArchivedTraces) {
    info!(
        "archived copies of index entries of revoked tokens: {} of {} token(s)",
        found.copies(),
        found.revoked.len()
    );
    for token in &found.revoked {
        let kind = match token.kind {
            TokenKind::Personal => "token",
            TokenKind::Federation => "federation token",
        };
        info!("  - {kind} {}: {}", token.uid, token.copies());
    }
    if found.of_live_tokens > 0 {
        info!("{} of tokens that exist, never deleted", found.of_live_tokens);
    }
    if found.trail_events > 0 {
        info!(
            "{} archived events of the audit trails of tokens that don't exist, never deleted: part of what they say is \
             nowhere else",
            found.trail_events
        );
    }
    if !found.skipped.is_empty() {
        warn!("can't be told whose they are, never deleted:");
        for skipped in &found.skipped {
            warn!("  - {}: {}", skipped.folder, skipped.reason);
        }
    }
}
