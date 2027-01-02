//! Every operation of `/_api/v1` before and after a confidential issue is filed
//! through it, with all that can hang from one. Whoever may not see it is answered
//! the same both times: as the number it takes was of no issue before, that is also
//! the answer for a number that was never filed. The operations come from the
//! OpenAPI document, so a new one fails here until [`CASES`] says what it tells.

use axum::body::Body;
use axum::http::{HeaderName, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, Permission};
use gitquarry_core::auth::token_permissions::{CATALOGUE, Level, Subject};
use gitquarry_core::config::ApiSection;
use gitquarry_core::domain::repo;
use gitquarry_core::migrations::raise_reader_floor;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::webhooks::WebhookEvent;
use gitquarry_i18n::Locale;
use gitquarry_test_support::webhooks::webhook_to;
use gitquarry_test_support::{
    Page, Work, account, background_done, git, registered_routes, send, serve_core_tracker_api, set_admin,
    spawn_tracker, stored_holding, token_made_as_admin,
};
use gitquarry_tracker::state::TrackerState;
use s3db::Cas;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const CANARY: &str = "zanahoria";
/// What the confidential issue gets, which no issue has before.
const HIDDEN: u64 = 3;
/// The shape of an id that nothing has.
const NO_ID: &str = "00000000000000000000000000000001-0123abcd";

/// Of the confidential issue, to whoever is shown every one of them.
#[derive(Clone, Copy, PartialEq)]
enum Told {
    /// The answer is another one once it is filed.
    Shown,
    /// The answer is the same: nothing of an issue is in it.
    Nothing,
    /// The record of who did what, for an instance administrator and the token's own
    /// owner. It says that the issue was filed, which is accepted, and never what it
    /// says.
    Audit,
}
use Told::{Audit, Nothing, Shown};

struct Case {
    operation: &'static str,
    /// Under `/_api/v1`, with the captures of [`World::fill`].
    path: &'static str,
    /// Empty for none.
    body: &'static str,
    told: Told,
}

const fn case(operation: &'static str, path: &'static str, told: Told) -> Case {
    Case {
        operation,
        path,
        body: "",
        told,
    }
}

const fn with(operation: &'static str, path: &'static str, body: &'static str, told: Told) -> Case {
    Case {
        operation,
        path,
        body,
        told,
    }
}

const CASES: &[Case] = &[
    case("get_index", "", Nothing),
    case("get_openapi", "/openapi.json", Nothing),
    case("whoami", "/whoami", Nothing),
    with(
        "batch",
        "/batch",
        r#"{"requests":[
            {"id":"list","path":"/_api/v1/repos/{uid}/issues"},
            {"id":"one","path":"/_api/v1/repos/{uid}/issues/{hidden}"}
        ]}"#,
        Shown,
    ),
    case("list_repos", "/repos", Nothing),
    with("create_repo", "/repos", r#"{"name":"fresh"}"#, Nothing),
    case("get_repo", "/repos/{uid}", Nothing),
    with("update_repo", "/repos/{uid}", r#"{"description":"new"}"#, Nothing),
    with("fork_repo", "/repos/{uid}/forks", r#"{"name":"copy"}"#, Nothing),
    case("get_tree", "/repos/{uid}/tree", Nothing),
    case("get_blob", "/repos/{uid}/blob?path=README.md", Nothing),
    case("list_commits", "/repos/{uid}/commits", Nothing),
    with(
        "create_commit",
        "/repos/{uid}/commits",
        r#"{"branch":"main","base_sha":"{sha}","message":"see #{hidden}",
            "changes":[{"path":"a","op":"put","content":"a"}]}"#,
        Nothing,
    ),
    case("get_diff", "/repos/{uid}/diff?base=main&head=topic", Nothing),
    case("search_code", "/repos/{uid}/search?q=hello", Nothing),
    case("search_code", "/repos/{uid}/search?q=zanahoria", Nothing),
    with(
        "create_branch",
        "/repos/{uid}/branches",
        r#"{"name":"x","target":"main"}"#,
        Nothing,
    ),
    case("delete_branch", "/repos/{uid}/branches/topic", Nothing),
    with(
        "create_tag",
        "/repos/{uid}/tags",
        r#"{"name":"x","target":"main"}"#,
        Nothing,
    ),
    case("delete_tag", "/repos/{uid}/tags/v1", Nothing),
    case("get_rules", "/repos/{uid}/rules", Nothing),
    with("update_rules", "/repos/{uid}/rules", r#"{"topics":["x"]}"#, Nothing),
    with(
        "set_default_branch",
        "/repos/{uid}/default-branch",
        r#"{"default_branch":"topic"}"#,
        Nothing,
    ),
    case("list_webhooks", "/repos/{uid}/webhooks", Nothing),
    case("delete_webhook", "/repos/{uid}/webhooks/{webhook}", Nothing),
    case("list_repo_members", "/repos/{uid}/members", Nothing),
    with(
        "add_repo_member",
        "/repos/{uid}/members",
        r#"{"user":"{ana}","role":"developer"}"#,
        Nothing,
    ),
    with(
        "update_repo_member",
        "/repos/{uid}/members/{ana}",
        r#"{"role":"developer"}"#,
        Nothing,
    ),
    case("remove_repo_member", "/repos/{uid}/members/{ana}", Nothing),
    case("search", "/search?type=repos&q=proj", Nothing),
    case("search", "/search?type=merges&q=zanahoria", Nothing),
    case("search", "/search?type=merges&q=Work", Nothing),
    case("search", "/search?type=commits&q=zanahoria", Nothing),
    case("search", "/search?type=code&q=zanahoria&repo={uid}", Nothing),
    case("list_merge_requests", "/repos/{uid}/merges", Nothing),
    with(
        "create_merge_request",
        "/repos/{uid}/merges",
        r#"{"source_branch":"other","target_branch":"main","title":"x","description":"closes #{hidden}"}"#,
        Nothing,
    ),
    case("get_merge_request", "/repos/{uid}/merges/1", Nothing),
    with(
        "update_merge_request",
        "/repos/{uid}/merges/1",
        r#"{"description":"fixes #{hidden}"}"#,
        Nothing,
    ),
    case("list_merge_request_comments", "/repos/{uid}/merges/1/comments", Nothing),
    with(
        "comment_merge_request",
        "/repos/{uid}/merges/1/comments",
        r#"{"body":"see #{hidden}"}"#,
        Nothing,
    ),
    case("get_merge_request_diff", "/repos/{uid}/merges/1/diff", Nothing),
    case("list_merge_request_reviews", "/repos/{uid}/merges/1/reviews", Nothing),
    with(
        "review_merge_request",
        "/repos/{uid}/merges/1/reviews",
        r#"{"verdict":"approved","head_sha":"{topic}"}"#,
        Nothing,
    ),
    case("merge_merge_request", "/repos/{uid}/merges/1/merge", Nothing),
    case("close_merge_request", "/repos/{uid}/merges/1/close", Nothing),
    case("reopen_merge_request", "/repos/{uid}/merges/1/reopen", Nothing),
    case("mark_merge_request_ready", "/repos/{uid}/merges/1/ready", Nothing),
    case("mark_merge_request_draft", "/repos/{uid}/merges/1/draft", Nothing),
    case("list_merge_request_issues", "/repos/{uid}/merges/1/issues", Shown),
    with(
        "edit_merge_request_issues",
        "/repos/{uid}/merges/1/issues",
        r#"{"add":[{"number":{hidden},"closes":false}]}"#,
        Shown,
    ),
    with(
        "edit_merge_request_issues",
        "/repos/{uid}/merges/1/issues",
        r#"{"remove":[{hidden}]}"#,
        Shown,
    ),
    case("list_releases", "/repos/{uid}/releases", Nothing),
    with(
        "create_release",
        "/repos/{uid}/releases",
        r#"{"tag":"v2","target":"main","generate_notes":true}"#,
        Nothing,
    ),
    case("get_release", "/repos/{uid}/releases/v1", Nothing),
    with(
        "update_release",
        "/repos/{uid}/releases/v1",
        r#"{"notes":"closes #{hidden}"}"#,
        Nothing,
    ),
    case("delete_release", "/repos/{uid}/releases/v1", Nothing),
    case(
        "upload_release_asset",
        "/repos/{uid}/releases/v1/assets?name=a.txt",
        Nothing,
    ),
    case(
        "download_release_asset",
        "/repos/{uid}/releases/v1/assets/a.txt",
        Nothing,
    ),
    case("delete_release_asset", "/repos/{uid}/releases/v1/assets/a.txt", Nothing),
    case("get_tracker", "/repos/{uid}/tracker", Nothing),
    case("list_issues", "/repos/{uid}/issues", Shown),
    case("list_issues", "/repos/{uid}/issues?status=open&limit=1", Shown),
    case("list_issues", "/repos/{uid}/issues?q=zanahoria", Shown),
    case("list_issues", "/repos/{uid}/issues?q=is:confidential", Shown),
    with(
        "create_issue",
        "/repos/{uid}/issues",
        r#"{"title":"x","body":"see #{hidden}"}"#,
        Nothing,
    ),
    with(
        "create_issue",
        "/repos/{uid}/issues",
        r#"{"title":"x","parent":{hidden}}"#,
        Shown,
    ),
    case("list_issue_kinds", "/repos/{uid}/issues/kinds", Nothing),
    with(
        "batch_issues",
        "/repos/{uid}/issues/batch",
        r#"{"operations":[
            {"op":"close","number":{hidden}},
            {"op":"edit","number":1,"parent":{hidden}},
            {"op":"comment","number":{hidden},"body":"x"}
        ]}"#,
        Shown,
    ),
    case("get_issue", "/repos/{uid}/issues/{hidden}", Shown),
    case("get_issue", "/repos/{uid}/issues/1", Nothing),
    with(
        "update_issue",
        "/repos/{uid}/issues/{hidden}",
        r#"{"title":"x"}"#,
        Shown,
    ),
    with("update_issue", "/repos/{uid}/issues/1", r#"{"parent":{hidden}}"#, Shown),
    case("close_issue", "/repos/{uid}/issues/{hidden}/close", Shown),
    case("reopen_issue", "/repos/{uid}/issues/{hidden}/reopen", Shown),
    case("list_issue_comments", "/repos/{uid}/issues/{hidden}/comments", Shown),
    with(
        "comment_issue",
        "/repos/{uid}/issues/{hidden}/comments",
        r#"{"body":"x"}"#,
        Shown,
    ),
    case("get_issue_timeline", "/repos/{uid}/issues/{hidden}/timeline", Shown),
    case("get_issue_timeline", "/repos/{uid}/issues/1/timeline", Nothing),
    case("list_related_issues", "/repos/{uid}/issues/{hidden}/related", Shown),
    case("list_related_issues", "/repos/{uid}/issues/1/related", Shown),
    with(
        "edit_related_issues",
        "/repos/{uid}/issues/1/related",
        r#"{"add":[{hidden}]}"#,
        Shown,
    ),
    with(
        "edit_related_issues",
        "/repos/{uid}/issues/{hidden}/related",
        r#"{"add":[2]}"#,
        Shown,
    ),
    case("list_issue_questions", "/repos/{uid}/issues/{hidden}/questions", Shown),
    with(
        "ask_issue_question",
        "/repos/{uid}/issues/{hidden}/questions",
        r#"{"to":"ana","body":"x"}"#,
        Shown,
    ),
    with(
        "answer_issue_question",
        "/repos/{uid}/issues/{hidden}/questions/{question}/answer",
        r#"{"body":"x"}"#,
        Shown,
    ),
    case(
        "withdraw_issue_question",
        "/repos/{uid}/issues/{hidden}/questions/{question}/withdraw",
        Shown,
    ),
    with(
        "reassign_issue_question",
        "/repos/{uid}/issues/{hidden}/questions/{question}/reassign",
        r#"{"to":"dave"}"#,
        Shown,
    ),
    case("list_questions", "/repos/{uid}/questions", Shown),
    case(
        "get_issue_subscription",
        "/repos/{uid}/issues/{hidden}/subscription",
        Shown,
    ),
    with(
        "set_issue_subscription",
        "/repos/{uid}/issues/{hidden}/subscription",
        r#"{"state":"subscribed"}"#,
        Shown,
    ),
    case("list_notifications", "/notifications", Shown),
    case("list_notifications", "/notifications?unread=true&limit=1", Shown),
    with(
        "mark_notifications_read",
        "/notifications/read",
        r#"{"notifications":[{"repo_uid":"{uid}","issue":{hidden},"at":"{told_at}"}]}"#,
        Shown,
    ),
    case("list_issue_time", "/repos/{uid}/issues/{hidden}/time", Shown),
    with(
        "log_issue_time",
        "/repos/{uid}/issues/{hidden}/time",
        r#"{"minutes":5,"day":"2026-12-30"}"#,
        Shown,
    ),
    with(
        "update_issue_time",
        "/repos/{uid}/issues/{hidden}/time/{time}",
        r#"{"minutes":5}"#,
        Shown,
    ),
    case("delete_issue_time", "/repos/{uid}/issues/{hidden}/time/{time}", Shown),
    case(
        "list_issue_merge_requests",
        "/repos/{uid}/issues/{hidden}/merges",
        Shown,
    ),
    with(
        "update_issue_comment",
        "/repos/{uid}/issues/{hidden}/comments/{comment}",
        r#"{"body":"x"}"#,
        Shown,
    ),
    case(
        "delete_issue_comment",
        "/repos/{uid}/issues/{hidden}/comments/{comment}",
        Shown,
    ),
    case("list_milestones", "/repos/{uid}/milestones", Shown),
    with(
        "create_milestone",
        "/repos/{uid}/milestones",
        r#"{"title":"v2"}"#,
        Nothing,
    ),
    case("get_milestone", "/repos/{uid}/milestones/1", Shown),
    with(
        "update_milestone",
        "/repos/{uid}/milestones/1",
        r#"{"title":"v3"}"#,
        Shown,
    ),
    case("close_milestone", "/repos/{uid}/milestones/1/close", Shown),
    case("reopen_milestone", "/repos/{uid}/milestones/1/reopen", Nothing),
    case("get_board", "/repos/{uid}/board", Shown),
    with(
        "add_board_card",
        "/repos/{uid}/board/columns/0/cards",
        r#"{"type":"issue","number":{hidden}}"#,
        Shown,
    ),
    with(
        "move_board_card",
        "/repos/{uid}/board/cards/{card}/move",
        r#"{"column":0}"#,
        Shown,
    ),
    case("remove_board_card", "/repos/{uid}/board/cards/{card}", Shown),
    case("get_tracker_settings", "/repos/{uid}/tracker/settings", Nothing),
    with(
        "update_tracker_settings",
        "/repos/{uid}/tracker/settings",
        r#"{"priorities":[{"id":"high","name":"High"}]}"#,
        Shown,
    ),
    case("list_board_columns", "/repos/{uid}/board/columns", Nothing),
    with(
        "add_board_column",
        "/repos/{uid}/board/columns",
        r#"{"name":"x"}"#,
        Nothing,
    ),
    with(
        "update_board_column",
        "/repos/{uid}/board/columns/1",
        r#"{"name":"x"}"#,
        Nothing,
    ),
    case("remove_board_column", "/repos/{uid}/board/columns/1", Shown),
    case("delete_package", "/packages/alice/npm/pad", Nothing),
    case(
        "delete_package_version",
        "/packages/alice/npm/pad/versions/1.0.0",
        Nothing,
    ),
    case("revoke_token", "/tokens/self", Nothing),
    with(
        "add_token_repos",
        "/tokens/self/repos",
        r#"{"repos":["{uid}"]}"#,
        Nothing,
    ),
    case("list_token_audit", "/tokens/self/audit", Audit),
    case("renew_token", "/tokens/self/renew", Nothing),
    case("list_users", "/users", Nothing),
    with("create_user", "/users", r#"{"username":"fresh"}"#, Nothing),
    case("get_user", "/users/{me}", Nothing),
    with("update_user", "/users/{me}", r#"{"theme":"dark"}"#, Nothing),
    case("delete_user", "/users/{me}", Nothing),
    case("list_user_tokens", "/users/{me}/tokens", Nothing),
    case("list_groups", "/groups", Nothing),
    with("create_group", "/groups", r#"{"name":"fresh"}"#, Nothing),
    case("get_group", "/groups/{me}", Nothing),
    with("update_group", "/groups/{me}", r#"{"description":"x"}"#, Nothing),
    case("delete_group", "/groups/{me}", Nothing),
    with(
        "add_group_member",
        "/groups/{me}/members",
        r#"{"user":"{me}","role":"guest"}"#,
        Nothing,
    ),
    with(
        "update_group_member",
        "/groups/{me}/members/{me}",
        r#"{"role":"guest"}"#,
        Nothing,
    ),
    case("remove_group_member", "/groups/{me}/members/{me}", Nothing),
    case("list_tokens", "/tokens", Nothing),
    case("get_token", "/tokens/{token}", Nothing),
    with("update_token", "/tokens/{token}", "{}", Nothing),
    case("revoke_token_by_uid", "/tokens/{token}", Nothing),
    case("renew_token_by_uid", "/tokens/{token}/renew", Nothing),
    case("list_audit", "/audit", Audit),
];

/// What the loopback APIs of core answer to its own modules. None asks the tracker
/// for an issue: what a module learns of a repo has nothing of one in it.
const LOOPBACK: &[(&str, &str)] = &[
    (
        "POST /_internal/artifacts/namespace-permission",
        "who may publish a package",
    ),
    ("POST /_internal/artifacts/package-removal", "what a package frees"),
    ("POST /_internal/authorize", "what an account may do with a repo"),
    ("GET /_internal/merge-requests", "a merge request, and its own text"),
    ("POST /_internal/merge-requests", "the merge request it makes"),
    ("POST /_internal/merge-requests/comment", "the comment it makes"),
    (
        "GET /_internal/merge-requests/list",
        "merge requests, and their own text",
    ),
    ("POST /_internal/merge-requests/merge", "the merge it makes"),
    (
        "POST /_internal/repos/authorize-and-summarize",
        "a repo's name and description",
    ),
    ("POST /_internal/repos/fork-from-remote", "the repo it makes"),
    ("GET /_internal/repos/public", "public repos"),
    ("GET /_internal/repos/public/{*name}", "a public repo"),
    ("GET /_internal/repos/uid-for-name", "a repo's uid"),
    ("POST /_internal/repos/visible", "the repos an account reads"),
    ("GET /_internal/token-lifetime", "the instance's own setting"),
    (
        "GET /_internal/repos/issue-fields",
        "the repo's setting, whatever issues have",
    ),
    (
        "GET /_internal/repos/labels",
        "the repo's setting, whatever issues have",
    ),
    ("GET /_internal/repos/reader", "what an account may see"),
    ("GET /_internal/repos/state", "whether a repo is archived"),
    (
        "GET /_internal/repos/workflow-states",
        "the repo's setting, whatever issues are in",
    ),
    (
        "POST /_internal/tracker/event",
        "nothing: the tracker leaves hidden issues out of it",
    ),
    (
        "POST /_internal/tracker/notices",
        "which of those it names see the issue, for the tracker alone",
    ),
    (
        "GET /_internal/tracker/merge-request",
        "a merge request, and its own text",
    ),
    ("GET /_internal/users/account", "an account's uid"),
    ("GET /_internal/users/exists", "whether an account exists"),
];

/// How `/_api/v1` is served; [`CASES`] goes over its operations.
const PUBLIC: [&str; 4] = [
    "ANY /_api/v1/{*rest}",
    ".route(&path)",
    ".fallback(method_not_allowed)",
    ".fallback_service(super::router(&ctx).with_state(Arc::clone(&ctx)))",
];

struct Viewer {
    what: &'static str,
    owner: Uid,
    token: Uid,
    bearer: String,
}

struct World {
    _dir: tempfile::TempDir,
    tracker: TrackerState,
    ctx: Arc<AppContext>,
    repo: ResolvedRepo,
    methods: BTreeMap<String, String>,
    /// Of what the confidential issue has: [`NO_ID`] before it does.
    captures: BTreeMap<&'static str, String>,
}

type Answer = (StatusCode, Vec<(String, String)>, String);

/// `body` without what differs between two identical calls: when the token was last
/// used, the nonce in a cursor, what is left of the limit for each request of a batch
/// and, for a write, the times of its dry run.
fn comparable(body: &str, writes: bool) -> String {
    fn clear(value: &mut Value, writes: bool) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    if name == "next_cursor" && value.is_string() {
                        *value = json!("more");
                    }
                    let of_call = name == "last_used_at" || name.starts_with("ratelimit");
                    if of_call || writes && (name.ends_with("_at") || name == "at") {
                        *value = Value::Null;
                    }
                    clear(value, writes);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| clear(item, writes)),
            _ => {}
        }
    }
    let Ok(mut value) = serde_json::from_str(body) else {
        return body.to_string();
    };
    clear(&mut value, writes);
    value.to_string()
}

impl World {
    /// The public `alice/proj`, whose files, merge request and release name the
    /// number that the confidential issue will get, with issues #1 and #2 in a
    /// milestone, on the board and related. Any state, priority or kind but those of
    /// these two is free.
    async fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let section = ApiSection {
            requests_per_minute: 5000,
            ..ApiSection::default()
        };
        let base = AppContext {
            api_limits: ApiLimits::new(&section),
            ..gitquarry_test_support::ctx(dir.path())
        };
        let (tracker, link, port) = spawn_tracker(&base).await;
        let ctx = Arc::new(AppContext {
            tracker: Some(link),
            ..base
        });
        serve_core_tracker_api(Arc::clone(&ctx), port).await;
        let floor = gitquarry_config::CONFIDENTIAL_READER_FLOOR.max(gitquarry_config::TIME_READER_FLOOR);
        raise_reader_floor(ctx.backend().as_ref(), &ctx.cipher, floor)
            .await
            .unwrap();
        let alice = account(&ctx, "alice", None).await.uid;
        let owner = Some(OwnerRef::User(alice));
        let repo = repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        for (name, permission) in [
            ("dave", Some(Permission::Developer)),
            ("bob", Some(Permission::Reporter)),
            ("ana", Some(Permission::Reporter)),
            ("mallory", None),
            ("root", None),
        ] {
            account(&ctx, name, None).await;
            if permission.is_some() {
                let set = repo::set_permission(&ctx, &repo.uid, name, permission, Locale::En).await;
                assert_eq!(set.unwrap(), Cas::Ok);
            }
        }
        set_admin(&ctx, "root", true).await;
        let work = Work::new().await;
        let sha = work
            .commit(
                &[("README.md", &format!("hello, see #{HIDDEN}\n"))],
                &format!("hello, closes #{HIDDEN}"),
            )
            .await;
        for branch in ["other", "topic"] {
            git(work.path(), &["checkout", "-q", "-b", branch, "main"]).await;
            work.commit(&[("a.txt", branch)], &format!("{branch}, fixes #{HIDDEN}"))
                .await;
        }
        let topic = git(work.path(), &["rev-parse", "topic"]).await.trim().to_string();
        // It is told of every issue, which may not show in how it is listed.
        let hook = webhook_to(&ctx, &repo.uid, "https://hooks.example.com/", &WebhookEvent::ALL).await;
        let ana = account_uid(&ctx, "ana").await;
        work.push(&repo, "refs/heads/main").await;
        let mut world = World {
            _dir: dir,
            tracker,
            ctx,
            repo,
            methods: BTreeMap::new(),
            captures: BTreeMap::from([
                ("sha", sha.trim().to_string()),
                ("topic", topic),
                ("webhook", hook.id.to_string()),
                ("ana", ana.to_string()),
                ("comment", NO_ID.to_string()),
                ("question", NO_ID.to_string()),
                ("time", NO_ID.to_string()),
                ("card", String::new()),
                ("told_at", "2026-01-01T00:00:00Z".to_string()),
            ]),
        };
        let alice = world.viewer("alice", "alice", Permission::Owner, true).await;
        world.methods = world.operations(&alice).await;
        world.furnish(&alice).await;
        world
    }

    async fn furnish(&mut self, alice: &Viewer) {
        let settings = json!({
            "priorities": [{ "id": "high", "name": "High" }, { "id": "rare", "name": "Rare" }],
            "kinds": [{ "id": "bug", "name": "Bug", "level": null }, { "id": "odd", "name": "Odd", "level": null }],
        });
        self.done(alice, "PATCH", "/tracker/settings", settings).await;
        self.done(alice, "POST", "/milestones", json!({ "title": "v1" })).await;
        for title in ["one", "two"] {
            let issue = json!({ "title": title, "milestone": 1, "priority": "high", "kind": "bug" });
            self.done(alice, "POST", "/issues", issue).await;
        }
        self.done(
            alice,
            "POST",
            "/issues/1/comments",
            json!({ "body": format!("see #{HIDDEN}") }),
        )
        .await;
        self.done(alice, "POST", "/issues/1/related", json!({ "add": [2] }))
            .await;
        let merge = json!({
            "source_branch": "topic", "target_branch": "main", "title": "Work",
            "description": format!("closes #1, closes #{HIDDEN}"),
        });
        self.done(alice, "POST", "/merges", merge).await;
        let release = json!({ "tag": "v1", "target": "main", "notes": format!("closes #{HIDDEN}") });
        self.done(alice, "POST", "/releases", release).await;
        let mut last = 0;
        for number in [1, 2] {
            let card = json!({ "type": "issue", "number": number });
            self.done(alice, "POST", "/board/columns/0/cards", card).await;
        }
        let board = self.done(alice, "GET", "/board", Value::Null).await;
        for column in board["columns"].as_array().unwrap() {
            for card in column["cards"].as_array().unwrap() {
                last = last.max(card["id"].as_u64().unwrap());
            }
        }
        self.captures.insert("card", (last + 1).to_string());
    }

    /// Files the confidential issue, as `author`, and gives it one of everything. It
    /// mentions everybody, whether or not they may be told.
    async fn file_hidden(&mut self, author: &Viewer, alice: &Viewer) {
        let issue = json!({
            "title": format!("{CANARY} title"), "body": format!("{CANARY} body, see #1 and !1, @alice @bob @mallory @root"),
            "priority": "rare", "kind": "odd", "milestone": 1, "parent": 1, "assignees": ["ana"],
            "confidential": true,
        });
        let filed = self.done(author, "POST", "/issues", issue).await;
        assert_eq!(filed["number"], HIDDEN);
        let of_hidden = |path: &str| format!("/issues/{HIDDEN}{path}");
        let id = |answer: Value| answer["id"].as_str().unwrap().to_string();
        let comment = json!({ "body": format!("{CANARY} comment") });
        let comment = self.done(author, "POST", &of_hidden("/comments"), comment).await;
        let question = json!({ "to": "ana", "body": format!("{CANARY}?") });
        let question = self.done(author, "POST", &of_hidden("/questions"), question).await;
        let time = json!({ "minutes": 30, "day": "2026-12-30", "note": CANARY });
        let time = self.done(author, "POST", &of_hidden("/time"), time).await;
        for (name, answer) in [("comment", comment), ("question", question), ("time", time)] {
            self.captures.insert(name, id(answer));
        }
        let edited = json!({ "time_estimate": 90 });
        self.done(author, "PATCH", &of_hidden(""), edited).await;
        self.done(author, "POST", &of_hidden("/related"), json!({ "add": [1] }))
            .await;
        let link = json!({ "add": [{ "number": HIDDEN, "closes": true }] });
        self.done(author, "POST", "/merges/1/issues", link).await;
        let card = json!({ "type": "issue", "number": HIDDEN });
        self.done(author, "POST", "/board/columns/1/cards", card).await;
        let board = self.done(author, "GET", "/board", Value::Null).await;
        let card = board["columns"][1]["cards"][0]["id"].as_u64().unwrap();
        assert_eq!(self.captures["card"], card.to_string());
        background_done(&self.tracker).await;
        let told = self.call(alice, "GET", "/notifications", String::new()).await;
        let told: Value = serde_json::from_str(&told.body).unwrap();
        let at = told["items"][0]["at"].as_str().expect("alice was told").to_string();
        self.captures.insert("told_at", at);
    }

    /// A token of `name`'s with every permission there is, but for
    /// `confidential_issues` unless `confidential`.
    async fn viewer(&self, what: &'static str, name: &str, ceiling: Permission, confidential: bool) -> Viewer {
        let owner = account_uid(&self.ctx, name).await;
        let repos = BTreeMap::from([(self.repo.uid.clone(), ceiling)]);
        let grant = ApiGrant {
            permissions: BTreeMap::from([(Subject::Issues, Level::Write)]),
            ..ApiGrant::default()
        };
        let made = token_made_as_admin(&self.ctx, &owner, what, repos, grant, Lifetime::Default).await;
        let (token, secret) = made.unwrap().unwrap();
        let every: Vec<_> = CATALOGUE
            .iter()
            .filter(|entry| confidential || entry.subject != Subject::ConfidentialIssues)
            .map(|entry| (entry.subject, Level::Write))
            .collect();
        stored_holding(self.ctx.backend().as_ref(), &self.ctx.cipher, &token.uid, &every).await;
        Viewer {
            what,
            owner,
            token: token.uid,
            bearer: format!("Bearer {secret}"),
        }
    }

    /// What `viewer` is answered under the repo, which has to be a success.
    async fn done(&self, viewer: &Viewer, method: &str, path: &str, body: Value) -> Value {
        let path = format!("/repos/{}{path}", self.repo.uid);
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let page = self.call(viewer, method, &path, body).await;
        assert!(
            page.status.is_success(),
            "{method} {path}: {} {}",
            page.status,
            page.body
        );
        serde_json::from_str(&page.body).unwrap()
    }

    async fn call(&self, viewer: &Viewer, method: &str, path: &str, body: String) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(format!("/_api/v1{path}"))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, &viewer.bearer)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        send(&app, request).await
    }

    /// The method of every documented operation, by its id.
    async fn operations(&self, viewer: &Viewer) -> BTreeMap<String, String> {
        let page = self.call(viewer, "GET", "/openapi.json", String::new()).await;
        let spec: Value = serde_json::from_str(&page.body).unwrap();
        spec["paths"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|item| item.as_object().unwrap())
            .filter_map(|(method, op)| Some((op["operationId"].as_str()?.to_string(), method.to_ascii_uppercase())))
            .collect()
    }

    fn fill(&self, template: &str, viewer: &Viewer) -> String {
        let filled = template
            .replace("{uid}", self.repo.uid.as_str())
            .replace("{hidden}", &HIDDEN.to_string())
            .replace("{me}", viewer.owner.as_str())
            .replace("{token}", viewer.token.as_str());
        self.captures.iter().fold(filled, |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), value)
        })
    }

    async fn ask(&self, viewer: &Viewer, case: &Case, dry_run: bool) -> Answer {
        let method = &self.methods[case.operation];
        let mut path = self.fill(case.path, viewer);
        let writes = method != "GET" && case.operation != "batch";
        if writes && dry_run {
            path.push(if path.contains('?') { '&' } else { '?' });
            path.push_str("dry_run=true");
        }
        let page = self.call(viewer, method, &path, self.fill(case.body, viewer)).await;
        let what = format!("{} {method} {path}", viewer.what);
        assert!(!page.status.is_server_error(), "{what}: {} {}", page.status, page.body);
        assert_ne!(page.status, StatusCode::TOO_MANY_REQUESTS, "{what}");
        // The version of a token changes each time it is used, and the length with what
        // `comparable` takes out.
        let of_token = case.path.starts_with("/tokens/{token}");
        let of_call = |name: &HeaderName| {
            name.as_str().starts_with("ratelimit")
                || *name == header::CONTENT_LENGTH
                || (of_token && *name == header::ETAG)
        };
        let headers = page
            .headers
            .iter()
            .filter(|(name, _)| !of_call(name))
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
            .collect();
        let body = comparable(&page.body, writes);
        let ids = ["comment", "question", "time"];
        let body = ids
            .iter()
            .fold(body, |body, id| body.replace(&self.captures[id], NO_ID));
        (page.status, headers, body)
    }

    /// What `viewer` is answered by each of [`CASES`]; a write is a dry run, which is
    /// refused as the write itself is.
    async fn answers(&self, viewer: &Viewer) -> Vec<Answer> {
        let mut answers = Vec::with_capacity(CASES.len());
        for case in CASES {
            answers.push(self.ask(viewer, case, true).await);
        }
        answers
    }
}

async fn account_uid(ctx: &AppContext, name: &str) -> Uid {
    let found = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, name).await;
    found.unwrap().0.unwrap().uid
}

#[test]
fn every_route_of_core_is_classified() {
    let registered = registered_routes(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    let classified = LOOPBACK.iter().map(|(route, _what)| *route).chain(PUBLIC);
    let classified: BTreeSet<String> = classified.map(str::to_string).collect();
    assert_eq!(
        registered, classified,
        "say in `LOOPBACK` what a new route tells of a confidential issue"
    );
}

#[tokio::test]
async fn nobody_else_can_tell_that_it_was_filed() {
    let mut world = World::new().await;
    let classified: BTreeSet<&str> = CASES.iter().map(|case| case.operation).collect();
    let documented: BTreeSet<&str> = world.methods.keys().map(String::as_str).collect();
    assert_eq!(
        classified, documented,
        "say in `CASES` what a new operation tells of a confidential issue"
    );

    let hidden_from = [
        world.viewer("a reader", "bob", Permission::Owner, true).await,
        world.viewer("a stranger", "mallory", Permission::Owner, true).await,
        world
            .viewer("an administrator without a role", "root", Permission::Owner, true)
            .await,
        world
            .viewer("the owner, without the permission", "alice", Permission::Owner, false)
            .await,
        world
            .viewer("the owner, with a reader's token", "alice", Permission::Reporter, true)
            .await,
        world
            .viewer("a developer, without the permission", "dave", Permission::Owner, false)
            .await,
    ];
    let shown_to = world.viewer("the owner", "alice", Permission::Owner, true).await;
    let author = world.viewer("the author", "dave", Permission::Owner, true).await;
    let assignee = world.viewer("the assignee", "ana", Permission::Owner, true).await;

    let mut before = Vec::new();
    for viewer in hidden_from.iter().chain([&shown_to]) {
        before.push(world.answers(viewer).await);
    }
    world.file_hidden(&author, &shown_to).await;

    let mut wrong = Vec::new();
    for (viewer, before) in hidden_from.iter().zip(&before) {
        let after = world.answers(viewer).await;
        for (case, (before, after)) in CASES.iter().zip(before.iter().zip(&after)) {
            let what = format!("{} {} {}", viewer.what, case.operation, case.body);
            if after.2.contains(CANARY) && !case.path.contains(CANARY) && !before.2.contains(CANARY) {
                wrong.push(format!("{what} tells what it says: {}", after.2));
            }
            if case.told != Audit && before != after {
                wrong.push(format!("{what}:\n  before {before:?}\n  after  {after:?}"));
            }
        }
        // Not as a dry run: nothing is written, or the next viewer would see it.
        for case in CASES.iter().filter(|case| case.path.contains("/issues/{hidden}")) {
            let (status, _, body) = world.ask(viewer, case, false).await;
            if ![StatusCode::NOT_FOUND, StatusCode::FORBIDDEN].contains(&status) {
                wrong.push(format!("{} {}: {status} {body}", viewer.what, case.operation));
            }
        }
    }

    // Nor is a notice kept for them, to be shown if they ever see the issue.
    for name in ["bob", "mallory", "root"] {
        let inbox = format!(".conf/inbox/{}.json", account_uid(&world.ctx, name).await);
        let (_body, etag) = world.ctx.backend().get_uncached(&inbox).await.unwrap();
        assert!(etag.is_none(), "{name} has an inbox");
    }

    // Otherwise the cases above would prove nothing.
    let after = world.answers(&shown_to).await;
    for (case, (before, after)) in CASES.iter().zip(before.last().unwrap().iter().zip(&after)) {
        if case.told != Audit && (before != after) != (case.told == Shown) {
            wrong.push(format!(
                "{} {} {} isn't told as it says:\n  before {before:?}\n  after  {after:?}",
                case.operation, case.path, case.body
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    for viewer in [&author, &assignee] {
        for path in ["", "/comments", "/timeline", "/questions"] {
            let of_hidden = format!("/issues/{HIDDEN}{path}");
            let answer = world.done(viewer, "GET", &of_hidden, Value::Null).await;
            let told = path == "/timeline" || answer.to_string().contains(CANARY);
            assert!(told, "{} {path}: {answer}", viewer.what);
        }
    }
}
