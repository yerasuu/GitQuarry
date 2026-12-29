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
    /// A kind's place in the hierarchy, 1 the highest; what [`kind_nests_under`]
    /// compares. `None` on every priority and on a kind the hierarchy doesn't
    /// restrict. A release without this field drops it on its next write of
    /// the config, which loses the rule and leaves the issues as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
}

fn choices(entries: &[(&str, &str, Option<u8>)]) -> Vec<IssueChoice> {
    entries
        .iter()
        .map(|(id, name, level)| IssueChoice {
            id: (*id).to_string(),
            name: (*name).to_string(),
            level: *level,
        })
        .collect()
}

/// Whether an issue of kind `child` may have one of kind `parent` as its
/// parent: the child's level must be deeper, skipping some allowed. An unset
/// kind, one missing from `kinds` and one with no level fit anywhere.
pub fn kind_nests_under(kinds: &[IssueChoice], child: Option<&str>, parent: Option<&str>) -> bool {
    let level = |id: Option<&str>| kinds.iter().find(|kind| Some(kind.id.as_str()) == id)?.level;
    match (level(child), level(parent)) {
        (Some(child), Some(parent)) => child > parent,
        _ => true,
    }
}

/// The deepest level whose kinds group work rather than being it: epics and
/// features by default.
const GROUPING_LEVEL: u8 = 2;

/// Whether linking an issue of `kind` to a merge request closes it on merge
/// when nobody says: yes, except for the kinds that group work, which one
/// merge request seldom finishes.
pub fn kind_closes_on_merge(kinds: &[IssueChoice], kind: Option<&str>) -> bool {
    kinds
        .iter()
        .find(|choice| Some(choice.id.as_str()) == kind)
        .and_then(|choice| choice.level)
        .is_none_or(|level| level > GROUPING_LEVEL)
}

/// What a repo that never edited its priorities offers.
pub fn default_issue_priorities() -> Vec<IssueChoice> {
    choices(&[
        ("urgent", "Urgent", None),
        ("high", "High", None),
        ("medium", "Medium", None),
        ("low", "Low", None),
    ])
}

/// What a repo that never edited its kinds offers.
pub fn default_issue_kinds() -> Vec<IssueChoice> {
    choices(&[
        ("epic", "Epic", Some(1)),
        ("feature", "Feature", Some(2)),
        ("task", "Task", Some(3)),
        ("issue", "Issue", Some(3)),
        ("bug", "Bug", Some(3)),
        ("subtask", "Subtask", Some(4)),
    ])
}

use serde::{Deserialize, Serialize};
