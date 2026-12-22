//! The automatic purge of the release trash (§8.2 of
//! `docs/external-mirror-concept.md`): a mirror's run deletes for good what
//! that mirror moved to the trash longer ago than its retention.
//!
//! Only what the mirror itself deleted (`origin` is `mirror:<id>`): how long
//! something is kept is the setting of whoever deleted it, and what a removed
//! mirror or a user left has nobody's, so it stays until a person purges it.

use crate::access;
use anyhow::Result;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

/// Audit action for a release trash record purged, by a mirror's retention
/// (actor `mirror:<id>`) or by a person.
pub const AUDIT_RELEASE_TRASH_PURGED: &str = "release.trash.purge";

/// Most records one run purges. Each costs several requests to the bucket and
/// the run holds up the repo's other mirrors; the rest waits for the next.
const MAX_PURGES_PER_RUN: usize = 50;

/// Purges the records `mirror_id` left in the release trash before its
/// retention and returns how many. What counts as old enough, and every
/// reason to keep a record, is `Remote::purge_expired_trash`'s.
///
/// The mirror is read again here, so a retention turned off or extended while
/// the run was under way is obeyed.
///
/// A record that fails is logged and left for a later run, so that it can't
/// hold back the others.
///
/// # Errors
///
/// The mirror can't be read or the trash can't be listed.
pub(crate) async fn purge_expired_releases(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror_id: &str,
) -> Result<usize> {
    let (mirror, _etag) =
        access::get_external_mirror(ctx.backend().as_ref(), &ctx.cipher, &resolved.uid, mirror_id).await?;
    let Some(retention) = mirror.and_then(|m| m.release_trash_retention()) else {
        return Ok(0);
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let Some(cutoff) = now.checked_sub(retention.as_secs()) else {
        return Ok(0);
    };
    let actor = format!("mirror:{mirror_id}");
    let mut purged = 0;
    for id in resolved.remote.trash_older_than(cutoff).await? {
        if purged == MAX_PURGES_PER_RUN {
            break;
        }
        let record = match resolved.remote.purge_expired_trash(&id, &actor, cutoff).await {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(e) => {
                warn!(repo = %resolved.uid, mirror = mirror_id, record = %id, error = %format!("{e:#}"), "couldn't purge an expired release trash record");
                continue;
            }
        };
        purged += 1;
        let repo = match resolved.remote.get_repo_config().await {
            Ok((config, _etag)) if !config.full_name.is_empty() => config.full_name,
            _ => resolved.uid.to_string(),
        };
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &actor,
            AUDIT_RELEASE_TRASH_PURGED,
            &repo,
            Some(format!(
                "{} ({id}): past the mirror's retention of {} days",
                record.meta.tag,
                retention.as_secs() / (24 * 60 * 60)
            )),
        )
        .await;
    }
    Ok(purged)
}
