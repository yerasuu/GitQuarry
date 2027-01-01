//! Time through `/_api/v1/repos/{uid}/issues…` with a real `gitquarry-tracker` behind
//! it: whoever sees an issue is told what its time adds up to, and nobody but its
//! developers and each person about their own who logged or estimated what.

use crate::api_tracker_confidential::{Fixture, fixture, json};

use axum::http::{Method, StatusCode};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_tracker::storage::issue_events::{IssueEvent, IssueEventKind, add_issue_event};
use serde_json::{Value, json};

const READS: &[(Subject, Level)] = &[(Subject::Issues, Level::Read)];

async fn get(fx: &Fixture, bearer: &str, path: &str) -> Value {
    let page = fx.call_as(bearer, Method::GET, path, None).await;
    assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
    json(&page)
}

#[tokio::test]
async fn the_timeline_tells_who_changed_the_time_estimate_to_developers_and_to_them() {
    let fx = fixture().await;
    let kind = IssueEventKind::TimeEstimateChanged {
        from: None,
        to: Some(90),
    };
    let event = IssueEvent {
        actor: Some("bob".to_string()),
        // After his account was created, or it could be of whoever had the name before.
        created_at: "2100-01-01T00:00:00Z".to_string(),
        kind,
    };
    add_issue_event(fx.ctx.backend().as_ref(), &fx.ctx.cipher, &fx.repo, 1, &event)
        .await
        .unwrap();
    for (name, ceiling, told) in [
        ("dave", Permission::Developer, true),
        ("bob", Permission::Reporter, true),
        ("carol", Permission::Reporter, false),
        // Held to its ceiling, whatever its owner may do.
        ("dave", Permission::Reporter, false),
    ] {
        let (_, bearer) = fx.token(name, ceiling, READS).await;
        let timeline = get(&fx, &bearer, "/issues/1/timeline").await;
        let items = timeline["items"].as_array().unwrap();
        assert_eq!(items.len(), usize::from(told), "{name} up to {ceiling:?}: {timeline}");
        if let Some(item) = items.first() {
            assert_eq!(item["type"], "time_estimate_changed");
            assert_eq!(
                (&item["actor"], &item["from"], &item["to"]),
                (&json!("bob"), &Value::Null, &json!(90))
            );
        }
        assert_eq!(timeline["partial"], false, "{name}");
    }
}
