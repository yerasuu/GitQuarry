//! Permission-tier pills and topic links.

/// CSS class for a permission-tier pill — `Guest`/`Reporter`/`Developer`/
/// `Maintainer` still use `.decoration` + a `-tier` modifier (see
/// `style/badges-avatars.css`'s escalating-grayscale reasoning, kept as gitquarry's
/// own: `styler` has no graduated-severity badge variant). `Owner`, the
/// top tier, now uses `styler`'s `.badge.accent` directly instead of the
/// plain `.decoration` it used to share with topic pills/admin labels —
/// those moved to `.badge.accent` too, so this keeps the same visual
/// weight without depending on a class this file no longer owns for that
/// purpose.
pub(crate) fn permission_badge_class(perm: gitquarry_core::auth::entities::Permission) -> &'static str {
    use gitquarry_core::auth::entities::Permission;
    match perm {
        Permission::Guest => "decoration decoration-guest",
        Permission::Reporter => "decoration decoration-reporter",
        Permission::Developer => "decoration decoration-developer",
        Permission::Maintainer => "decoration decoration-maintainer",
        Permission::Owner => "badge accent",
    }
}

/// The translated name of a [`gitquarry_core::auth::entities::Permission`]
/// tier — shared by every page that shows a tier to a reader
/// (`auth::web::groups`' member rows, `auth::web::group`'s member list), so
/// the five words are translated in exactly one place.
pub(crate) fn permission_label(
    perm: gitquarry_core::auth::entities::Permission,
    locale: gitquarry_i18n::Locale,
) -> String {
    use gitquarry_core::auth::entities::Permission;
    match perm {
        Permission::Guest => gitquarry_i18n::web::auth::groups::groups_permission_guest(locale),
        Permission::Reporter => gitquarry_i18n::web::auth::groups::groups_permission_reporter(locale),
        Permission::Developer => gitquarry_i18n::web::auth::groups::groups_permission_developer(locale),
        Permission::Maintainer => gitquarry_i18n::web::auth::groups::groups_permission_maintainer(locale),
        Permission::Owner => gitquarry_i18n::web::auth::groups::groups_permission_owner(locale),
    }
}

/// Each topic as a small link to `/?q=<topic>` — reuses the repo index's own
/// search box as the filter (it already matches topics, not just names), so
/// there's no separate `?topic=` param to validate/parse. Shared by the
/// index and `/_profile`, the two places a repo's topics show up.
pub(crate) fn topic_badges(topics: &std::collections::BTreeSet<String>) -> String {
    maud::html! {
        @for t in topics {
            " " a class="badge accent" href=(format!("/?q={}", crate::webui::escaping::url_encode(t))) { (t) }
        }
    }
    .into_string()
}
