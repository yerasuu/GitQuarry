//! Issues, boards and milestones.

#[path = "../common/mod.rs"]
mod common;
#[path = "../counting/mod.rs"]
mod counting;
mod domain_board;
mod domain_board_columns;
mod domain_board_duplicates;
mod domain_board_workflow;
mod domain_issue;
mod domain_issue_change;
mod domain_issue_conflict;
mod domain_issue_events;
mod domain_issue_fields;
mod domain_issue_index;
mod domain_issue_levels;
mod domain_issue_merge_links;
mod domain_issue_moderation;
mod domain_issue_notices;
mod domain_issue_questions;
mod domain_issue_related;
mod domain_issue_relations;
mod domain_issue_relations_reach;
mod domain_issue_subtasks;
mod domain_issue_time;
mod domain_issue_workflow;
mod domain_milestone;
mod domain_milestone_counts;

/// Stores a board with no columns, for tests that lay out their own.
pub async fn blank_board(
    state: &gitquarry_tracker::state::TrackerState,
    target: &gitquarry_tracker::state::TrackerTarget,
) {
    let board = gitquarry_tracker::storage::board::Board::default();
    let cas =
        gitquarry_tracker::storage::board::put_board(state.backend.as_ref(), &state.cipher, &target.uid, &board, None)
            .await
            .unwrap();
    assert_eq!(cas, s3db::Cas::Ok);
}
mod signed;
