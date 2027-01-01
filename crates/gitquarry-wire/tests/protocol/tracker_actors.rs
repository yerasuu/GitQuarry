//! Every loopback request that changes an issue names who made the change,
//! and a request without one is refused rather than recorded as nobody.

use gitquarry_wire::tracker::{
    EditIssueRelationsRequest, IssueChangeRequest, IssueFieldChange, MoveBoardCardRequest, TransitionIssueRequest,
};

#[test]
fn a_change_carries_its_actor_beside_the_operation() {
    let req = IssueChangeRequest {
        actor: "ann".to_string(),
        change: IssueFieldChange::AddLabel("bug".to_string()),
        confirmed_version: None,
    };
    assert_eq!(
        serde_json::to_value(&req).unwrap(),
        serde_json::json!({"actor": "ann", "change": {"op": "add_label", "value": "bug"}})
    );
}

#[test]
fn a_change_in_the_shape_before_actors_is_refused() {
    let old = r#"{"op":"add_label","value":"bug"}"#;
    assert!(serde_json::from_str::<IssueChangeRequest>(old).is_err());
}

#[test]
fn transitions_relations_and_card_moves_without_an_actor_are_refused() {
    assert!(serde_json::from_str::<TransitionIssueRequest>(r#"{"state":"done"}"#).is_err());
    assert!(serde_json::from_str::<EditIssueRelationsRequest>(r#"{"blocks":[]}"#).is_err());
    assert!(serde_json::from_str::<MoveBoardCardRequest>(r#"{"to_column_index":1}"#).is_err());
}
