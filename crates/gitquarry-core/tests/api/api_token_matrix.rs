//! What each scope name lets a token do, over every operation of the route
//! table: the twelve that releases up to 0.8.0 stored, and `repo:create`. The
//! table here is the contract: however the server decides, a token made before
//! keeps this reach and gains nothing. It lost that `account:write` ran its owner's groups, and that `admin:write`
//! changed the members of any group and who is an instance admin.

use ApiScope::{
    AccountRead, AccountWrite, AdminRead, AdminWrite, PackagesRead, PackagesWrite, RepoAdmin, RepoCreate, RepoMerge,
    RepoRead, RepoWrite, TrackerRead, TrackerWrite,
};
use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::http::{Request, header};
use gitquarry_core::api;
use gitquarry_core::api::auth::{ApiPrincipal, Area};
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject, Within};
use gitquarry_core::config::ApiSection;
use gitquarry_core::migrations::{Mode, token_permissions};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::namespaces::group_of;
use gitquarry_test_support::{Page, account, send};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const EVERY: &[ApiScope] = &ApiScope::ALL;
const NONE: &[ApiScope] = &[];
const REPO_READ: &[ApiScope] = &[RepoRead, RepoWrite, RepoMerge, RepoAdmin];
const REPO_WRITE: &[ApiScope] = &[RepoWrite, RepoAdmin];
const MERGE: &[ApiScope] = &[RepoMerge, RepoAdmin];
const REPO_ADMIN: &[ApiScope] = &[RepoAdmin];
const REPO_CREATE: &[ApiScope] = &[RepoCreate];
const TRACKER_READ: &[ApiScope] = &[TrackerRead, TrackerWrite];
const TRACKER_WRITE: &[ApiScope] = &[TrackerWrite];
const PACKAGES_WRITE: &[ApiScope] = &[PackagesWrite];
const ACCOUNT_READ: &[ApiScope] = &[AccountRead, AccountWrite];
const ACCOUNT_WRITE: &[ApiScope] = &[AccountWrite];
const ADMIN_READ: &[ApiScope] = &[AdminRead, AdminWrite];
const ADMIN_WRITE: &[ApiScope] = &[AdminWrite];

/// One request, and the scopes that let it through on their own.
struct Case {
    operation: &'static str,
    /// Under `/_api/v1`, with the captures [`Fixture::fill`] knows.
    path: &'static str,
    body: &'static str,
    anyone: &'static [ApiScope],
    /// Those that do so besides, while the token's owner is an instance admin.
    admins: &'static [ApiScope],
    /// Whether every token gets an answer, and only one let through finds the
    /// repo in it.
    listed: bool,
}

const fn case(operation: &'static str, path: &'static str, anyone: &'static [ApiScope]) -> Case {
    Case {
        operation,
        path,
        body: "",
        anyone,
        admins: NONE,
        listed: false,
    }
}

impl Case {
    const fn body(self, body: &'static str) -> Case {
        Case { body, ..self }
    }

    const fn or_admin(self, admins: &'static [ApiScope]) -> Case {
        Case { admins, ..self }
    }

    const fn listed(self) -> Case {
        Case { listed: true, ..self }
    }
}

const CASES: &[Case] = &[
    case("get_index", "", EVERY),
    case("get_openapi", "/openapi.json", EVERY),
    case("whoami", "/whoami", EVERY),
    case("batch", "/batch", EVERY).body(r#"{"requests":[{"id":"a","path":"/_api/v1/whoami"}]}"#),
    case("list_repos", "/repos", REPO_READ).listed(),
    case("create_repo", "/repos", REPO_CREATE)
        .body(r#"{"name":"fresh"}"#)
        .or_admin(REPO_ADMIN),
    case("get_repo", "/repos/{uid}", REPO_READ),
    case("update_repo", "/repos/{uid}", REPO_ADMIN).body(r#"{"description":"new"}"#),
    case("fork_repo", "/repos/{uid}/forks", REPO_WRITE).body(r#"{"name":"copy"}"#),
    case("get_tree", "/repos/{uid}/tree", REPO_READ),
    case("get_blob", "/repos/{uid}/blob?path=README.md", REPO_READ),
    case("list_commits", "/repos/{uid}/commits", REPO_READ),
    case("create_commit", "/repos/{uid}/commits", REPO_WRITE),
    case("get_diff", "/repos/{uid}/diff?base=main", REPO_READ),
    case("search_code", "/repos/{uid}/search?q=x", REPO_READ),
    // `refs:write` is newer than every scope, so none stands for it.
    case("create_branch", "/repos/{uid}/branches", NONE).body(r#"{"name":"x","target":"main"}"#),
    case("delete_branch", "/repos/{uid}/branches/x", NONE),
    case("create_tag", "/repos/{uid}/tags", NONE).body(r#"{"name":"x","target":"main"}"#),
    case("delete_tag", "/repos/{uid}/tags/x", NONE),
    // As is `rules:write`.
    case("get_rules", "/repos/{uid}/rules", NONE),
    case("update_rules", "/repos/{uid}/rules", NONE).body(r#"{"topics":["x"]}"#),
    case("set_default_branch", "/repos/{uid}/default-branch", NONE).body(r#"{"default_branch":"main"}"#),
    // And `webhooks:*` and `members:*`.
    case("list_webhooks", "/repos/{uid}/webhooks", NONE),
    case("delete_webhook", "/repos/{uid}/webhooks/0123456789abcdef", NONE),
    case("list_repo_members", "/repos/{uid}/members", NONE),
    case("add_repo_member", "/repos/{uid}/members", NONE).body(r#"{"user":"{bob}","role":"guest"}"#),
    case("update_repo_member", "/repos/{uid}/members/{bob}", NONE).body(r#"{"role":"guest"}"#),
    case("remove_repo_member", "/repos/{uid}/members/{bob}", NONE),
    case("search", "/search?type=repos&q=proj", REPO_READ),
    case("search", "/search?type=merges&q=x", REPO_READ),
    case("search", "/search?type=commits&q=x", REPO_READ),
    case("search", "/search?type=merges&q=x&repo={uid}", REPO_READ),
    case("search", "/search?type=code&q=x&repo={uid}", REPO_READ),
    case("list_merge_requests", "/repos/{uid}/merges", REPO_READ),
    case("create_merge_request", "/repos/{uid}/merges", REPO_WRITE),
    case("get_merge_request", "/repos/{uid}/merges/1", REPO_READ),
    case("update_merge_request", "/repos/{uid}/merges/1", REPO_WRITE),
    case(
        "list_merge_request_comments",
        "/repos/{uid}/merges/1/comments",
        REPO_READ,
    ),
    case("comment_merge_request", "/repos/{uid}/merges/1/comments", REPO_WRITE),
    case("get_merge_request_diff", "/repos/{uid}/merges/1/diff", REPO_READ),
    case("list_merge_request_reviews", "/repos/{uid}/merges/1/reviews", REPO_READ),
    case("review_merge_request", "/repos/{uid}/merges/1/reviews", REPO_WRITE),
    case("merge_merge_request", "/repos/{uid}/merges/1/merge", MERGE),
    case("close_merge_request", "/repos/{uid}/merges/1/close", REPO_WRITE),
    case("reopen_merge_request", "/repos/{uid}/merges/1/reopen", REPO_WRITE),
    case("mark_merge_request_ready", "/repos/{uid}/merges/1/ready", REPO_WRITE),
    case("mark_merge_request_draft", "/repos/{uid}/merges/1/draft", REPO_WRITE),
    // These take a `repo:*` scope and a `tracker:*` one, so none is enough alone.
    case("list_merge_request_issues", "/repos/{uid}/merges/1/issues", NONE),
    case("edit_merge_request_issues", "/repos/{uid}/merges/1/issues", NONE),
    case("list_releases", "/repos/{uid}/releases", REPO_READ),
    case("create_release", "/repos/{uid}/releases", REPO_WRITE),
    case("get_release", "/repos/{uid}/releases/v1", REPO_READ),
    case("update_release", "/repos/{uid}/releases/v1", REPO_WRITE),
    case("delete_release", "/repos/{uid}/releases/v1", REPO_WRITE),
    case(
        "upload_release_asset",
        "/repos/{uid}/releases/v1/assets?name=a.txt",
        REPO_WRITE,
    ),
    case(
        "download_release_asset",
        "/repos/{uid}/releases/v1/assets/a.txt",
        REPO_READ,
    ),
    case(
        "delete_release_asset",
        "/repos/{uid}/releases/v1/assets/a.txt",
        REPO_WRITE,
    ),
    // The instance has no tracker, which only a request let through learns.
    case("get_tracker", "/repos/{uid}/tracker", TRACKER_READ),
    case("list_issues", "/repos/{uid}/issues", TRACKER_READ),
    case("create_issue", "/repos/{uid}/issues", TRACKER_WRITE),
    case("list_issue_kinds", "/repos/{uid}/issues/kinds", TRACKER_READ),
    case("batch_issues", "/repos/{uid}/issues/batch", TRACKER_WRITE),
    case("get_issue", "/repos/{uid}/issues/1", TRACKER_READ),
    case("update_issue", "/repos/{uid}/issues/1", TRACKER_WRITE),
    case("close_issue", "/repos/{uid}/issues/1/close", TRACKER_WRITE),
    case("reopen_issue", "/repos/{uid}/issues/1/reopen", TRACKER_WRITE),
    case("list_issue_comments", "/repos/{uid}/issues/1/comments", TRACKER_READ),
    case("comment_issue", "/repos/{uid}/issues/1/comments", TRACKER_WRITE),
    case("get_issue_timeline", "/repos/{uid}/issues/1/timeline", TRACKER_READ),
    case("list_related_issues", "/repos/{uid}/issues/1/related", TRACKER_READ),
    case("edit_related_issues", "/repos/{uid}/issues/1/related", TRACKER_WRITE),
    case("list_issue_questions", "/repos/{uid}/issues/1/questions", TRACKER_READ),
    case("ask_issue_question", "/repos/{uid}/issues/1/questions", TRACKER_WRITE),
    case(
        "answer_issue_question",
        "/repos/{uid}/issues/1/questions/{comment}/answer",
        TRACKER_WRITE,
    ),
    case(
        "withdraw_issue_question",
        "/repos/{uid}/issues/1/questions/{comment}/withdraw",
        TRACKER_WRITE,
    ),
    case(
        "reassign_issue_question",
        "/repos/{uid}/issues/1/questions/{comment}/reassign",
        TRACKER_WRITE,
    ),
    case("list_questions", "/repos/{uid}/questions", TRACKER_READ),
    case(
        "get_issue_subscription",
        "/repos/{uid}/issues/1/subscription",
        TRACKER_READ,
    ),
    case(
        "set_issue_subscription",
        "/repos/{uid}/issues/1/subscription",
        TRACKER_WRITE,
    ),
    case("list_notifications", "/notifications", TRACKER_READ),
    case("mark_notifications_read", "/notifications/read", TRACKER_WRITE).body(r#"{"notifications":[]}"#),
    case("list_issue_time", "/repos/{uid}/issues/1/time", TRACKER_READ),
    case("log_issue_time", "/repos/{uid}/issues/1/time", TRACKER_WRITE),
    case(
        "update_issue_time",
        "/repos/{uid}/issues/1/time/{comment}",
        TRACKER_WRITE,
    ),
    case(
        "delete_issue_time",
        "/repos/{uid}/issues/1/time/{comment}",
        TRACKER_WRITE,
    ),
    // Where there is a tracker this takes `repo:read` too, which
    // `api_merge_issues` covers; a missing tracker is answered before that.
    case(
        "list_issue_merge_requests",
        "/repos/{uid}/issues/1/merges",
        TRACKER_READ,
    ),
    case(
        "update_issue_comment",
        "/repos/{uid}/issues/1/comments/{comment}",
        TRACKER_WRITE,
    ),
    case(
        "delete_issue_comment",
        "/repos/{uid}/issues/1/comments/{comment}",
        TRACKER_WRITE,
    ),
    case("list_milestones", "/repos/{uid}/milestones", TRACKER_READ),
    case("create_milestone", "/repos/{uid}/milestones", TRACKER_WRITE),
    case("get_milestone", "/repos/{uid}/milestones/1", TRACKER_READ),
    case("update_milestone", "/repos/{uid}/milestones/1", TRACKER_WRITE),
    case("close_milestone", "/repos/{uid}/milestones/1/close", TRACKER_WRITE),
    case("reopen_milestone", "/repos/{uid}/milestones/1/reopen", TRACKER_WRITE),
    case("get_board", "/repos/{uid}/board", TRACKER_READ),
    case("add_board_card", "/repos/{uid}/board/columns/0/cards", TRACKER_WRITE),
    case("move_board_card", "/repos/{uid}/board/cards/1/move", TRACKER_WRITE),
    case("remove_board_card", "/repos/{uid}/board/cards/1", TRACKER_WRITE),
    // `tracker_settings:write` is newer than every scope too.
    case("get_tracker_settings", "/repos/{uid}/tracker/settings", NONE),
    case("update_tracker_settings", "/repos/{uid}/tracker/settings", NONE).body(r#"{"labels":[]}"#),
    case("list_board_columns", "/repos/{uid}/board/columns", NONE),
    case("add_board_column", "/repos/{uid}/board/columns", NONE).body(r#"{"name":"x"}"#),
    case("update_board_column", "/repos/{uid}/board/columns/0", NONE).body(r#"{"name":"x"}"#),
    case("remove_board_column", "/repos/{uid}/board/columns/0", NONE),
    case("delete_package", "/packages/{me}/npm/pad", PACKAGES_WRITE),
    case(
        "delete_package_version",
        "/packages/{me}/npm/pad/versions/1.0.0",
        PACKAGES_WRITE,
    ),
    case("revoke_token", "/tokens/self", EVERY),
    case("add_token_repos", "/tokens/self/repos", REPO_ADMIN).body(r#"{"repos":["{uid}"]}"#),
    case("list_token_audit", "/tokens/self/audit", EVERY),
    case("renew_token", "/tokens/self/renew", EVERY),
    case("list_users", "/users", NONE).or_admin(ADMIN_READ),
    case("list_users", "/users?username=bob", ACCOUNT_READ).or_admin(ADMIN_READ),
    case("create_user", "/users", NONE)
        .body(r#"{"username":"carol"}"#)
        .or_admin(ADMIN_WRITE),
    case("get_user", "/users/{my_uid}", ACCOUNT_READ).or_admin(ADMIN_READ),
    case("update_user", "/users/{my_uid}", ACCOUNT_WRITE).body(r#"{"theme":"dark"}"#),
    case("update_user", "/users/{my_uid}", NONE)
        .body(r#"{"storage_quota_bytes":1}"#)
        .or_admin(ADMIN_WRITE),
    case("update_user", "/users/{bob}", NONE)
        .body(r#"{"storage_quota_bytes":1}"#)
        .or_admin(ADMIN_WRITE),
    case("update_user", "/users/{bob}", NONE).body(r#"{"is_admin":true}"#),
    case("delete_user", "/users/{bob}", NONE),
    case("list_user_tokens", "/users/{my_uid}/tokens", ACCOUNT_READ).or_admin(ADMIN_READ),
    case("list_user_tokens", "/users/{bob}/tokens", NONE).or_admin(ADMIN_READ),
    case("list_groups", "/groups", ACCOUNT_READ).or_admin(ADMIN_READ),
    case("create_group", "/groups", NONE)
        .body(r#"{"name":"fresh"}"#)
        .or_admin(ADMIN_WRITE),
    case("create_group", "/groups", NONE)
        .body(r#"{"name":"sub","parent":"{group}"}"#)
        .or_admin(ADMIN_WRITE),
    case("get_group", "/groups/{group}", ACCOUNT_READ).or_admin(ADMIN_READ),
    case("update_group", "/groups/{group}", NONE)
        .body(r#"{"description":"new"}"#)
        .or_admin(ADMIN_WRITE),
    case("update_group", "/groups/{group}", NONE)
        .body(r#"{"storage_quota_bytes":1}"#)
        .or_admin(ADMIN_WRITE),
    case("delete_group", "/groups/{group}", NONE),
    case("add_group_member", "/groups/{group}/members", NONE).body(r#"{"user":"{bob}","role":"guest"}"#),
    case("update_group_member", "/groups/{group}/members/{member}", NONE).body(r#"{"role":"guest"}"#),
    case("remove_group_member", "/groups/{group}/members/{member}", NONE),
    // An admin's reach is over anyone's tokens, not over a list of their own.
    case("list_tokens", "/tokens", ACCOUNT_READ),
    case("get_token", "/tokens/{my_token}", ACCOUNT_READ).or_admin(ADMIN_READ),
    case("get_token", "/tokens/{bobs_token}", NONE).or_admin(ADMIN_READ),
    // What a token takes from itself, it needs nothing for.
    case("update_token", "/tokens/{self}", EVERY),
    // Another's, it changes only if it covers it, and no scope covers a git token.
    case("update_token", "/tokens/{my_token}", NONE),
    case("update_token", "/tokens/{bobs_token}", NONE),
    case("update_token", "/tokens/{my_reader}", ACCOUNT_WRITE),
    case("revoke_token_by_uid", "/tokens/{my_token}", ACCOUNT_WRITE).or_admin(ADMIN_WRITE),
    case("revoke_token_by_uid", "/tokens/{bobs_token}", NONE).or_admin(ADMIN_WRITE),
    case("renew_token_by_uid", "/tokens/{self}/renew", ACCOUNT_WRITE),
    // Newer than every scope, so none stands for it, an instance admin's included.
    case("list_audit", "/audit", NONE),
];

/// How the token of a request got to be stored as it is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Form {
    /// Made by this release.
    Made,
    /// Left by 0.8.0.
    Older,
    /// Left by 0.8.0 and then migrated.
    Migrated,
}

/// Everything the token's owner has, and `bob`, a stranger to it.
struct Fixture {
    form: Form,
    ctx: Arc<AppContext>,
    owner: Uid,
    owner_is_admin: bool,
    repo: Uid,
    captures: Vec<(&'static str, String)>,
}

async fn create_repo(ctx: &AppContext, full_name: &str) -> Uid {
    gitquarry_core::domain::repo::create(ctx, full_name, None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid
}

async fn git_token(ctx: &AppContext, owner: &Uid, repo: &Uid) -> Uid {
    let repos = BTreeMap::from([(repo.clone(), Permission::Owner)]);
    domain::pat::create(ctx, owner, "laptop", repos, Lifetime::Default)
        .await
        .unwrap()
        .unwrap()
        .0
        .uid
}

/// An API token `account:write` covers and `admin:write` doesn't.
async fn account_reader(ctx: &AppContext, owner: &Uid) -> Uid {
    let grant = ApiGrant {
        scopes: BTreeSet::from([AccountRead]),
        ..ApiGrant::default()
    };
    domain::pat::create_api(ctx, owner, "reader", BTreeMap::new(), grant, Lifetime::Default)
        .await
        .unwrap()
        .unwrap()
        .0
        .uid
}

async fn fixture(dir: &Path, owner_is_admin: bool, form: Form) -> Fixture {
    let section = ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    };
    let ctx = Arc::new(AppContext {
        api_limits: ApiLimits::new(&section),
        ..gitquarry_test_support::ctx(dir)
    });
    let backend = ctx.backend();
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    let (stored, etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    let mut stored = stored.unwrap();
    stored.is_admin = owner_is_admin;
    let _ = access::put_user(backend.as_ref(), &ctx.cipher, &stored, etag.as_deref())
        .await
        .unwrap();
    let repo = create_repo(&ctx, "alice/proj").await;
    let _ = domain::group::create(&ctx, "team", None, alice.clone(), None, Locale::DEFAULT)
        .await
        .unwrap()
        .unwrap();
    let group = access::get_group(backend.as_ref(), &ctx.cipher, "team")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid;
    let member = account(&ctx, "member", None).await.uid;
    let (team, etag) = access::get_group(backend.as_ref(), &ctx.cipher, "team").await.unwrap();
    let mut team = team.unwrap();
    domain::group::set_member(&ctx, &mut team, "member", "developer", Locale::DEFAULT)
        .await
        .unwrap();
    let _ = access::put_group(backend.as_ref(), &ctx.cipher, &team, etag.as_deref())
        .await
        .unwrap();
    let bobs_repo = create_repo(&ctx, "bob/proj").await;
    let captures = vec![
        ("{uid}", repo.to_string()),
        ("{me}", "alice".to_string()),
        ("{my_uid}", alice.to_string()),
        ("{my_token}", git_token(&ctx, &alice, &repo).await.to_string()),
        ("{my_reader}", account_reader(&ctx, &alice).await.to_string()),
        ("{bob}", bob.to_string()),
        ("{bobs_token}", git_token(&ctx, &bob, &bobs_repo).await.to_string()),
        ("{group}", group.to_string()),
        ("{member}", member.to_string()),
        ("{comment}", "00000000000000000000000000000001-0123abcd".to_string()),
    ];
    Fixture {
        form,
        ctx,
        owner: alice,
        owner_is_admin,
        repo,
        captures,
    }
}

impl Fixture {
    /// The uid and secret of an API token over the repo.
    async fn token(&self, scopes: &[ApiScope], ceiling: Permission) -> (Uid, String) {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([(self.repo.clone(), ceiling.max(Permission::Reporter))]);
        let (token, secret) = gitquarry_test_support::token_made_as_admin(
            &self.ctx,
            &self.owner,
            "agent",
            repos,
            grant,
            Lifetime::Default,
        )
        .await
        .unwrap()
        .unwrap();
        let backend = self.ctx.backend();
        if ceiling == Permission::Guest {
            gitquarry_test_support::stored_as_guest(backend.as_ref(), &self.ctx.cipher, &token.uid, &self.repo).await;
        }
        if self.form != Form::Made {
            gitquarry_test_support::stored_by_names(backend.as_ref(), &self.ctx.cipher, &token.uid, scopes).await;
        }
        if self.form == Form::Migrated {
            let migrated = token_permissions::run(&backend, &self.ctx.cipher, Mode::Apply)
                .await
                .unwrap();
            assert_eq!((migrated.changed, migrated.incomplete), (1, 0));
        }
        (token.uid, secret)
    }

    async fn principal(&self, scopes: &[ApiScope], ceiling: Permission) -> ApiPrincipal {
        let (_, secret) = self.token(scopes, ceiling).await;
        let (mut parts, ()) = Request::get("/_api/v1/whoami")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(())
            .unwrap()
            .into_parts();
        ApiPrincipal::from_request_parts(&mut parts, &self.ctx).await.unwrap()
    }

    fn fill(&self, template: &str, token: &Uid) -> String {
        self.captures
            .iter()
            .fold(template.replace("{self}", token.as_str()), |text, (capture, value)| {
                text.replace(capture, value)
            })
    }

    async fn call(&self, method: &str, uri: &str, secret: &str, body: String) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(format!("/_api/v1{uri}"))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(Body::from(body))
            .unwrap();
        send(&app, request).await
    }

    /// The method of every documented operation, by its id.
    async fn operations(&self) -> BTreeMap<String, String> {
        let (_, secret) = self.token(&[RepoRead], Permission::Reporter).await;
        let page = self.call("GET", "/openapi.json", &secret, String::new()).await;
        let spec: Value = serde_json::from_str(&page.body).unwrap();
        spec["paths"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|item| item.as_object().unwrap())
            .filter_map(|(method, op)| Some((op["operationId"].as_str()?.to_string(), method.to_ascii_uppercase())))
            .collect()
    }

    /// Whether the token was let through, whatever became of the request
    /// afterwards: most name something the fixture doesn't have.
    fn let_through(&self, case: &Case, page: &Page) -> bool {
        if case.listed {
            assert!(page.status.is_success(), "{}: {}", case.operation, page.body);
            return page.body.contains(self.repo.as_str());
        }
        if page.status.is_success() {
            return true;
        }
        let error: Value = serde_json::from_str(&page.body).unwrap();
        let code = error["code"].as_str().unwrap();
        let broken = ["internal", "rate_limited", "invalid_token", "method_not_allowed"];
        assert!(!broken.contains(&code), "{}: {}", case.operation, page.body);
        // A repo, group or token out of reach is answered as a missing one.
        let hidden = code == "not_found" && error["message"].as_str().unwrap().ends_with("for this token");
        code != "forbidden" && !hidden
    }
}

/// Every write is a dry run, which is refused as the write itself is.
async fn walk_every_operation(owner_is_admin: bool, form: Form) {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), owner_is_admin, form).await;
    let methods = fx.operations().await;
    let walked: BTreeSet<&str> = CASES.iter().map(|case| case.operation).collect();
    let documented: BTreeSet<&str> = methods.keys().map(String::as_str).collect();
    assert_eq!(walked, documented);

    let mut wrong = Vec::new();
    for scope in ApiScope::ALL {
        let (token, secret) = fx.token(&[scope], Permission::Owner).await;
        for case in CASES {
            let method = &methods[case.operation];
            let mut uri = fx.fill(case.path, &token);
            // The batch only reads, and takes no parameter.
            if method != "GET" && case.operation != "batch" {
                uri.push(if uri.contains('?') { '&' } else { '?' });
                uri.push_str("dry_run=true");
            }
            let page = fx.call(method, &uri, &secret, fx.fill(case.body, &token)).await;
            // A token with permissions over the instance is renewed only for an admin.
            let outranks = !fx.owner_is_admin
                && case.operation == "renew_token"
                && case.path == "/tokens/self/renew"
                && matches!(scope, ApiScope::AdminRead | ApiScope::AdminWrite);
            let expected =
                !outranks && case.anyone.contains(&scope) || (fx.owner_is_admin && case.admins.contains(&scope));
            if fx.let_through(case, &page) != expected {
                wrong.push(format!(
                    "{} on {} {}: expected {expected}, got {} {}",
                    scope.as_str(),
                    case.operation,
                    case.path,
                    page.status,
                    page.body
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_token_made_now_reaches_what_its_scope_always_did() {
    for owner_is_admin in [false, true] {
        walk_every_operation(owner_is_admin, Form::Made).await;
    }
}

#[tokio::test]
async fn a_token_an_older_release_stored_reaches_what_it_did_there() {
    for owner_is_admin in [false, true] {
        walk_every_operation(owner_is_admin, Form::Older).await;
    }
}

#[tokio::test]
async fn a_migrated_token_reaches_what_it_did_before() {
    for owner_is_admin in [false, true] {
        walk_every_operation(owner_is_admin, Form::Migrated).await;
    }
}

/// What `account:write` was in one, each of its parts reaches alone.
#[tokio::test]
async fn each_account_permission_reaches_its_own_area_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), false, Form::Made).await;
    let methods = fx.operations().await;
    let requests = [
        (
            Subject::Profile,
            Level::Write,
            "update_user",
            "/users/{my_uid}",
            r#"{"theme":"dark"}"#,
        ),
        (Subject::Tokens, Level::Read, "list_tokens", "/tokens", ""),
        (
            Subject::Tokens,
            Level::Write,
            "revoke_token_by_uid",
            "/tokens/{my_token}",
            "",
        ),
        (Subject::Groups, Level::Read, "get_group", "/groups/{group}", ""),
        (
            Subject::Groups,
            Level::Write,
            "update_group",
            "/groups/{group}",
            r#"{"description":"new"}"#,
        ),
        (
            Subject::Groups,
            Level::Write,
            "add_group_member",
            "/groups/{group}/members",
            r#"{"user":"{bob}","role":"developer"}"#,
        ),
    ];
    for held in [Subject::Profile, Subject::Tokens, Subject::Groups] {
        for level in [Level::Read, Level::Write] {
            let grant = ApiGrant {
                permissions: BTreeMap::from([(held, level)]),
                groups: (held == Subject::Groups).then_some(Within::Own),
                ..ApiGrant::default()
            };
            let made = gitquarry_test_support::token_made_as_admin(
                &fx.ctx,
                &fx.owner,
                "agent",
                BTreeMap::new(),
                grant,
                Lifetime::Default,
            );
            let (token, secret) = made.await.unwrap().unwrap();
            for (subject, needed, operation, path, body) in requests {
                let request = case(operation, path, NONE);
                let method = &methods[operation];
                let query = if method == "GET" { "" } else { "?dry_run=true" };
                let uri = format!("{}{query}", fx.fill(path, &token.uid));
                let page = fx.call(method, &uri, &secret, fx.fill(body, &token.uid)).await;
                assert_eq!(
                    fx.let_through(&request, &page),
                    subject == held && level >= needed,
                    "{held:?} {level:?} on {operation}: {}",
                    page.body
                );
            }
        }
    }
}

/// What `admin:write` was in one, and the audit log beside it, each of its parts
/// reaches alone; and nothing once the token's owner is no instance admin.
#[tokio::test]
async fn each_admin_permission_reaches_its_own_area_and_no_other() {
    use Level::{Read, Write};
    use Subject::{AdminAudit, AdminGroups, AdminTokens, AdminUsers};
    let quota = r#"{"storage_quota_bytes":1}"#;
    let requests = [
        (AdminUsers, Read, "list_users", "/users", ""),
        (AdminUsers, Read, "list_users", "/users?username=bob", ""),
        (AdminUsers, Read, "get_user", "/users/{bob}", ""),
        (AdminUsers, Write, "create_user", "/users", r#"{"username":"carol"}"#),
        (AdminUsers, Write, "update_user", "/users/{bob}", quota),
        (AdminGroups, Read, "list_groups", "/groups", ""),
        (AdminGroups, Read, "get_group", "/groups/{others}", ""),
        (AdminGroups, Write, "create_group", "/groups", r#"{"name":"fresh"}"#),
        (AdminGroups, Write, "update_group", "/groups/{others}", quota),
        (AdminTokens, Read, "list_user_tokens", "/users/{bob}/tokens", ""),
        (AdminTokens, Read, "get_token", "/tokens/{bobs_token}", ""),
        (AdminTokens, Write, "revoke_token_by_uid", "/tokens/{bobs_token}", ""),
        (AdminAudit, Read, "list_audit", "/audit", ""),
    ];
    // Left to the web, or to a permission of the owner's own.
    let refused = [
        ("update_user", "/users/{bob}", r#"{"is_admin":true}"#),
        ("delete_user", "/users/{bob}", ""),
        ("delete_group", "/groups/{others}", ""),
        (
            "add_group_member",
            "/groups/{others}/members",
            r#"{"user":"{bob}","role":"guest"}"#,
        ),
        ("list_tokens", "/tokens", ""),
        ("get_repo", "/repos/{uid}", ""),
    ];
    for owner_is_admin in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut fx = fixture(dir.path(), owner_is_admin, Form::Made).await;
        let bob = Uid::from(fx.fill("{bob}", &fx.owner));
        let others = group_of(&fx.ctx, &bob, "others", None).await;
        fx.captures.push(("{others}", others.uid.to_string()));
        let methods = fx.operations().await;
        for held in [AdminUsers, AdminGroups, AdminTokens, AdminAudit] {
            for level in [Read, Write] {
                let grant = ApiGrant {
                    permissions: BTreeMap::from([(held, level)]),
                    ..ApiGrant::default()
                };
                let repos = BTreeMap::from([(fx.repo.clone(), Permission::Owner)]);
                let made = gitquarry_test_support::token_made_as_admin(
                    &fx.ctx,
                    &fx.owner,
                    "agent",
                    repos,
                    grant,
                    Lifetime::Default,
                );
                let (token, secret) = made.await.unwrap().unwrap();
                let ask = async |operation: &'static str, path: &'static str, body: &'static str| {
                    let method = &methods[operation];
                    let query = if method == "GET" { "" } else { "?dry_run=true" };
                    let uri = format!("{}{query}", fx.fill(path, &token.uid));
                    let page = fx.call(method, &uri, &secret, fx.fill(body, &token.uid)).await;
                    (fx.let_through(&case(operation, path, NONE), &page), page.body)
                };
                for (subject, needed, operation, path, body) in requests {
                    let (passed, answer) = ask(operation, path, body).await;
                    assert_eq!(
                        passed,
                        owner_is_admin && subject == held && level >= needed,
                        "admin {owner_is_admin}, {held:?} {level:?} on {operation} {path}: {answer}"
                    );
                }
                for (operation, path, body) in refused {
                    let (passed, answer) = ask(operation, path, body).await;
                    assert!(!passed, "{held:?} {level:?} on {operation}: {answer}");
                }
            }
        }
    }
}

/// The tier `scope` gives in `area` on a repo named at `owner`.
fn tier(scope: ApiScope, area: Area) -> Option<Permission> {
    match (scope, area) {
        (RepoAdmin, Area::Repo | Area::Merge) => Some(Permission::Owner),
        (RepoWrite, Area::Repo) | (RepoMerge, Area::Merge) | (TrackerWrite, Area::Tracker) => {
            Some(Permission::Developer)
        }
        (RepoRead | RepoMerge, Area::Repo) | (TrackerRead, Area::Tracker) => Some(Permission::Reporter),
        _ => None,
    }
}

fn packages_tier(scope: ApiScope) -> Option<Permission> {
    match scope {
        PackagesWrite => Some(Permission::Developer),
        PackagesRead => Some(Permission::Reporter),
        _ => None,
    }
}

const FORMS: [Form; 3] = [Form::Made, Form::Older, Form::Migrated];
const AREAS: [Area; 3] = [Area::Repo, Area::Merge, Area::Tracker];

#[tokio::test]
async fn the_repo_ceiling_caps_the_tier_of_each_scope() {
    for form in FORMS {
        let dir = tempfile::tempdir().unwrap();
        let fx = fixture(dir.path(), false, form).await;
        for scope in ApiScope::ALL {
            for ceiling in [
                Permission::Guest,
                Permission::Reporter,
                Permission::Developer,
                Permission::Maintainer,
                Permission::Owner,
            ] {
                let alice = fx.principal(&[scope], ceiling).await;
                for area in AREAS {
                    let expected = tier(scope, area).map(|tier| tier.min(ceiling));
                    assert_eq!(
                        alice.ceiling(&fx.ctx, area, &fx.repo).await.unwrap(),
                        expected,
                        "{form:?} {scope:?} {area:?} {ceiling:?}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn two_scopes_reach_what_the_higher_one_does() {
    for form in FORMS {
        let dir = tempfile::tempdir().unwrap();
        let fx = fixture(dir.path(), false, form).await;
        for (at, first) in ApiScope::ALL.into_iter().enumerate() {
            for &second in &ApiScope::ALL[at + 1..] {
                let alice = fx.principal(&[first, second], Permission::Owner).await;
                for area in AREAS {
                    let expected = tier(first, area).max(tier(second, area));
                    assert_eq!(
                        alice.ceiling(&fx.ctx, area, &fx.repo).await.unwrap(),
                        expected,
                        "{form:?} {first:?} {second:?} {area:?}"
                    );
                }
                assert_eq!(
                    alice.packages_ceiling(),
                    packages_tier(first).max(packages_tier(second)),
                    "{form:?} {first:?} {second:?}"
                );
            }
        }
    }
}
