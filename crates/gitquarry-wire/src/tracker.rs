//! DTOs crossing the `gitquarry-webui` ↔ `gitquarry-tracker` loopback
//! boundary (`docs/tracker-binary-split-concept.md`) — issue/board/milestone
//! read shapes plus their write requests, each write request carrying the
//! already-decided actor explicitly since `gitquarry-tracker` itself has no
//! session/CSRF concept of its own (`webui` is the only caller, and it
//! already did the permission check before reaching here).

pub mod board;
pub mod error;
pub mod events;
pub mod issue_events;
pub mod issue_time;
pub mod issues;
pub mod milestones;
pub mod notices;
pub mod query;
pub mod questions;
pub mod repo_state;
pub mod viewer;
pub mod workflow;

pub use board::*;
pub use error::*;
pub use events::*;
pub use issue_events::*;
pub use issue_time::*;
pub use issues::*;
pub use milestones::*;
pub use notices::*;
pub use query::*;
pub use questions::*;
pub use repo_state::*;
pub use viewer::*;
pub use workflow::*;
