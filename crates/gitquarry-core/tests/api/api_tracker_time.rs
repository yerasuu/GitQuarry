//! Time through `/_api/v1/repos/{uid}/issues…` with a real `gitquarry-tracker` behind
//! it: whoever sees an issue is told what its time adds up to, and nobody but its
//! developers and each person about their own who logged or estimated what.

use crate::api_tracker_confidential::{Fixture, fixture, json};

use axum::http::{Method, StatusCode};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_test_support::Page;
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

async fn patch(fx: &Fixture, bearer: &str, path: &str, body: Value) -> Page {
    fx.call_as(bearer, Method::PATCH, path, Some(&body)).await
}

fn assert_error(page: &Page, status: StatusCode, code: &str, what: &str) {
    assert_eq!(page.status, status, "{what}: {}", page.body);
    assert_eq!(json(page)["code"], code, "{what}");
}

#[tokio::test]
async fn a_time_estimate_is_set_with_the_rest_of_an_edit_and_leaves_its_event() {
    let fx = fixture().await;
    let before = get(&fx, &fx.bearer, "/issues/1").await;
    assert_eq!(before["time_estimate"], Value::Null);
    let change = json!({ "title": "uno", "time_estimate": 90 });
    for (path, stored) in [("/issues/1?dry_run=true", Value::Null), ("/issues/1", json!(90))] {
        let page = patch(&fx, &fx.bearer, path, change.clone()).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(json(&page)["time_estimate"], 90, "{path}");
        assert_eq!(
            get(&fx, &fx.bearer, "/issues/1").await["time_estimate"],
            stored,
            "{path}"
        );
    }
    // Left out, it stays.
    let page = patch(&fx, &fx.bearer, "/issues/1", json!({ "title": "one" })).await;
    assert_eq!(json(&page)["time_estimate"], 90, "{}", page.body);
    let clear = json!({ "operations": [{ "op": "edit", "number": 1, "time_estimate": null }] });
    let page = fx
        .call_as(&fx.bearer, Method::POST, "/issues/batch", Some(&clear))
        .await;
    assert_eq!(
        json(&page)["results"][0]["body"]["time_estimate"],
        Value::Null,
        "{}",
        page.body
    );

    let timeline = get(&fx, &fx.bearer, "/issues/1/timeline").await;
    let items = timeline["items"].as_array().unwrap().iter();
    let changes: Vec<_> = items
        .filter(|item| item["type"] == "time_estimate_changed")
        .map(|item| (item["actor"].clone(), item["from"].clone(), item["to"].clone()))
        .collect();
    let alice = json!("alice");
    assert_eq!(
        changes,
        [(alice.clone(), Value::Null, json!(90)), (alice, json!(90), Value::Null)]
    );
}

#[tokio::test]
async fn a_time_estimate_out_of_bounds_or_from_whoever_may_not_edit_is_refused() {
    let fx = fixture().await;
    for minutes in [json!(0), json!(600_001), json!(-5), json!(1.5), json!("90")] {
        for dry_run in ["?dry_run=true", ""] {
            let path = format!("/issues/1{dry_run}");
            let page = patch(&fx, &fx.bearer, &path, json!({ "time_estimate": minutes })).await;
            assert_error(
                &page,
                StatusCode::BAD_REQUEST,
                "invalid_parameter",
                &minutes.to_string(),
            );
        }
    }
    let ninety = json!({ "time_estimate": 90 });
    let writes = &[(Subject::Issues, Level::Write)];
    for (name, ceiling, levels) in [
        ("bob", Permission::Reporter, &writes[..]),
        ("dave", Permission::Reporter, writes),
        ("dave", Permission::Developer, READS),
    ] {
        let (_, bearer) = fx.token(name, ceiling, levels).await;
        let page = patch(&fx, &bearer, "/issues/1", ninety.clone()).await;
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", name);
    }
    for dry_run in ["?dry_run=true", ""] {
        let page = fx
            .hidden_as_missing(
                Method::PATCH,
                &format!("/issues/N{dry_run}"),
                Some(r#"{"time_estimate":90}"#),
            )
            .await;
        assert_error(&page, StatusCode::NOT_FOUND, "not_found", "a hidden issue");
    }
    assert_eq!(get(&fx, &fx.bearer, "/issues/1").await["time_estimate"], Value::Null);
}
