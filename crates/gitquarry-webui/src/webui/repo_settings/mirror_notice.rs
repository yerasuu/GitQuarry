//! A mirror's stored [`SyncNotice`] in the reader's language.

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo_settings as t;
use gitquarry_mirror_external::deletion::DeletionSide;
use gitquarry_mirror_external::notice::{HeldRef, Listed, SyncNotice};

/// `None` for a kind this binary doesn't know: the stored English text is all
/// there is to show then.
pub(super) fn text(notice: &SyncNotice, locale: Locale) -> Option<String> {
    let names = |list: &Listed<String>| listed(list, locale, String::clone);
    let held = |list: &Listed<HeldRef>| {
        listed(list, locale, |held| {
            let side = match held.side {
                DeletionSide::Local => t::deletions_side_local(locale),
                DeletionSide::Remote => t::deletions_side_remote(locale),
            };
            t::deletions_preview_on_side(locale, &held.ref_name, &side)
        })
    };
    Some(match notice {
        SyncNotice::Diverged { refs } => t::notice_diverged(locale, &names(refs)),
        SyncNotice::ResolutionsCapped { refs } => {
            let max = gitquarry_mirror_external::force::MAX_FORCES_PER_WINDOW;
            t::notice_resolutions_capped(locale, max, &names(refs))
        }
        SyncNotice::DeletionsCapped { cap, refs } => t::notice_deletions_capped(locale, *cap, &held(refs)),
        SyncNotice::DeletionsRemoteEmpty { refs } => t::notice_deletions_remote_empty(locale, &held(refs)),
        SyncNotice::RefsUnrecorded { refs } => t::notice_refs_unrecorded(locale, &names(refs)),
        SyncNotice::ReleaseDeletionsFirstRun { releases } => t::notice_release_first_run(locale, &names(releases)),
        SyncNotice::ReleaseDeletionsVanished {
            vanished,
            linked,
            releases,
        } => t::notice_release_vanished(locale, *vanished, *linked, &names(releases)),
        SyncNotice::ReleaseDeletionsCapped { left, releases } => {
            t::notice_release_capped(locale, *left, &names(releases))
        }
        SyncNotice::ReleaseQueueFull { not_queued } => t::notice_release_queue_full(locale, *not_queued),
        SyncNotice::ReleaseConflicts { releases } => t::notice_release_conflicts(locale, &names(releases)),
        SyncNotice::AssetConflicts { assets } => t::notice_asset_conflicts(locale, &names(assets)),
        SyncNotice::RateLimited { until } => {
            t::notice_rate_limited(locale, &gitquarry_core::storage::audit::format_unix_secs(*until))
        }
        SyncNotice::Archived => t::notice_archived(locale),
        SyncNotice::Deleted => t::notice_deleted(locale),
        SyncNotice::MirrorChanged => t::notice_mirror_changed(locale),
        SyncNotice::Unknown => return None,
    })
}

fn listed<T>(list: &Listed<T>, locale: Locale, name: impl Fn(&T) -> String) -> String {
    let shown = list.items.iter().map(name).collect::<Vec<_>>().join(", ");
    match list.more {
        0 => shown,
        more => t::notice_and_more(locale, &shown, more),
    }
}
