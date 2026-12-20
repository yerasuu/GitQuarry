/// The id every issue written before workflow states existed is in while
/// open, and the non-terminal half of [`default_workflow_states`].
pub const OPEN_STATE_ID: &str = "open";
/// The closed counterpart of [`OPEN_STATE_ID`].
pub const CLOSED_STATE_ID: &str = "closed";

/// One state of a repo's issue workflow, stored in core's
/// `RepoConfig.workflow_states` and read by tracker over
/// `GET /_internal/repos/workflow-states`. `id` never changes once created
/// (issues store it), `name` is free to rename. Whether an issue counts as
/// open or closed (milestone counters, the open/closed filters, `closes #N`)
/// is `terminal`, nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowState {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub terminal: bool,
}

/// What a repo that never edited its workflow uses: the `open`/`closed` pair
/// issues had before states were configurable, so such a repo behaves
/// exactly as it did.
pub fn default_workflow_states() -> Vec<WorkflowState> {
    vec![
        WorkflowState {
            id: OPEN_STATE_ID.to_string(),
            name: "Open".to_string(),
            terminal: false,
        },
        WorkflowState {
            id: CLOSED_STATE_ID.to_string(),
            name: "Closed".to_string(),
            terminal: true,
        },
    ]
}

/// One entry of a repo's issue priorities or kinds, stored in core's
/// `RepoConfig.issue_priorities`/`issue_kinds`. Same contract as
/// [`WorkflowState`]: issues store `id`, so it never changes once created,
/// and `name` is free to rename. In the priority list, list order is
/// priority order, first highest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueChoice {
    pub id: String,
    pub name: String,
}

fn choices(entries: &[(&str, &str)]) -> Vec<IssueChoice> {
    entries
        .iter()
        .map(|(id, name)| IssueChoice {
            id: (*id).to_string(),
            name: (*name).to_string(),
        })
        .collect()
}

/// What a repo that never edited its priorities offers.
pub fn default_issue_priorities() -> Vec<IssueChoice> {
    choices(&[
        ("urgent", "Urgent"),
        ("high", "High"),
        ("medium", "Medium"),
        ("low", "Low"),
    ])
}

/// What a repo that never edited its kinds offers.
pub fn default_issue_kinds() -> Vec<IssueChoice> {
    choices(&[("bug", "Bug"), ("feature", "Feature"), ("task", "Task")])
}

use serde::{Deserialize, Serialize};
