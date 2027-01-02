//! Every mutation a [`crate::storage::entities::RepoConfig`] or a repo's
//! own identity (name claim, manifest, physical storage) goes through —
//! the single place `create`/`rename`/`delete`/`fork`/permission-grant
//! logic lives, so `webui::repo_new`/`webui::fork`/`webui::repo_settings`/
//! `auth::web::favorites`/`git::ssh` all call the same code instead of each
//! re-implementing the same multi-step orchestration (which is exactly how
//! `git::ssh`'s implicit-create-on-push ended up skipping `RepoConfig`
//! entirely — see [`create`](create())'s doc comment).
//!
//! Transport-agnostic on purpose: no `gitquarry_webui::webui::AppError`, no CSRF/
//! session/actor concerns, no audit logging — those stay in whichever
//! caller has an HTTP request or an authenticated actor in hand. Errors are
//! plain `anyhow::Error` with the same user-facing Spanish messages the web
//! handlers already showed; callers that need a specific HTTP status map
//! them the same way `gitquarry_webui::webui::AppError::bad_request` already does.
//! Where there's one well-defined "expected" failure (name already taken,
//! nothing to resolve), the shape is `Result<Option<T>>` — same convention
//! [`crate::app::AppContext::resolve_repo`]/`create_repo` already use, not
//! a new one invented here.

mod conf;
mod copy;
mod create;
mod deletion;
mod owners;
mod protection;
mod refs;
mod rename;
mod rules;
mod upkeep;

pub(crate) use conf::store_permission;
pub use conf::{
    ConfPatch, set_close_issues_on, set_conf, set_conf_over, set_labels, set_lfs_max_blob_size, set_permission,
    set_topics,
};
pub(in crate::domain) use copy::INHERITED_BY_A_COPY;
pub(crate) use copy::hold_copy_room;
pub use copy::{create_from_template, fork};
pub use create::{backfill_slug, create, new_repo_name, slugify_repo_name};
pub use deletion::{
    DELETE_GRACE_SECS, delete, delete_over, grace_seconds_remaining, purge, purge_over, restore, restore_over,
};
pub(in crate::domain) use owners::owner_called;
pub use owners::{
    can_move_out_of, fork_owner, namespace_owner, new_repo_owner, owner_after_rename, resolve_owner_ref,
    token_repo_owner, transfer_target,
};
pub(crate) use protection::{can_approve, holds_grant, replaced_reviewers};
pub use protection::{
    parse_csv_field, required_reviewers_without_grant, set_protected_branches, set_protected_tags,
    set_require_signed_commits, set_required_reviewers,
};
pub(crate) use refs::check_new_tag;
pub(crate) use refs::delete_branch_at;
pub use refs::{NotABranch, TagHasRelease, create_tag, delete_branch, delete_tag, set_default_branch};
pub use rename::{MoveOverQuota, MoveUnsettled, NameTrouble, audited_new_name, give_over, rename, rename_over};
pub(crate) use rules::{RulesPatch, checked_rules};
pub use upkeep::{toggle_star, toggle_watch, update_primary_language, update_search_index};
