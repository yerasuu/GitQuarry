//! The edit versions and the error code cross the core/tracker loopback
//! additively: a binary on either side that predates them, or a newer one
//! with codes this build doesn't know, still talks to this one.

use gitquarry_wire::tracker::{EditIssueRequest, IssueSummary, ParentChange, TrackerErrorBody, TrackerErrorCode};

#[test]
fn an_edit_from_a_caller_without_versions_carries_no_precondition() {
    let req: EditIssueRequest = serde_json::from_str(
        r#"{"actor":"ann","title":"t","body":"b","labels_csv":"","assignees_csv":"","milestone":null}"#,
    )
    .unwrap();
    assert_eq!(req.expected_version, None);
    let sent = serde_json::to_value(&req).unwrap();
    assert!(sent.get("expected_version").is_none(), "{sent}");
}

#[test]
fn an_edit_that_names_no_parent_keeps_it_and_one_that_clears_it_says_so() {
    let mut req: EditIssueRequest = serde_json::from_str(
        r#"{"actor":"ann","title":"t","body":"b","labels_csv":"","assignees_csv":"","milestone":null}"#,
    )
    .unwrap();
    assert_eq!(req.parent, None);
    assert!(serde_json::to_value(&req).unwrap().get("parent").is_none());
    for change in [ParentChange::Clear, ParentChange::Set(7)] {
        req.parent = Some(change);
        let read: EditIssueRequest = serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
        assert_eq!(read.parent, Some(change));
    }
}

#[test]
fn a_summary_from_a_tracker_without_versions_reads_as_none() {
    let summary: IssueSummary = serde_json::from_str(r#"{"number":1,"title":"t"}"#).unwrap();
    assert_eq!(summary.version, None);
}

#[test]
fn an_error_body_reads_with_no_code_or_one_from_a_newer_tracker() {
    let plain: TrackerErrorBody = serde_json::from_str(r#"{"error":"no"}"#).unwrap();
    assert_eq!(plain.code, None);
    let conflict: TrackerErrorBody = serde_json::from_str(r#"{"error":"no","code":"edit_conflict"}"#).unwrap();
    assert_eq!(conflict.code, Some(TrackerErrorCode::EditConflict));
    let newer: TrackerErrorBody = serde_json::from_str(r#"{"error":"no","code":"locked"}"#).unwrap();
    assert_eq!(newer.code, Some(TrackerErrorCode::Unknown));
}
