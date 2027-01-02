//! Time through `/_api/v1/repos/{uid}/issues…` with a real `gitquarry-tracker` behind
//! it: whoever sees an issue is told what its time adds up to, and nobody but its
//! developers and each person about their own who logged or estimated what.

use crate::api_tracker_confidential::{Fixture, fixture, json};

use axum::http::{Method, StatusCode};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::storage::audit;
use gitquarry_test_support::Page;
use gitquarry_tracker::storage::issue_events::{IssueEvent, IssueEventKind, add_issue_event};
use s3db::{Cas, Collection};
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

const WRITES: &[(Subject, Level)] = &[(Subject::Issues, Level::Write)];
const DAY: &str = "2026-12-30";

fn spent(minutes: u32, note: &str) -> Value {
    json!({ "minutes": minutes, "day": DAY, "note": note })
}

async fn assign(fx: &Fixture, names: &[&str]) {
    let page = patch(fx, &fx.bearer, "/issues/1", json!({ "assignees": names })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

async fn log(fx: &Fixture, bearer: &str, body: &Value) -> Value {
    let page = fx.call_as(bearer, Method::POST, "/issues/1/time", Some(body)).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    json(&page)
}

fn entry(logged: &Value) -> String {
    format!("/issues/1/time/{}", logged["id"].as_str().unwrap())
}

/// `dave`, a developer, and `bob`, a reporter it is assigned to, have logged time on
/// issue 1. Their bearers, and the entry of each.
async fn logged(fx: &Fixture) -> [(String, Value); 2] {
    assign(fx, &["bob"]).await;
    let dave = fx.token("dave", Permission::Developer, WRITES).await.1;
    let bob = fx.token("bob", Permission::Reporter, WRITES).await.1;
    let daves = log(fx, &dave, &spent(90, "pairing")).await;
    let bobs = log(fx, &bob, &spent(30, "reading")).await;
    [(dave, daves), (bob, bobs)]
}

#[tokio::test]
async fn the_detail_of_the_time_is_only_for_a_developer_and_for_whose_it_is() {
    let fx = fixture().await;
    let [(dave, daves), (bob, bobs)] = logged(&fx).await;
    assert_eq!(
        (
            &bobs["user"],
            &bobs["issue"],
            &bobs["minutes"],
            &bobs["day"],
            &bobs["note"]
        ),
        (&json!("bob"), &json!(1), &json!(30), &json!(DAY), &json!("reading"))
    );
    let carol = fx.token("carol", Permission::Reporter, READS).await.1;
    let reads = fx.token("dave", Permission::Developer, READS).await.1;
    // Held to its ceiling, whatever its owner may do.
    let capped = fx.token("dave", Permission::Reporter, READS).await.1;
    for (bearer, read) in [
        (&dave, vec![&daves, &bobs]),
        (&reads, vec![&daves, &bobs]),
        (&bob, vec![&bobs]),
        (&capped, vec![&daves]),
        (&carol, vec![]),
    ] {
        let page = get(&fx, bearer, "/issues/1/time").await;
        assert_eq!(
            page,
            json!({
                "time_spent": 120, "time_estimate": null, "items": read, "next_cursor": null, "unreadable": 0,
            })
        );
    }
}

#[tokio::test]
async fn entries_are_read_in_pages() {
    let fx = fixture().await;
    let [(dave, daves), (bob, bobs)] = logged(&fx).await;
    let first = get(&fx, &dave, "/issues/1/time?limit=1").await;
    assert_eq!((&first["items"], &first["time_spent"]), (&json!([daves]), &json!(120)));
    let cursor = first["next_cursor"].as_str().unwrap();
    let path = format!("/issues/1/time?limit=1&cursor={cursor}");
    let second = get(&fx, &dave, &path).await;
    assert_eq!(
        (&second["items"], &second["next_cursor"]),
        (&json!([bobs]), &Value::Null)
    );
    // No cursor tells whoever reads only their own that there is more.
    let his = get(&fx, &bob, "/issues/1/time?limit=1").await;
    assert_eq!((&his["items"], &his["next_cursor"]), (&json!([bobs]), &Value::Null));
    let page = fx.call_as(&bob, Method::GET, &path, None).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_cursor", "another token's");
}

#[tokio::test]
async fn time_is_logged_by_developers_and_assignees_with_a_token_that_writes() {
    let fx = fixture().await;
    assign(&fx, &["bob"]).await;
    for (name, ceiling, levels) in [
        ("carol", Permission::Reporter, WRITES),
        ("dave", Permission::Reporter, WRITES),
        ("bob", Permission::Reporter, READS),
    ] {
        let bearer = fx.token(name, ceiling, levels).await.1;
        for path in ["/issues/1/time?dry_run=true", "/issues/1/time"] {
            let page = fx.call_as(&bearer, Method::POST, path, Some(&spent(5, ""))).await;
            assert_error(&page, StatusCode::FORBIDDEN, "forbidden", name);
        }
    }
    let bob = fx.token("bob", Permission::Reporter, WRITES).await.1;
    let page = fx
        .call_as(&bob, Method::POST, "/issues/1/time?dry_run=true", Some(&spent(5, "")))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let preview = json(&page);
    assert_eq!((&preview["id"], &preview["minutes"]), (&Value::Null, &json!(5)));
    assert_eq!(get(&fx, &fx.bearer, "/issues/1/time").await["items"], json!([]));
}

#[tokio::test]
async fn time_out_of_bounds_is_refused() {
    let fx = fixture().await;
    let logged = log(&fx, &fx.bearer, &spent(5, "")).await;
    for bad in [
        json!({ "minutes": 0, "day": DAY }),
        json!({ "minutes": 1441, "day": DAY }),
        json!({ "minutes": -1, "day": DAY }),
        json!({ "minutes": 1.5, "day": DAY }),
        json!({ "minutes": 5, "day": "2100-01-01" }),
        json!({ "minutes": 5, "day": "2026-02-30" }),
        json!({ "minutes": 5, "day": "" }),
        json!({ "minutes": 5, "day": DAY, "note": "a".repeat(501) }),
        json!({ "minutes": 5, "day": DAY, "user": "bob" }),
    ] {
        for (method, path) in [
            (Method::POST, "/issues/1/time".to_string()),
            (Method::PATCH, entry(&logged)),
        ] {
            let page = fx.call_as(&fx.bearer, method, &path, Some(&bad)).await;
            assert_error(
                &page,
                StatusCode::BAD_REQUEST,
                "invalid_parameter",
                &format!("{path} {bad}"),
            );
        }
    }
    for missing in [json!({ "minutes": 5 }), json!({ "day": DAY })] {
        let page = fx
            .call_as(&fx.bearer, Method::POST, "/issues/1/time", Some(&missing))
            .await;
        assert_error(
            &page,
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
            &missing.to_string(),
        );
    }
    assert_eq!(get(&fx, &fx.bearer, "/issues/1/time").await["items"], json!([logged]));
}

#[tokio::test]
async fn an_entry_is_edited_by_whose_it_is_and_by_nobody_else() {
    let fx = fixture().await;
    let [(dave, daves), (bob, bobs)] = logged(&fx).await;
    let change = json!({ "minutes": 45 });
    let page = patch(&fx, &dave, &entry(&bobs), change.clone()).await;
    assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "a developer");
    let page = patch(&fx, &bob, &entry(&daves), change.clone()).await;
    assert_error(&page, StatusCode::NOT_FOUND, "not_found", "somebody else's");
    let never = "/issues/1/time/00000000000000000000000000000001-0123abcd";
    let missing = patch(&fx, &bob, never, change.clone()).await;
    assert_eq!(page.body, missing.body, "it tells that the entry is there");
    let page = patch(&fx, &bob, "/issues/1/time/..%2Fx", change.clone()).await;
    assert_error(&page, StatusCode::NOT_FOUND, "not_found", "no id");

    // It stays his once the issue isn't.
    assign(&fx, &[]).await;
    for (query, stored) in [("?dry_run=true", 30), ("", 45)] {
        let page = patch(&fx, &bob, &format!("{}{query}", entry(&bobs)), change.clone()).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let edited = json(&page);
        assert_eq!((&edited["minutes"], &edited["note"]), (&json!(45), &json!("reading")));
        assert!(edited["edited_at"].is_string(), "{edited}");
        let read = get(&fx, &bob, "/issues/1/time").await;
        assert_eq!(read["items"][0]["minutes"], stored, "{query}");
    }
    let page = patch(&fx, &bob, &entry(&bobs), json!({ "note": "" })).await;
    assert_eq!(json(&page)["note"], "", "{}", page.body);
}

#[tokio::test]
async fn deleting_time_is_audited_with_whose_it_was_and_none_of_what_it_said() {
    let fx = fixture().await;
    let [(dave, daves), (bob, bobs)] = logged(&fx).await;
    let page = fx.call_as(&bob, Method::DELETE, &entry(&daves), None).await;
    assert_error(&page, StatusCode::NOT_FOUND, "not_found", "somebody else's");
    let dry = format!("{}?dry_run=true", entry(&bobs));
    for (path, left) in [(dry, 2), (entry(&bobs), 1)] {
        let page = fx.call_as(&dave, Method::DELETE, &path, None).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(json(&page), bobs);
        let read = get(&fx, &dave, "/issues/1/time").await;
        assert_eq!(read["items"].as_array().unwrap().len(), left, "{path}");
    }
    let page = fx.call_as(&dave, Method::DELETE, &entry(&bobs), None).await;
    assert_error(&page, StatusCode::NOT_FOUND, "not_found", "twice");
    let page = patch(&fx, &dave, &entry(&daves), json!({ "minutes": 77 })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let bob_uid = access::get_user(fx.ctx.backend().as_ref(), &fx.ctx.cipher, "bob").await;
    let bob_uid = bob_uid.unwrap().0.unwrap().uid;
    let trail = audit::list_recent(&fx.ctx.backend(), &fx.ctx.cipher).await.unwrap();
    let mut told: Vec<_> = trail
        .iter()
        .filter(|e| e.action.starts_with("issue.time."))
        .map(|e| {
            assert_eq!(e.target, "alice/proj#1");
            // `by=token:{uid}` goes before it.
            let (_, detail) = e.detail.as_deref().unwrap().split_once(' ').unwrap();
            (e.actor.clone(), e.action.clone(), detail.to_string())
        })
        .collect();
    told.sort();
    let id = |logged: &Value| logged["id"].as_str().unwrap().to_string();
    let line = |actor: &str, action: &str, detail: String| (actor.to_string(), action.to_string(), detail);
    assert_eq!(
        told,
        [
            line("bob", "issue.time.log", format!("time {}", id(&bobs))),
            line(
                "dave",
                "issue.time.delete",
                format!("time {} of bob ({bob_uid})", id(&bobs))
            ),
            line("dave", "issue.time.edit", format!("time {}", id(&daves))),
            line("dave", "issue.time.log", format!("time {}", id(&daves))),
        ]
    );
}

#[tokio::test]
async fn a_damaged_entry_is_deleted_by_a_developer_and_answered_blank() {
    let fx = fixture().await;
    let [(dave, _), (bob, _)] = logged(&fx).await;
    let entries = Collection::new_owned(format!("repos/{}/issue-time", fx.repo)).without_history();
    let id = format!("{:032}-0123abcd", 5);
    let (backend, name) = (fx.ctx.backend(), format!("1-{id}"));
    let put = entries.put(backend.as_ref(), &fx.ctx.cipher, &name, &"not an entry", None);
    assert_eq!(put.await.unwrap(), Cas::Ok);

    let path = format!("/issues/1/time/{id}");
    let page = fx.call_as(&bob, Method::DELETE, &path, None).await;
    assert_error(&page, StatusCode::NOT_FOUND, "not_found", "a reporter");
    let page = fx.call_as(&dave, Method::DELETE, &path, None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer = json(&page);
    assert_eq!((&answer["id"], &answer["minutes"]), (&json!(id), &json!(0)), "{answer}");
    let trail = audit::list_recent(&fx.ctx.backend(), &fx.ctx.cipher).await.unwrap();
    let deleted = trail.iter().find(|e| e.action == "issue.time.delete").unwrap();
    let detail = deleted.detail.as_deref().unwrap();
    assert!(detail.ends_with(&format!("time {id}, damaged")), "{detail}");
}

#[tokio::test]
async fn the_time_of_a_hidden_issue_answers_as_that_of_a_missing_one() {
    let fx = fixture().await;
    let id = "00000000000000000000000000000001-0123abcd";
    let body = r#"{"minutes":5,"day":"2026-12-30"}"#;
    for (method, path, body) in [
        (Method::GET, "/issues/N/time".to_string(), None),
        (Method::POST, "/issues/N/time".to_string(), Some(body)),
        (Method::POST, "/issues/N/time?dry_run=true".to_string(), Some(body)),
        (Method::PATCH, format!("/issues/N/time/{id}"), Some(body)),
        (Method::DELETE, format!("/issues/N/time/{id}"), None),
    ] {
        let page = fx.hidden_as_missing(method, &path, body).await;
        assert_error(&page, StatusCode::NOT_FOUND, "not_found", &path);
    }
    // Reading confidential issues is not enough to write to one.
    for (confidential, status) in [
        (Level::Read, StatusCode::NOT_FOUND),
        (Level::Write, StatusCode::CREATED),
    ] {
        let levels = [
            (Subject::Issues, Level::Write),
            (Subject::ConfidentialIssues, confidential),
        ];
        let bearer = fx.token("dave", Permission::Developer, &levels).await.1;
        let page = fx
            .call_as(&bearer, Method::POST, "/issues/2/time", Some(&spent(5, "")))
            .await;
        assert_eq!(page.status, status, "{}", page.body);
        assert_eq!(get(&fx, &bearer, "/issues/2/time").await["time_estimate"], Value::Null);
    }
}

#[tokio::test]
async fn whoever_takes_the_name_of_a_deleted_account_gets_none_of_its_time() {
    let fx = fixture().await;
    let [_, (_, bobs)] = logged(&fx).await;
    user::delete(&fx.ctx, "bob").await.unwrap();
    fx.join("bob", Permission::Reporter).await;
    let second = fx.token("bob", Permission::Reporter, WRITES).await.1;
    assert_eq!(get(&fx, &second, "/issues/1/time").await["items"], json!([]));
    for method in [Method::PATCH, Method::DELETE] {
        let page = fx.call_as(&second, method, &entry(&bobs), Some(&json!({}))).await;
        assert_error(&page, StatusCode::NOT_FOUND, "not_found", "the first one's");
    }
    let page = fx
        .call_as(&second, Method::POST, "/issues/1/time", Some(&spent(5, "")))
        .await;
    assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "not who it is assigned to");
}

#[tokio::test]
async fn an_issue_tells_its_total_to_whoever_asks_for_it() {
    let fx = fixture().await;
    logged(&fx).await;
    let carol = fx.token("carol", Permission::Reporter, READS).await.1;
    let time = |issue: &Value| (issue["time_spent"].clone(), issue["time_partial"].clone());
    let untold = (Value::Null, Value::Null);
    let asked = get(&fx, &carol, "/issues/1?time=true").await;
    assert_eq!(time(&asked), (json!(120), json!(false)));
    assert!(!asked.to_string().contains("pairing"), "{asked}");
    for query in ["", "?time=false"] {
        let issue = get(&fx, &carol, &format!("/issues/1{query}")).await;
        assert_eq!(time(&issue), untold, "{query}");
    }
    let listed = get(&fx, &carol, "/issues").await;
    assert!(listed["items"].as_array().unwrap().iter().all(|i| time(i) == untold));
    for path in ["/issues/1?time=yes", "/milestones/1?time="] {
        let page = fx.call_as(&carol, Method::GET, path, None).await;
        assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", path);
    }
    let page = fx.hidden_as_missing(Method::GET, "/issues/N?time=true", None).await;
    assert_error(&page, StatusCode::NOT_FOUND, "not_found", "a hidden issue");
}

#[tokio::test]
async fn logging_time_leaves_the_etag_of_an_issue_as_it_was() {
    let fx = fixture().await;
    let tag = async |path| {
        let page = fx.call_as(&fx.bearer, Method::GET, path, None).await;
        page.headers["etag"].clone()
    };
    let before = tag("/issues/1").await;
    log(&fx, &fx.bearer, &spent(5, "")).await;
    assert_eq!(tag("/issues/1?time=true").await, before);
    assert_eq!(tag("/issues/1").await, before);
}

#[tokio::test]
async fn a_milestone_adds_up_only_the_issues_that_the_token_may_see() {
    let fx = fixture().await;
    let title = json!({ "title": "v1" });
    let page = fx.call_as(&fx.bearer, Method::POST, "/milestones", Some(&title)).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let levels = [
        (Subject::Issues, Level::Write),
        (Subject::ConfidentialIssues, Level::Write),
    ];
    let all = fx.token("dave", Permission::Developer, &levels).await.1;
    for (number, change) in [
        (1, json!({ "milestone": 1, "time_estimate": 60 })),
        (2, json!({ "milestone": 1, "time_estimate": 500 })),
        (3, json!({ "milestone": 1 })),
    ] {
        let page = patch(&fx, &all, &format!("/issues/{number}"), change).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let path = format!("/issues/{number}/time");
        let page = fx.call_as(&all, Method::POST, &path, Some(&spent(10, ""))).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    }
    let without = fx.token("dave", Permission::Developer, READS).await.1;
    let time = |milestone: &Value| {
        [
            "time_spent",
            "time_estimate",
            "issues_without_time_estimate",
            "time_partial",
        ]
        .map(|key| milestone[key].clone())
    };
    for (bearer, sums) in [(&all, [30, 560, 1]), (&without, [20, 60, 1])] {
        let asked = get(&fx, bearer, "/milestones/1?time=true").await;
        let [spent, estimate, lacking] = sums.map(Value::from);
        assert_eq!(time(&asked), [spent, estimate, lacking, json!(false)]);
        let plain = get(&fx, bearer, "/milestones/1").await;
        assert_eq!(time(&plain), [Value::Null, Value::Null, Value::Null, Value::Null]);
        assert_eq!(asked["open_issues"], plain["open_issues"]);
    }
    let page = fx.call_as(&without, Method::GET, "/milestones/9?time=true", None).await;
    assert_error(&page, StatusCode::NOT_FOUND, "not_found", "no such milestone");
}
