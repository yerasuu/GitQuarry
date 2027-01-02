//! What an archived repo does with every write of the API, a real
//! `gitquarry-tracker` behind it. The operations come from the OpenAPI document,
//! so a new one fails here until this file says what an archived repo answers it.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::config::ApiSection;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::tracker_client::{self, TrackerRefusal};
use gitquarry_test_support::{Page, account, ctx, send, serve_core_tracker_api, set_archived, spawn_tracker};
use gitquarry_wire::tracker::{TrackerErrorCode, Viewer};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const HELD: &[Subject] = &[
    Subject::Contents,
    Subject::Refs,
    Subject::MergeRequests,
    Subject::Merge,
    Subject::Releases,
    Subject::Issues,
    Subject::ConfidentialIssues,
    Subject::Settings,
    Subject::Rules,
    Subject::TrackerSettings,
];

/// Writes an archived repo takes: what it is set up with, which its settings pages
/// save too, and a copy, which leaves it as it was.
const TAKEN: &[&str] = &[
    "update_repo",
    "fork_repo",
    "update_rules",
    "update_tracker_settings",
    "delete_webhook",
    "add_repo_member",
    "update_repo_member",
    "remove_repo_member",
];

/// A good body for each write an archived repo refuses.
fn refused(operation: &str) -> Option<Value> {
    Some(match operation {
        "create_commit" => json!({
            "branch": "main",
            "base_sha": "0".repeat(40),
            "message": "x",
            "changes": [{ "path": "a", "op": "put", "content": "a" }]
        }),
        "create_branch" | "create_tag" => json!({ "name": "x", "target": "main" }),
        "set_default_branch" => json!({ "default_branch": "main" }),
        "create_merge_request" => json!({ "source_branch": "x", "target_branch": "main", "title": "x" }),
        "comment_merge_request" | "comment_issue" | "update_issue_comment" => json!({ "body": "changed" }),
        "review_merge_request" => json!({ "verdict": "approved", "head_sha": "0".repeat(40) }),
        "edit_merge_request_issues" => json!({ "add": [{ "number": 1, "closes": true }] }),
        "create_release" => json!({ "tag": "v1", "target": "main" }),
        "update_merge_request"
        | "update_release"
        | "update_issue"
        | "create_issue"
        | "create_milestone"
        | "update_milestone" => json!({ "title": "changed" }),
        "batch_issues" => json!({ "operations": [
            { "op": "create", "title": "changed" },
            { "op": "comment", "number": 1, "body": "changed" },
            { "op": "close", "number": 1 }
        ] }),
        "edit_related_issues" => json!({ "add": [2] }),
        "ask_issue_question" => json!({ "to": "alice", "body": "changed" }),
        "answer_issue_question" => json!({ "body": "changed" }),
        "reassign_issue_question" => json!({ "to": "alice" }),
        "log_issue_time" => json!({ "minutes": 5, "day": "2026-12-30" }),
        "set_issue_subscription" => json!({ "state": "muted" }),
        "update_issue_time" => json!({ "minutes": 5 }),
        "add_board_card" => json!({ "type": "note", "text": "changed" }),
        "move_board_card" => json!({ "column": 1 }),
        "add_board_column" | "update_board_column" => json!({ "name": "changed" }),
        "delete_branch"
        | "delete_tag"
        | "delete_release"
        | "delete_release_asset"
        | "upload_release_asset"
        | "merge_merge_request"
        | "close_merge_request"
        | "reopen_merge_request"
        | "mark_merge_request_ready"
        | "mark_merge_request_draft"
        | "close_issue"
        | "reopen_issue"
        | "delete_issue_comment"
        | "close_milestone"
        | "reopen_milestone"
        | "remove_board_card"
        | "remove_board_column"
        | "delete_issue_time"
        | "withdraw_issue_question" => Value::Null,
        _ => return None,
    })
}

struct World {
    ctx: Arc<AppContext>,
    repo: ResolvedRepo,
    bearer: String,
    _dir: tempfile::TempDir,
}

/// `alice/proj` with issues #1 and #2, a comment on #1, a milestone and a note on
/// the board, and a token of hers that may do anything there.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    };
    let base = AppContext {
        api_limits: ApiLimits::new(&section),
        ..ctx(dir.path())
    };
    let (_, link, port) = spawn_tracker(&base).await;
    let ctx = Arc::new(AppContext {
        tracker: Some(link),
        ..base
    });
    serve_core_tracker_api(Arc::clone(&ctx), port).await;
    let alice = account(&ctx, "alice", None).await.uid;
    let owner = Some(OwnerRef::User(alice.clone()));
    let repo = repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let grant = ApiGrant {
        permissions: HELD.iter().map(|subject| (*subject, Level::Write)).collect(),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(repo.uid.clone(), Permission::Owner)]);
    let (_, secret) = pat::create_api(&ctx, &alice, "agent", repos, grant, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();
    let world = World {
        ctx,
        repo,
        bearer: format!("Bearer {secret}"),
        _dir: dir,
    };
    for (path, body) in [
        ("issues", json!({ "title": "one" })),
        ("issues", json!({ "title": "two" })),
        ("issues/1/comments", json!({ "body": "said" })),
        ("milestones", json!({ "title": "1.0" })),
        ("board/columns/0/cards", json!({ "type": "note", "text": "note" })),
    ] {
        let page = world.send(Method::POST, path, &body, None).await;
        assert_eq!(page.status, StatusCode::CREATED, "{path}: {}", page.body);
    }
    world
}

impl World {
    async fn call(&self, method: Method, path: &str, body: &Value, key: Option<&str>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/_api/v1{path}"))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, &self.bearer);
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        send(&app, request.body(body).unwrap()).await
    }

    async fn send(&self, method: Method, path: &str, body: &Value, key: Option<&str>) -> Page {
        self.call(method, &format!("/repos/{}/{path}", self.repo.uid), body, key)
            .await
    }

    async fn get(&self, path: &str) -> Value {
        let page = self.send(Method::GET, path, &Value::Null, None).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        serde_json::from_str(&page.body).unwrap()
    }

    async fn stored(&self) -> Vec<Value> {
        let mut stored = Vec::new();
        for path in [
            "issues?status=all",
            "issues/1/comments",
            "issues/1/timeline",
            "issues/1/related",
            "milestones?status=all",
            "board",
        ] {
            stored.push(self.get(path).await);
        }
        stored
    }

    async fn audited(&self) -> usize {
        let entries = gitquarry_core::storage::audit::list_recent(&self.ctx.backend(), &self.ctx.cipher).await;
        entries.unwrap().len()
    }
}

#[tokio::test]
async fn an_archived_repo_refuses_every_write_but_to_its_settings() {
    let w = world().await;
    let comment = w.get("issues/1/comments").await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let card = w.get("board").await["columns"][0]["cards"][0]["id"].to_string();
    set_archived(&w.ctx, &w.repo, true).await;
    let (stored, audited) = (w.stored().await, w.audited().await);

    let page = w.call(Method::GET, "/openapi.json", &Value::Null, None).await;
    let document: Value = serde_json::from_str(&page.body).unwrap();
    let mut wrong = Vec::new();
    let mut seen = 0;
    for (path, item) in document["paths"].as_object().unwrap() {
        let path = path.strip_prefix("/_api/v1").unwrap_or(path);
        if !path.starts_with("/repos/{uid}") {
            continue;
        }
        for (method, operation) in item.as_object().unwrap() {
            let Ok(method) = method.to_ascii_uppercase().parse::<Method>() else {
                continue;
            };
            if !matches!(method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE) {
                continue;
            }
            let id = operation["operationId"].as_str().unwrap();
            if TAKEN.contains(&id) {
                continue;
            }
            let Some(body) = refused(id) else {
                wrong.push(format!("{id}: this test doesn't know it"));
                continue;
            };
            seen += 1;
            let mut path = path
                .replace("{uid}", w.repo.uid.as_str())
                .replace("{number}", "1")
                .replace("{comment_id}", &comment)
                // Any id of the right shape: the refusal comes before it is looked up.
                .replace("{question_id}", &comment)
                .replace("{time_id}", &comment)
                .replace("{card_id}", &card)
                .replace("{column}", "0");
            // Whatever is left names a branch, a tag or a file.
            while let (Some(from), Some(to)) = (path.find('{'), path.find('}')) {
                path.replace_range(from..=to, "x");
            }
            let query = if id == "upload_release_asset" {
                "?name=a.txt&"
            } else {
                "?"
            };
            for dry_run in ["true", "false"] {
                let uri = format!("{path}{query}dry_run={dry_run}");
                let page = w.call(method.clone(), &uri, &body, None).await;
                if page.status != StatusCode::FORBIDDEN || !page.body.contains("the repo is archived") {
                    wrong.push(format!("{id} with dry_run={dry_run}: {} {}", page.status, page.body));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(seen > 30, "only {seen} writes found in the document");
    assert_eq!(w.stored().await, stored);
    assert_eq!(w.audited().await, audited);

    set_archived(&w.ctx, &w.repo, false).await;
    let page = w
        .send(Method::POST, "issues/1/comments", &json!({ "body": "more" }), None)
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

/// A caller that took the repo for a live one, as a request begun just before it was
/// archived does.
#[tokio::test]
async fn the_tracker_refuses_a_write_that_core_let_through() {
    let w = world().await;
    set_archived(&w.ctx, &w.repo, true).await;
    let link = w.ctx.tracker.as_ref().unwrap();
    let refused = tracker_client::close_issue(link, &w.repo.uid, &Viewer::public(), 1, "alice")
        .await
        .unwrap_err();
    let refusal = refused.downcast_ref::<TrackerRefusal>().unwrap();
    assert_eq!(refusal.code, Some(TrackerErrorCode::Archived));
    assert_eq!(w.get("issues/1").await["status"], "open");
}

#[tokio::test]
async fn a_retry_of_a_write_that_landed_gets_its_answer_once_archived() {
    let w = world().await;
    let body = json!({ "body": "once" });
    let key = Some("3f1c5b0e-0000-4000-8000-000000000001");
    let first = w.send(Method::POST, "issues/1/comments", &body, key).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);
    set_archived(&w.ctx, &w.repo, true).await;
    let again = w.send(Method::POST, "issues/1/comments", &body, key).await;
    assert_eq!((again.status, again.body), (first.status, first.body));
}
