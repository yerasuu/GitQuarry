//! Thin `AppContext`-level wrapper over [`crate::access`] — same `domain`/
//! `web` boundary as `gitquarry_core::domain::merge_request`: transport-agnostic,
//! `anyhow::Result`, no CSRF/session/audit concerns (those stay in
//! `webui::repo_settings::mirrors`).

use crate::access::{self, ExternalMirror};
use anyhow::{Context, Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::{Cas, uid::Uid};

/// Creates a brand-new mirror, minting its id — whatever `mirror.id`
/// carried is overwritten, so this can never be talked into overwriting an
/// existing one. Editing is [`update`]'s job, with an etag.
pub async fn create(ctx: &AppContext, uid: &Uid, mut mirror: ExternalMirror) -> Result<ExternalMirror> {
    check_host_allowed(ctx, &mirror.remote_url).await?;
    mirror.id = access::generate_mirror_id();
    match access::set_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror, None).await? {
        Cas::Ok => {
            refresh_mirrors_enabled_index(ctx, uid).await?;
            Ok(mirror)
        }
        Cas::Conflict => bail!("mirror id collision, try again"),
    }
}

/// `Ok(Cas::Conflict)`, not an `Err`, on a lost CAS race — same contract as
/// `domain::repo::set_topics`/`set_perm` and every other settings-tab save,
/// so the web layer can render the shared "edited concurrently, reload and
/// retry" flash instead of a generic error page.
///
/// # Errors
///
/// [`HostChangedTokenRequired`] when `mirror` moves the stored record's URL to
/// another scheme, host or port (`refuse_stored_token_on_new_host`) without a new
/// token; nothing is written then. Any host-gate refusal; a bucket error.
pub async fn update(ctx: &AppContext, uid: &Uid, mirror: &ExternalMirror, expected_etag: &str) -> Result<Cas> {
    check_host_allowed(ctx, &mirror.remote_url).await?;
    // Read here rather than trusted from the caller, so no caller can skip
    // the check. A record that changed since this read fails the CAS below,
    // so the one compared is the one being replaced.
    let (stored, _etag) = access::get_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror.id).await?;
    if let Some(stored) = stored {
        refuse_stored_token_on_new_host(&stored.remote_url, &stored.token, &mirror.remote_url, &mirror.token)?;
    }
    match access::set_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, mirror, Some(expected_etag)).await? {
        Cas::Ok => {
            refresh_mirrors_enabled_index(ctx, uid).await?;
            Ok(Cas::Ok)
        }
        Cas::Conflict => Ok(Cas::Conflict),
    }
}

pub async fn get(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<Option<(ExternalMirror, String)>> {
    let (mirror, etag) = access::get_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, mirror_id).await?;
    Ok(mirror.zip(etag))
}

pub async fn list(ctx: &AppContext, uid: &Uid) -> Result<Vec<ExternalMirror>> {
    access::list_external_mirrors(ctx.backend().as_ref(), &ctx.cipher, uid).await
}

/// Same listing, with each mirror's etag — see
/// `access::list_external_mirrors_with_etags`'s own doc comment for why
/// this is a separate function rather than [`list`] itself changing shape.
pub async fn list_with_etags(ctx: &AppContext, uid: &Uid) -> Result<Vec<(ExternalMirror, String)>> {
    access::list_external_mirrors_with_etags(ctx.backend().as_ref(), &ctx.cipher, uid).await
}

pub async fn delete(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<()> {
    access::delete_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, mirror_id).await;
    refresh_mirrors_enabled_index(ctx, uid).await
}

/// An edit that points a mirror at another endpoint while carrying its stored
/// token, refused so that a credential given for one forge never reaches
/// another (see #289). Typed so the web layer can show it in the user's
/// locale.
#[derive(Debug)]
pub struct HostChangedTokenRequired;

impl std::fmt::Display for HostChangedTokenRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&gitquarry_i18n::shared::settings::mirror_host_changed_token_required(
            gitquarry_i18n::Locale::DEFAULT,
        ))
    }
}

impl std::error::Error for HostChangedTokenRequired {}

/// [`HostChangedTokenRequired`] when `new_url` reaches another scheme, host or
/// port than `old_url` (`validate::credential_target_changed`) and
/// `new_token` is still the non-empty `old_token`.
///
/// Compares values, not intent: retyping the very same token is refused too,
/// since nothing here can tell it from one carried over from storage.
pub(crate) fn refuse_stored_token_on_new_host(
    old_url: &str,
    old_token: &str,
    new_url: &str,
    new_token: &str,
) -> Result<()> {
    if !old_token.is_empty() && new_token == old_token && crate::validate::credential_target_changed(old_url, new_url) {
        return Err(HostChangedTokenRequired.into());
    }
    Ok(())
}

/// Refuses a `remote_url` whose host the instance doesn't allow
/// (`ServerSettings::mirror_allowed_hosts` — see its doc comment for why
/// this is an instance-level policy and not a repo one).
///
/// The save edge. `crate::engine::sync_mirror_once` checks the same thing
/// again before it syncs, so an admin narrowing the list afterwards takes
/// effect on already-stored mirrors too, instead of only on the next one
/// somebody creates.
async fn check_host_allowed(ctx: &AppContext, remote_url: &str) -> Result<()> {
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(remote_url, &crate::validate::effective_allowed_hosts(&settings))
}

/// Re-derives `.conf/index/mirrors-enabled/<uid>` from this repo's *actual*
/// current mirrors, external and publish alike (the periodic sweep finds
/// both through this one index), rather than tracking "did this specific write turn a
/// mirror on or off" at each call site — simpler, and correct regardless of
/// which field changed or how many mirrors this repo has. The index itself
/// lives in `gitquarry_core::storage::settings` now, not here — see
/// `docs/mirror-external-extraction-concept.md` Phase 1: `mirror::hook`'s
/// pre-receive path reads the same index directly, and it can't depend on
/// this crate without a cycle.
pub(crate) async fn refresh_mirrors_enabled_index(ctx: &AppContext, uid: &Uid) -> Result<()> {
    let any_enabled = list(ctx, uid).await?.iter().any(|m| m.enabled)
        || crate::publish::list_with_etags(ctx, uid)
            .await?
            .iter()
            .any(|(m, _)| m.enabled);
    gitquarry_core::storage::settings::set_mirrors_enabled_index(ctx.backend().as_ref(), &ctx.cipher, uid, any_enabled)
        .await
        .context("recording this repo in the enabled-mirrors index (nothing would sync without it)")
}
