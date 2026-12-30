//! A repo's `?view=settings*` pages and the one `POST /{repo}` all of its
//! sub-forms share, driven through `webui::router` as a browser would.

mod close_issues;
mod danger_zone;
mod default_branch;
mod general;
mod identity;
mod issue_fields;
mod labels;
mod lfs_limit;
mod lost_access;
mod mirror_delete;
mod mirror_deletions;
mod mirror_diff;
mod mirror_force;
mod mirror_sync_settings;
mod mirrors;
mod move_repo;
mod notices;
mod permissions;
mod protected_branches;
mod publish_mirrors;
mod release_status;
mod release_trash;
mod required_reviewers;
mod sections;
mod support;
mod topics;
mod webhook_deliveries;
mod webhooks;
mod workflow;
