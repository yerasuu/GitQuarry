//! Response-shape converters from storage/domain types to the wire DTOs
//! every handler answers with.

use crate::domain::{issue, milestone};
use crate::storage::board::{Board, BoardCard, BoardColumn, CardRef};
use crate::storage::issue_events::{IssueEvent, IssueEventKind};
use crate::storage::issues::{CloseReason, IssueComment, IssueMeta, IssueStatus};
use crate::storage::milestones::{MilestoneMeta, MilestoneStatus};
use gitquarry_wire::tracker::*;

pub(super) fn issue_summary(issue: IssueMeta, states: &[WorkflowState]) -> IssueSummary {
    IssueSummary {
        status: status_dto(issue.status(states)),
        state: issue.state_id().to_string(),
        number: issue.number,
        title: issue.title,
        body: issue.body,
        author: issue.author,
        author_uid: issue.author_uid,
        assignees: issue.assignees,
        assignee_uids: issue.assignee_uids,
        labels: issue.labels,
        milestone: issue.milestone,
        parent: issue.parent,
        blocks: issue.blocks,
        blocked_by: issue.blocked_by,
        estimate: issue.estimate,
        time_estimate: issue.time_estimate,
        priority: issue.priority,
        kind: issue.kind,
        created_at: issue.created_at,
        updated_at: issue.updated_at,
        closed_by: issue.closed_by,
        closed_at: issue.closed_at,
        close_reason: issue.close_reason.map(|reason| match reason {
            CloseReason::Manual => CloseReasonDto::Manual,
            CloseReason::MergeRequest { number } => CloseReasonDto::MergeRequest { number },
            CloseReason::Unknown => CloseReasonDto::Unknown,
        }),
        locked: issue.locked,
        pinned: issue.pinned,
        confidential: issue.confidential,
        version: None,
    }
}

fn status_dto(status: IssueStatus) -> gitquarry_wire::tracker::IssueStatus {
    match status {
        IssueStatus::Open => gitquarry_wire::tracker::IssueStatus::Open,
        IssueStatus::Closed => gitquarry_wire::tracker::IssueStatus::Closed,
    }
}

pub(super) fn issue_ref_dto(issue: issue::IssueRef) -> IssueRefDto {
    IssueRefDto {
        number: issue.number,
        title: issue.title,
        status: status_dto(issue.status),
        kind: issue.kind,
        confidential: issue.confidential,
        child: issue.child.map(|child| IssueChildDto {
            assignees: child.assignees,
            estimate: child.estimate,
            around: child.around.map(|around| IssueChildAroundDto {
                blocked: around.blocked,
                closed: around.closed,
                total: around.total,
            }),
        }),
    }
}

pub(super) fn issue_refs_dto(refs: issue::IssueRefs) -> IssueRefsDto {
    IssueRefsDto {
        issues: refs.issues.into_iter().map(issue_ref_dto).collect(),
        partial: refs.partial,
    }
}

pub(super) fn merge_request_issues_dto(linked: issue::MergeRequestIssues) -> MergeRequestIssuesDto {
    MergeRequestIssuesDto {
        issues: linked
            .issues
            .into_iter()
            .map(|linked| MergeRequestIssueDto {
                issue: issue_ref_dto(linked.issue),
                linked: linked.linked,
                by_keyword: linked.by_keyword,
                closes: linked.closes,
            })
            .collect(),
        partial: linked.partial,
        unreadable: linked.unreadable,
    }
}

pub(super) fn comment_dto(id: String, comment: IssueComment, version: Option<String>) -> IssueCommentDto {
    IssueCommentDto {
        id,
        author: comment.author,
        author_uid: comment.author_uid,
        body: comment.body,
        created_at: comment.created_at,
        version,
    }
}

pub(super) fn issue_event_dto(id: String, event: IssueEvent) -> IssueEventDto {
    let kind = match event.kind {
        IssueEventKind::Renamed { from, to } => IssueEventKindDto::Renamed { from, to },
        IssueEventKind::Labeled { label } => IssueEventKindDto::Labeled { label },
        IssueEventKind::Unlabeled { label } => IssueEventKindDto::Unlabeled { label },
        IssueEventKind::Assigned { user } => IssueEventKindDto::Assigned { user },
        IssueEventKind::Unassigned { user } => IssueEventKindDto::Unassigned { user },
        IssueEventKind::MilestoneChanged { from, to } => IssueEventKindDto::MilestoneChanged { from, to },
        IssueEventKind::PriorityChanged { from, to } => IssueEventKindDto::PriorityChanged { from, to },
        IssueEventKind::KindChanged { from, to } => IssueEventKindDto::KindChanged { from, to },
        IssueEventKind::EstimateChanged { from, to } => IssueEventKindDto::EstimateChanged { from, to },
        IssueEventKind::TimeEstimateChanged { from, to } => IssueEventKindDto::TimeEstimateChanged { from, to },
        IssueEventKind::Closed { state } => IssueEventKindDto::Closed { state },
        IssueEventKind::ClosedByMergeRequest { number } => IssueEventKindDto::ClosedByMergeRequest { number },
        IssueEventKind::ReferencedByMergeRequest { number } => IssueEventKindDto::ReferencedByMergeRequest { number },
        IssueEventKind::Reopened { state } => IssueEventKindDto::Reopened { state },
        IssueEventKind::StateChanged { from, to } => IssueEventKindDto::StateChanged { from, to },
        IssueEventKind::ParentChanged { from, to } => IssueEventKindDto::ParentChanged { from, to },
        IssueEventKind::BlocksAdded { issue } => IssueEventKindDto::BlocksAdded { issue },
        IssueEventKind::BlocksRemoved { issue } => IssueEventKindDto::BlocksRemoved { issue },
        IssueEventKind::BlockedByAdded { issue } => IssueEventKindDto::BlockedByAdded { issue },
        IssueEventKind::BlockedByRemoved { issue } => IssueEventKindDto::BlockedByRemoved { issue },
        IssueEventKind::RelatedAdded { issue } => IssueEventKindDto::RelatedAdded { issue },
        IssueEventKind::RelatedRemoved { issue } => IssueEventKindDto::RelatedRemoved { issue },
        IssueEventKind::MergeRequestLinked { number, closes } => {
            IssueEventKindDto::MergeRequestLinked { number, closes }
        }
        IssueEventKind::MergeRequestUnlinked { number } => IssueEventKindDto::MergeRequestUnlinked { number },
        IssueEventKind::Locked => IssueEventKindDto::Locked,
        IssueEventKind::Unlocked => IssueEventKindDto::Unlocked,
        IssueEventKind::Pinned => IssueEventKindDto::Pinned,
        IssueEventKind::Unpinned => IssueEventKindDto::Unpinned,
        IssueEventKind::MadeConfidential => IssueEventKindDto::MadeConfidential,
        IssueEventKind::MadePublic => IssueEventKindDto::MadePublic,
        IssueEventKind::Unknown => IssueEventKindDto::Unknown,
    };
    IssueEventDto {
        id,
        actor: event.actor,
        created_at: event.created_at,
        kind,
    }
}

pub(super) fn milestone_summary(m: MilestoneMeta) -> MilestoneSummaryDto {
    let overdue = milestone::is_overdue(&m, &milestone::today());
    let version = Some(milestone::version(&m));
    MilestoneSummaryDto {
        number: m.number,
        title: m.title,
        description: m.description,
        due_date: m.due_date,
        start_date: m.start_date,
        overdue,
        status: match m.status {
            MilestoneStatus::Open => gitquarry_wire::tracker::MilestoneStatus::Open,
            MilestoneStatus::Closed => gitquarry_wire::tracker::MilestoneStatus::Closed,
        },
        open_issues: m.open_issues,
        closed_issues: m.closed_issues,
        time: None,
        created_at: m.created_at,
        updated_at: m.updated_at,
        version,
    }
}

pub(super) fn card_ref_from(dto: CardRefDto) -> CardRef {
    match dto {
        CardRefDto::Issue(n) => CardRef::Issue(n),
        CardRefDto::MergeRequest(n) => CardRef::MergeRequest(n),
        CardRefDto::Note(t) => CardRef::Note(t),
    }
}

fn card_ref_dto(card: CardRef) -> CardRefDto {
    match card {
        CardRef::Issue(n) => CardRefDto::Issue(n),
        CardRef::MergeRequest(n) => CardRefDto::MergeRequest(n),
        CardRef::Note(t) => CardRefDto::Note(t),
    }
}

pub(super) fn board_dto(board: Board) -> BoardStateDto {
    BoardStateDto {
        columns: board
            .columns
            .into_iter()
            .map(|c: BoardColumn| BoardColumnDto {
                name: c.name,
                bound_state: c.bound_state,
                wip_limit: c.wip_limit,
                cards: c
                    .cards
                    .into_iter()
                    .map(|card: BoardCard| BoardCardDto {
                        id: card.id,
                        card: card_ref_dto(card.card),
                    })
                    .collect(),
            })
            .collect(),
        next_card_id: board.next_card_id,
    }
}
