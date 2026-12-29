//! Shared page chrome: the title bar, tabs bar, breadcrumbs, and the outer
//! `<html>` layout (plus its CSS) every page renders into.

mod badges;
mod header;
mod layout;
mod settings;
mod tabs;
mod widgets;

pub(crate) use badges::{permission_badge_class, permission_label, topic_badges};
pub(crate) use header::{
    HeaderExtras, admin_header, breadcrumbs, federation_ui_active, header_bar, owner_is_linkable, repo_title_bar,
    tracker_ui_active,
};
pub(crate) use layout::{BRAND_MARK_PATH, STYLE, layout_for_viewer, layout_without_ui};
pub use layout::{init_source_link, layout, resolve_source_link_href};
pub(crate) use settings::{account_settings_page, field, settings_section};
#[cfg(feature = "tracker")]
pub(crate) use tabs::project_subnav;
pub(crate) use tabs::tab_links;
pub(crate) use widgets::{secret_block, secret_field};
