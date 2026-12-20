#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MilestoneStatus {
    #[default]
    Open,
    Closed,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MilestoneSummaryDto {
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub due_date: String,
    /// `YYYY-MM-DD`, empty when the milestone has no start date; an older
    /// tracker omits it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_date: String,
    /// Open and past its `due_date`; computed by tracker so every reader
    /// agrees on the day. An older tracker omits it, which reads as `false`.
    #[serde(default)]
    pub overdue: bool,
    #[serde(default)]
    pub status: MilestoneStatus,
    #[serde(default)]
    pub open_issues: u32,
    #[serde(default)]
    pub closed_issues: u32,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMilestoneRequest {
    pub title: String,
    pub description: String,
    pub due_date: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditMilestoneRequest {
    pub title: String,
    pub description: String,
    pub due_date: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_date: String,
}

use serde::{Deserialize, Serialize};
