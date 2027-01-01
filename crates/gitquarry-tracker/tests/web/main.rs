//! Storage and the HTTP surface.

#[path = "../common/mod.rs"]
mod common;
#[path = "../counting/mod.rs"]
mod counting;
mod storage_confidential;
mod storage_issues;
mod storage_listing;
mod storage_milestones;
mod storage_questions;
mod storage_time;
mod web;
mod web_archived;
mod web_confidential;
mod web_confidential_board;
mod web_confidential_kept;
mod web_confidential_links;
mod web_confidential_marks;
mod web_confidential_milestones;
mod web_confidential_publish;
mod web_damaged_issues;
mod web_issue_listing;
mod web_leak_matrix;
mod web_questions;
mod web_router;
mod web_time;
mod web_token;
mod web_viewer;
