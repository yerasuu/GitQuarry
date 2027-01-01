//! Filing confidential issues, marking them and taking the mark off over
//! `/_api/v1/repos/{uid}/issues…`, with a real `gitquarry-tracker` behind it that
//! asks this core for the accounts.

use crate::api_tracker_confidential::{Fixture, HIDDEN, MISSING, fixture, json};

use axum::http::{Method, StatusCode};
use gitquarry_config::{CONFIDENTIAL_READER_FLOOR, DATA_VERSION, reader_floor};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::events::RepoEvent;
use gitquarry_core::storage::audit;
use gitquarry_test_support::Page;
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, list_issues_unfiltered};
use s3db::Cas;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const CANARY: &str = "remolacha";
const PLAIN: &[(Subject, Level)] = &[(Subject::Issues, Level::Write)];
const READS: &[(Subject, Level)] = &[
    (Subject::Issues, Level::Write),
    (Subject::ConfidentialIssues, Level::Read),
];
const FULL: &[(Subject, Level)] = &[
    (Subject::Issues, Level::Write),
    (Subject::ConfidentialIssues, Level::Write),
];

async fn token(fx: &Fixture, name: &str, levels: &[(Subject, Level)]) -> String {
    fx.token(name, Permission::Owner, levels).await.1
}

async fn post(fx: &Fixture, bearer: &str, path: &str, body: Value) -> Page {
    fx.call_as(bearer, Method::POST, path, Some(&body)).await
}

async fn patch(fx: &Fixture, bearer: &str, path: &str, body: Value) -> Page {
    fx.call_as(bearer, Method::PATCH, path, Some(&body)).await
}

/// [`patch`] held to what `bearer` reads now, as making an issue public takes.
async fn patch_as_read(fx: &Fixture, bearer: &str, path: &str, body: Value) -> Page {
    let etag = etag(&get(fx, bearer, path).await);
    fx.call_held_to(Some(&etag), bearer, Method::PATCH, path, Some(&body))
        .await
}

fn etag(page: &Page) -> String {
    page.headers["etag"].to_str().unwrap().to_string()
}

async fn get(fx: &Fixture, bearer: &str, path: &str) -> Page {
    fx.call_as(bearer, Method::GET, path, None).await
}

async fn all(fx: &Fixture) -> Vec<IssueMeta> {
    let backend = fx.ctx.backend();
    list_issues_unfiltered(&backend, &fx.ctx.cipher, &fx.repo)
        .await
        .unwrap()
}

/// Checks that `bearer` reads `number` exactly as one that was never filed.
async fn assert_as_missing(fx: &Fixture, bearer: &str, number: u64) {
    for path in ["", "/comments", "/timeline", "/related"] {
        let hidden = get(fx, bearer, &format!("/issues/{number}{path}")).await;
        let missing = get(fx, bearer, &format!("/issues/{MISSING}{path}")).await;
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{path}: {}", hidden.body);
        let as_missing = hidden
            .body
            .replace(&format!("/issues/{number}"), &format!("/issues/{MISSING}"));
        assert_eq!(as_missing, missing.body, "{path}");
    }
    let listed = get(fx, bearer, "/issues?status=all").await;
    assert!(!listed.body.contains(CANARY), "{}", listed.body);
}

#[tokio::test]
async fn one_is_filed_by_a_token_that_could_read_it() {
    let fx = fixture().await;
    let (full, plain) = (token(&fx, "alice", FULL).await, token(&fx, "alice", PLAIN).await);
    let body = json!({ "title": CANARY, "body": CANARY, "confidential": true, "parent": 1, "assignees": ["carol"] });
    let before = all(&fx).await.len();
    let dry = post(&fx, &full, "/issues?dry_run=true", body.clone()).await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(json(&dry)["confidential"], true, "{}", dry.body);
    assert_eq!(all(&fx).await.len(), before);

    let filed = post(&fx, &full, "/issues", body).await;
    assert_eq!(filed.status, StatusCode::CREATED, "{}", filed.body);
    assert_eq!(json(&filed)["confidential"], true, "{}", filed.body);
    let number = json(&filed)["number"].as_u64().unwrap();
    assert_as_missing(&fx, &plain, number).await;
    for (name, status) in [
        ("dave", StatusCode::OK),
        ("carol", StatusCode::OK),
        ("bob", StatusCode::NOT_FOUND),
    ] {
        let levels = &[
            (Subject::Issues, Level::Read),
            (Subject::ConfidentialIssues, Level::Read),
        ];
        let page = get(&fx, &token(&fx, name, levels).await, &format!("/issues/{number}")).await;
        assert_eq!(page.status, status, "{name}: {}", page.body);
    }

    let public = post(&fx, &plain, "/issues", json!({ "title": "x", "confidential": false })).await;
    assert_eq!(public.status, StatusCode::CREATED, "{}", public.body);
    assert_eq!(json(&public)["confidential"], false, "{}", public.body);
}

#[tokio::test]
async fn a_token_without_the_permission_to_write_them_makes_none() {
    let fx = fixture().await;
    let before = all(&fx).await;
    for levels in [PLAIN, READS] {
        let bearer = token(&fx, "alice", levels).await;
        for dry_run in ["?dry_run=true", ""] {
            let new = json!({ "title": "x", "confidential": true });
            let filed = post(&fx, &bearer, &format!("/issues{dry_run}"), new).await;
            let mark = json!({ "confidential": true });
            let marked = patch(&fx, &bearer, &format!("/issues/1{dry_run}"), mark).await;
            for page in [filed, marked] {
                assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
                assert!(page.body.contains("confidential_issues:write"), "{}", page.body);
            }
            let batch = json!({ "operations": [
                { "op": "create", "title": "x", "confidential": true },
                { "op": "edit", "number": 1, "confidential": true },
            ]});
            let page = post(&fx, &bearer, &format!("/issues/batch{dry_run}"), batch).await;
            for result in json(&page)["results"].as_array().unwrap() {
                assert_eq!(result["status"], 403, "{}", page.body);
            }
            for confidential in [true, false] {
                let body = json!({ "confidential": confidential });
                let hidden = patch(&fx, &bearer, &format!("/issues/{HIDDEN}{dry_run}"), body.clone()).await;
                let missing = patch(&fx, &bearer, &format!("/issues/{MISSING}{dry_run}"), body).await;
                assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{}", hidden.body);
                assert_eq!(hidden.body, missing.body);
            }
        }
    }
    assert_eq!(all(&fx).await, before);
}

#[tokio::test]
async fn a_mark_comes_with_the_rest_of_the_edit_and_goes_again() {
    let fx = fixture().await;
    let (full, plain) = (token(&fx, "dave", FULL).await, token(&fx, "alice", PLAIN).await);
    let body = json!({ "title": CANARY, "confidential": true });
    let dry = patch(&fx, &full, "/issues/3?dry_run=true", body.clone()).await;
    assert_eq!(json(&dry)["confidential"], true, "{}", dry.body);
    assert_eq!(get(&fx, &plain, "/issues/3").await.status, StatusCode::OK);

    let marked = patch(&fx, &full, "/issues/3", body).await;
    assert_eq!(marked.status, StatusCode::OK, "{}", marked.body);
    assert_eq!(json(&marked)["confidential"], true, "{}", marked.body);
    assert_as_missing(&fx, &plain, 3).await;
    // Its author reads it, being older than it.
    let author = get(&fx, &token(&fx, "alice", FULL).await, "/issues/3").await;
    assert_eq!(json(&author)["title"], CANARY, "{}", author.body);

    // An edit that says nothing of it, or says the same, leaves it marked.
    for body in [json!({ "body": "x" }), json!({ "confidential": true })] {
        let page = patch(&fx, &full, "/issues/3", body).await;
        assert_eq!(json(&page)["confidential"], true, "{}", page.body);
    }
    let public = patch_as_read(
        &fx,
        &full,
        "/issues/3",
        json!({ "title": "three", "confidential": false }),
    )
    .await;
    assert_eq!(public.status, StatusCode::OK, "{}", public.body);
    let page = get(&fx, &plain, "/issues/3").await;
    assert_eq!(json(&page)["confidential"], false, "{}", page.body);
    let timeline = json(&get(&fx, &plain, "/issues/3/timeline").await);
    let types: Vec<&Value> = timeline["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["type"])
        .collect();
    assert!(types.contains(&&json!("made_confidential")), "{timeline}");
    assert!(types.contains(&&json!("made_public")), "{timeline}");
}

#[tokio::test]
async fn one_is_made_public_as_it_was_read_or_not_at_all() {
    let fx = fixture().await;
    let full = token(&fx, "alice", FULL).await;
    let path = format!("/issues/{HIDDEN}");
    let public = json!({ "confidential": false });
    let batch = |if_match: Option<&str>| {
        json!({ "operations": [
            { "op": "edit", "number": HIDDEN, "confidential": false, "if_match": if_match },
        ]})
    };
    let is_confidential = async || json(&get(&fx, &full, &path).await)["confidential"] == true;

    for dry_run in ["?dry_run=true", ""] {
        let page = patch(&fx, &full, &format!("{path}{dry_run}"), public.clone()).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
        assert!(page.body.contains("If-Match"), "{}", page.body);
        let any = fx
            .call_held_to(Some("*"), &full, Method::PATCH, &path, Some(&public))
            .await;
        assert_eq!(any.status, StatusCode::BAD_REQUEST, "{}", any.body);
        let page = post(&fx, &full, &format!("/issues/batch{dry_run}"), batch(None)).await;
        assert_eq!(json(&page)["results"][0]["status"], 400, "{}", page.body);
    }

    let read = etag(&get(&fx, &full, &path).await);
    let said = post(&fx, &full, &format!("{path}/comments"), json!({ "body": CANARY })).await;
    assert_eq!(said.status, StatusCode::CREATED, "{}", said.body);
    for dry_run in ["?dry_run=true", ""] {
        let page = fx
            .call_held_to(
                Some(&read),
                &full,
                Method::PATCH,
                &format!("{path}{dry_run}"),
                Some(&public),
            )
            .await;
        assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
        let page = post(&fx, &full, &format!("/issues/batch{dry_run}"), batch(Some(&read))).await;
        assert_eq!(json(&page)["results"][0]["status"], 409, "{}", page.body);
    }
    assert!(is_confidential().await);

    // The comment is no reason to refuse an edit that publishes nothing.
    let title = json!({ "title": "three" });
    let page = fx
        .call_held_to(Some(&read), &full, Method::PATCH, &path, Some(&title))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = patch_as_read(&fx, &full, &path, public).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(!is_confidential().await);
}

#[tokio::test]
async fn assigning_gives_access_and_unassigning_takes_it_away() {
    let fx = fixture().await;
    let full = token(&fx, "alice", FULL).await;
    let carol = token(
        &fx,
        "carol",
        &[
            (Subject::Issues, Level::Read),
            (Subject::ConfidentialIssues, Level::Read),
        ],
    )
    .await;
    for (assignees, status) in [
        (json!(["carol"]), StatusCode::OK),
        (json!(["bob"]), StatusCode::NOT_FOUND),
        (json!(["bob", "carol"]), StatusCode::OK),
        (json!([]), StatusCode::NOT_FOUND),
    ] {
        let path = format!("/issues/{HIDDEN}");
        let page = patch(&fx, &full, &path, json!({ "assignees": assignees })).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(get(&fx, &carol, &path).await.status, status, "{assignees}");
    }
}

/// Somebody else may have had the name when the issue was filed.
#[tokio::test]
async fn marking_an_old_issue_does_not_show_it_to_a_newer_account() {
    let fx = fixture().await;
    fx.store(3, |issue| {
        issue.assignees = vec!["carol".to_string()];
        issue.created_at = "2020-01-01T00:00:00Z".to_string();
    })
    .await;
    let carol = token(&fx, "carol", FULL).await;
    assert_eq!(get(&fx, &carol, "/issues/1").await.status, StatusCode::OK);
    let full = token(&fx, "alice", FULL).await;
    let page = patch(&fx, &full, "/issues/3", json!({ "confidential": true })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["assignees"], json!(["carol"]), "{}", page.body);
    assert_as_missing(&fx, &carol, 3).await;
}

#[tokio::test]
async fn the_audit_has_its_number_and_the_webhooks_nothing() {
    let fx = fixture().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    fx.ctx.events.register(Arc::new(move |event| {
        if let RepoEvent::Issue { number, .. } = event {
            sink.lock().unwrap().push(number);
        }
    }));
    let full = token(&fx, "alice", FULL).await;
    let filed = post(&fx, &full, "/issues", json!({ "title": CANARY, "confidential": true })).await;
    let number = json(&filed)["number"].as_u64().unwrap();
    for action in ["close", "reopen"] {
        let page = post(&fx, &full, &format!("/issues/{number}/{action}"), json!({})).await;
        assert_eq!(page.status, StatusCode::OK, "{action}: {}", page.body);
    }
    for confidential in [false, true] {
        let body = json!({ "confidential": confidential, "body": CANARY });
        let page = patch_as_read(&fx, &full, &format!("/issues/{number}"), body).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }
    let public = post(&fx, &full, "/issues", json!({ "title": "x" })).await;
    assert_eq!(*seen.lock().unwrap(), [json(&public)["number"].as_u64().unwrap()]);

    let entries = audit::list_recent(&fx.ctx.backend, &fx.ctx.cipher).await.unwrap();
    let target = format!("alice/proj#{number}");
    let entries: Vec<_> = entries.iter().filter(|entry| entry.target == target).collect();
    for action in ["issue.create", "issue.make_public", "issue.make_confidential"] {
        assert!(
            entries.iter().any(|entry| entry.action == action),
            "{action}: {entries:?}"
        );
    }
    assert!(!format!("{entries:?}").contains(CANARY), "{entries:?}");
}

#[tokio::test]
async fn the_filter_is_refused_to_nobody() {
    let fx = fixture().await;
    for (levels, expected) in [(FULL, vec![HIDDEN]), (READS, vec![HIDDEN]), (PLAIN, vec![])] {
        let bearer = token(&fx, "alice", levels).await;
        for q in ["is:confidential", "is:confidential%20is:open"] {
            let page = get(&fx, &bearer, &format!("/issues?q={q}")).await;
            assert_eq!(page.status, StatusCode::OK, "{}", page.body);
            let items = json(&page)["items"].take();
            let listed: Vec<u64> = items
                .as_array()
                .unwrap()
                .iter()
                .map(|issue| issue["number"].as_u64().unwrap())
                .collect();
            assert_eq!(listed, expected, "{levels:?} {q}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edits_at_once_are_done_whole_or_not_at_all() {
    let fx = fixture().await;
    let full = token(&fx, "alice", FULL).await;
    let bodies = [
        json!({ "confidential": true, "title": CANARY }),
        json!({ "confidential": false, "title": "three" }),
        json!({ "confidential": true, "title": CANARY, "assignees": ["bob"] }),
        json!({ "confidential": false, "title": "three", "assignees": [] }),
    ];
    let edits = bodies
        .iter()
        .cycle()
        .take(12)
        .map(|body| patch_as_read(&fx, &full, "/issues/3", body.clone()));
    let mut written = 0;
    for page in futures::future::join_all(edits).await {
        assert!(
            [StatusCode::OK, StatusCode::CONFLICT].contains(&page.status),
            "{}",
            page.body
        );
        written += usize::from(page.status == StatusCode::OK);
    }
    assert!(written > 0);
    let backend = fx.ctx.backend();
    let (issue, _etag) = get_issue_unfiltered(backend.as_ref(), &fx.ctx.cipher, &fx.repo, 3)
        .await
        .unwrap();
    let issue = issue.unwrap();
    assert_eq!(issue.confidential, issue.title == CANARY, "{issue:?}");
    assert_eq!(issue.readers.is_empty(), !issue.confidential, "{issue:?}");
}

/// Raising the floor ends the way back to 0.8.0, so only an issue that is really
/// made confidential does.
#[tokio::test]
async fn only_a_request_that_is_carried_out_raises_the_reader_floor() {
    let fx = fixture().await;
    let (full, plain) = (token(&fx, "alice", FULL).await, token(&fx, "alice", PLAIN).await);
    let (backend, cipher) = (fx.ctx.backend(), &fx.ctx.cipher);
    let lower = async || {
        let (_, etag) = DATA_VERSION.get::<Value>(backend.as_ref(), cipher).await.unwrap();
        let floor = json!({ "version": 4, "min_reader": 4 });
        let put = DATA_VERSION
            .put(backend.as_ref(), cipher, &floor, etag.as_deref())
            .await;
        assert_eq!(put.unwrap(), Cas::Ok);
    };
    let floor = async || reader_floor(backend.as_ref(), cipher).await.unwrap();
    lower().await;
    for (bearer, path, body, status) in [
        (&full, "/issues", json!({ "title": "" }), 400),
        (&full, "/issues", json!({ "title": "x", "labels": ["nope"] }), 400),
        (&full, "/issues", json!({ "title": "x", "parent": MISSING }), 400),
        (&full, "/issues", json!({ "title": "x", "nope": 1 }), 400),
        (&plain, "/issues", json!({ "title": "x" }), 403),
        (&full, "/issues?dry_run=true", json!({ "title": "x" }), 200),
        (&full, "/issues/1", json!({ "assignees": ["nope"] }), 400),
        (&full, "/issues/1", json!({ "parent": 1 }), 400),
        (&full, "/issues/9", json!({}), 404),
        (&plain, "/issues/1", json!({}), 403),
        (&plain, "/issues/2", json!({}), 404),
        (&full, "/issues/1?dry_run=true", json!({}), 200),
    ] {
        let mut body = body;
        body["confidential"] = json!(true);
        let page = if path.starts_with("/issues/") {
            patch(&fx, bearer, path, body.clone()).await
        } else {
            post(&fx, bearer, path, body.clone()).await
        };
        assert_eq!(page.status, status, "{path} {body}: {}", page.body);
        assert_eq!(floor().await, 4, "{path} {body}");
    }

    let marked = patch(&fx, &full, "/issues/1", json!({ "confidential": true })).await;
    assert_eq!(marked.status, StatusCode::OK, "{}", marked.body);
    assert_eq!(floor().await, CONFIDENTIAL_READER_FLOOR);
    lower().await;
    let filed = post(&fx, &full, "/issues", json!({ "title": "x", "confidential": true })).await;
    assert_eq!(filed.status, StatusCode::CREATED, "{}", filed.body);
    assert_eq!(json(&filed)["number"], 4, "{}", filed.body);
    assert_eq!(floor().await, CONFIDENTIAL_READER_FLOOR);
}

#[tokio::test]
async fn no_answer_is_left_in_a_cache() {
    let fx = fixture().await;
    let bearer = token(&fx, "alice", FULL).await;
    let marked = patch(&fx, &bearer, "/issues/1", json!({ "confidential": true })).await;
    let paths = ["/issues", "/issues/1", "/issues/1/timeline", "/issues/9", "/board"];
    let mut pages = vec![("PATCH", marked)];
    for path in paths {
        pages.push((path, get(&fx, &bearer, path).await));
    }
    for (path, page) in pages {
        assert_eq!(page.headers["cache-control"], "no-store", "{path}: {}", page.body);
    }
}
