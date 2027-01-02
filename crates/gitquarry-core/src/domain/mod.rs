//! Entity CRUD, centralized: every mutation of a Repo/MergeRequest/Release goes
//! through here, not scattered across `webui::*` handlers — see each
//! submodule's own doc comment for what belongs here vs. what stays in the
//! caller (CSRF, session/actor identity, audit logging, HTTP status codes).
//!
//! `User`/`Group` CRUD lives at [`crate::auth::domain`] instead: `Repo`/
//! `MergeRequest` are kernel concepts `git::ssh`/`git::http`/`mirror::*` all
//! mutate directly, so there's no single feature to own them, but
//! `User`/`Group` are auth-owned (their entity defs already live at
//! [`crate::auth::entities`]) — deliberately not moved here alongside
//! these.

pub mod commit_signature;
pub mod inbox;
pub mod issue_fields;
pub mod merge_request;
mod new_repo;
pub mod release;
pub mod remote_fork;
pub mod repo;
pub mod repo_batch;
pub mod repo_config_repair;
pub mod repo_lookup;
pub mod repo_name_repair;
pub mod repo_redirect;
pub mod repo_select;
pub mod server_settings;
pub(crate) mod tracker_catalogues;
pub mod unfinished_creation;
pub mod webhook;
pub mod workflow;
