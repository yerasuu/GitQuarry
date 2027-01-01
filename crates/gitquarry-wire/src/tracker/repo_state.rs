use serde::{Deserialize, Serialize};

/// The answer of core's `GET /_internal/repos/state`: what decides whether the
/// repo's issues, board and milestones may change.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RepoState {
    pub archived: bool,
}
