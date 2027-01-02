//! `GET /_api/v1` and `GET /_api/v1/openapi.json` as a client sees them,
//! through `api::router`: the document is valid OpenAPI 3.1 as far as an
//! offline check can tell, it lists exactly the routes the router answers,
//! every error code, and its schemas hold the live answers' fields.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::error::ErrorCode;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::config::ApiSection;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::merge_requests::{self, MergeRequestMeta};
use gitquarry_core::storage::search_index::{self, IndexedCommit, SearchIndex};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::webhooks::WebhookEvent;
use gitquarry_i18n::Locale;
use gitquarry_test_support::webhooks::webhook_to;
use gitquarry_test_support::{Page, Work, account, send};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const METHODS: [&str; 5] = ["GET", "POST", "PATCH", "DELETE", "PUT"];

struct Fixture {
    ctx: Arc<AppContext>,
    repo: Uid,
    alice: Uid,
    bearer: String,
    _work: Work,
}

/// `alice/proj` with one commit on `main`, and a token naming it with every
/// scope and those none has of the repo's settings, under a rate limit no test here
/// reaches.
async fn fixture(dir: &Path) -> Fixture {
    let section = ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    };
    let ctx = Arc::new(AppContext {
        api_limits: ApiLimits::new(&section),
        ..gitquarry_test_support::ctx(dir)
    });
    let alice = account(&ctx, "alice", None).await;
    let resolved = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("README.md", "hello\n"), ("src/lib.rs", "fn a() {}\n")], "first")
        .await;
    work.push(&resolved, "refs/heads/main").await;
    let grant = ApiGrant {
        scopes: ApiScope::ALL.into_iter().collect(),
        ..ApiGrant::default()
    };
    let mut grant = grant.translated().into_owned();
    let settings = [
        Subject::Rules,
        Subject::TrackerSettings,
        Subject::Webhooks,
        Subject::Members,
    ];
    grant
        .permissions
        .extend(settings.map(|subject| (subject, Level::Write)));
    let repos = BTreeMap::from([(resolved.uid.clone(), Permission::Owner)]);
    let secret =
        gitquarry_test_support::token_made_as_admin(&ctx, &alice.uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
    Fixture {
        ctx,
        repo: resolved.uid,
        alice: alice.uid,
        bearer: format!("Bearer {secret}"),
        _work: work,
    }
}

impl Fixture {
    async fn call(&self, method: &str, uri: &str, bearer: Option<&str>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(Method::from_bytes(method.as_bytes()).unwrap())
            .uri(uri)
            .header(header::HOST, "git.example.com");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, bearer);
        }
        send(&app, request.body(Body::empty()).unwrap()).await
    }

    async fn get(&self, uri: &str) -> Value {
        let page = self.call("GET", uri, Some(&self.bearer)).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        serde_json::from_str(&page.body).unwrap()
    }

    /// `template` with each capture standing for something this fixture
    /// has, or could have.
    fn concrete(&self, template: &str) -> String {
        template
            .replace("{uid}", self.repo.as_str())
            .replace("{number}", "1")
            .replace("{tag}", "v1%2Frc1")
            .replace("{name}", "a.txt")
            .replace("{user_uid}", self.alice.as_str())
            .replace("{group_uid}", Uid::new().as_str())
            .replace("{token_uid}", Uid::new().as_str())
            .replace("{comment_id}", "00000000000000000000000000000001-0123abcd")
            .replace("{time_id}", "00000000000000000000000000000001-0123abcd")
            .replace("{question_id}", "00000000000000000000000000000001-0123abcd")
            .replace("{webhook_id}", "0123456789abcdef")
            .replace("{namespace}", "alice")
            .replace("{format}", "npm")
            .replace("{package}", "pad")
            .replace("{version}", "1.0.0")
    }
}

/// The documented (path, method) pairs.
fn operations(spec: &Value) -> BTreeSet<(String, String)> {
    spec["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, item)| {
            item.as_object()
                .unwrap()
                .keys()
                .map(move |method| (path.clone(), method.to_ascii_uppercase()))
        })
        .collect()
}

/// `value` with a `$ref` followed, once.
fn resolve<'a>(spec: &'a Value, value: &'a Value) -> &'a Value {
    match value.get("$ref").and_then(Value::as_str) {
        Some(pointer) => spec
            .pointer(pointer.strip_prefix('#').unwrap())
            .unwrap_or_else(|| panic!("dangling {pointer}")),
        None => value,
    }
}

/// Every `$ref` under `value`.
fn refs<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(pointer)) = map.get("$ref") {
                found.push(pointer);
            }
            map.values().for_each(|v| refs(v, found));
        }
        Value::Array(items) => items.iter().for_each(|v| refs(v, found)),
        _ => {}
    }
}

/// The property names a schema (with its `$ref` and `allOf`) gives an
/// object.
fn properties(spec: &Value, schema: &Value) -> BTreeSet<String> {
    let schema = resolve(spec, schema);
    let mut names: BTreeSet<String> = schema["properties"]
        .as_object()
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();
    for part in schema["allOf"].as_array().into_iter().flatten() {
        names.extend(properties(spec, part));
    }
    names
}

#[track_caller]
fn same_fields(spec: &Value, schema: &str, answer: &Value) {
    let documented = properties(spec, &spec["components"]["schemas"][schema]);
    let sent: BTreeSet<String> = answer.as_object().unwrap().keys().cloned().collect();
    assert_eq!(documented, sent, "{schema} doesn't match the answer {answer}");
}

#[tokio::test]
async fn the_discovery_endpoints_need_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    for uri in ["/_api/v1", "/_api/v1/openapi.json"] {
        let page = fixture.call("GET", uri, None).await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{uri}");
        let body: Value = serde_json::from_str(&page.body).unwrap();
        assert_eq!(body["code"], "unauthenticated");
    }
}

#[tokio::test]
async fn the_document_is_structurally_valid_openapi_3_1() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let page = fixture
        .call("GET", "/_api/v1/openapi.json", Some(&fixture.bearer))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/json");
    let spec: Value = serde_json::from_str(&page.body).unwrap();

    assert_eq!(spec["openapi"], "3.1.0");
    assert!(spec["info"]["title"].is_string());
    assert_eq!(spec["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(spec["components"]["securitySchemes"]["bearer"]["scheme"] == "bearer");

    let mut pointers = Vec::new();
    refs(&spec, &mut pointers);
    assert!(!pointers.is_empty());
    for pointer in pointers {
        let local = pointer
            .strip_prefix('#')
            .unwrap_or_else(|| panic!("{pointer} isn't local"));
        assert!(spec.pointer(local).is_some(), "dangling {pointer}");
    }

    let mut ids = BTreeSet::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        assert!(path.starts_with("/_api/v1"), "{path}");
        let captures: BTreeSet<&str> = path
            .split('/')
            .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
            .collect();
        for (method, op) in item.as_object().unwrap() {
            assert!(
                ["get", "post", "patch", "delete"].contains(&method.as_str()),
                "{method}"
            );
            let id = op["operationId"].as_str().unwrap();
            assert!(ids.insert(id.to_string()), "operationId {id} is not unique");
            assert!(!op["summary"].as_str().unwrap().is_empty(), "{id} has no summary");
            for scheme in op["security"].as_array().unwrap() {
                for name in scheme.as_object().unwrap().keys() {
                    assert!(
                        spec["components"]["securitySchemes"].get(name).is_some(),
                        "{id}: {name}"
                    );
                }
            }
            let params: Vec<&Value> = op["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| resolve(&spec, p))
                .collect();
            let in_path: BTreeSet<&str> = params
                .iter()
                .filter(|p| p["in"] == "path")
                .inspect(|p| assert_eq!(p["required"], true, "{id}: {p}"))
                .map(|p| p["name"].as_str().unwrap())
                .collect();
            assert_eq!(in_path, captures, "{id}: path parameters");
            for p in &params {
                assert!(
                    ["path", "query", "header"].contains(&p["in"].as_str().unwrap()),
                    "{id}: {p}"
                );
                assert!(p["schema"].is_object(), "{id}: {p}");
            }
            // The batch is a `POST` that only reads.
            let writes = method != "get" && id != "batch";
            let named = |name: &str| params.iter().any(|p| p["name"] == name);
            assert_eq!(named("dry_run"), writes, "{id}: dry_run");
            assert_eq!(named("Idempotency-Key"), writes, "{id}: Idempotency-Key");
            let responses = op["responses"].as_object().unwrap();
            let refused = ["delete_user", "delete_group"].contains(&id);
            let succeeds = responses.keys().any(|s| s.starts_with('2'));
            assert_eq!(succeeds, !refused, "{id}: a success");
            assert!(
                !refused || responses.contains_key("403"),
                "{id} doesn't say it is refused"
            );
            for status in responses.keys() {
                assert!(status.len() == 3 && status.parse::<u16>().is_ok(), "{id}: {status}");
            }
            assert!(responses.contains_key("401") && responses.contains_key("429"), "{id}");
        }
    }
}

#[tokio::test]
async fn the_document_asks_merge_write_for_a_merge() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let spec = fixture.get("/_api/v1/openapi.json").await;
    let merge = &spec["paths"]["/_api/v1/repos/{uid}/merges/{number}/merge"]["post"];
    assert_eq!(merge["x-gitquarry-scope"], "merge:write");
    assert_eq!(merge["x-gitquarry-permission"], "developer");
}

#[tokio::test]
async fn the_document_asks_groups_write_for_running_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let spec = fixture.get("/_api/v1/openapi.json").await;
    for (path, method) in [
        ("/groups", "post"),
        ("/groups/{group_uid}", "patch"),
        ("/groups/{group_uid}/members", "post"),
        ("/groups/{group_uid}/members/{user_uid}", "patch"),
        ("/groups/{group_uid}/members/{user_uid}", "delete"),
    ] {
        let op = &spec["paths"][format!("/_api/v1{path}")][method];
        assert_eq!(op["x-gitquarry-scope"], "groups:write", "{method} {path}");
        assert_eq!(op["security"][0]["bearer"][0], "groups:write", "{method} {path}");
        let description = op["description"].as_str().unwrap();
        assert!(!description.contains("account:write"), "{description}");
    }
    let reads = &spec["paths"]["/_api/v1/groups/{group_uid}"]["get"];
    assert_eq!(reads["x-gitquarry-scope"], "groups:read");
}

#[tokio::test]
async fn the_document_offers_no_power_to_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let spec = fixture.get("/_api/v1/openapi.json").await;
    let schemas = &spec["components"]["schemas"];
    for schema in ["UserCreate", "UserUpdate"] {
        assert!(!properties(&spec, &schemas[schema]).contains("is_admin"), "{schema}");
    }
    for schema in ["GroupMemberAdd", "GroupMemberUpdate"] {
        let roles = &schemas[schema]["properties"]["role"]["enum"];
        assert_eq!(
            *roles,
            serde_json::json!(["guest", "reporter", "developer"]),
            "{schema}"
        );
    }
}

/// A token confirms nobody's identity, so the instance's settings, its backups
/// among them, are changed on the web or by the operator on the server. The
/// document lists every route, see [`the_document_lists_exactly_the_routes_that_answer`].
#[tokio::test]
async fn the_document_offers_no_instance_settings_or_backups() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let spec = fixture.get("/_api/v1/openapi.json").await;
    let documented = operations(&spec);
    assert!(!documented.is_empty());
    for (path, method) in &documented {
        // What the issues of one repo can be.
        if path.ends_with("/repos/{uid}/tracker/settings") {
            continue;
        }
        for word in ["backup", "settings", "restore", "schedule"] {
            assert!(!path.contains(word), "{method} {path}");
        }
    }
    let schemas = spec["components"]["schemas"].as_object().unwrap();
    for (name, schema) in schemas {
        let fields = properties(&spec, schema);
        assert!(
            !fields.iter().any(|field| field.contains("backup")),
            "{name}: {fields:?}"
        );
    }
}

#[tokio::test]
async fn every_error_code_is_in_the_document_with_its_status() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let spec = fixture.get("/_api/v1/openapi.json").await;
    let code = &spec["components"]["schemas"]["ErrorCode"];
    let listed: BTreeSet<&str> = code["enum"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(listed.len(), ErrorCode::ALL.len());
    for error in ErrorCode::ALL {
        assert!(listed.contains(error.as_str()), "{} is missing", error.as_str());
        let meaning = code["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["const"] == error.as_str())
            .unwrap();
        assert_eq!(meaning["x-http-status"], error.status().as_u16(), "{}", error.as_str());
    }
}

#[tokio::test]
async fn the_document_lists_exactly_the_routes_that_answer() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let spec = fixture.get("/_api/v1/openapi.json").await;
    let documented = operations(&spec);
    let paths: BTreeSet<&String> = documented.iter().map(|(path, _)| path).collect();

    for path in paths {
        for method in METHODS {
            // A write probed as a dry run, so nothing (the token included)
            // changes between probes.
            let uri = match method {
                "GET" => fixture.concrete(path),
                _ => format!("{}?dry_run=true", fixture.concrete(path)),
            };
            let page = fixture.call(method, &uri, Some(&fixture.bearer)).await;
            let body: Value = serde_json::from_str(&page.body).unwrap_or(Value::Null);
            let route_missing = (page.status == StatusCode::NOT_FOUND && body["message"] == "no such endpoint")
                || page.status == StatusCode::METHOD_NOT_ALLOWED;
            let listed = documented.contains(&(path.clone(), method.to_string()));
            assert_eq!(!route_missing, listed, "{method} {path}: {} {}", page.status, page.body);
            if !listed {
                assert_eq!(body["code"], "method_not_allowed", "{method} {path}");
            }
        }
    }

    for uri in [
        "/_api/v1/nope".to_string(),
        "/_api/v1/whoami/extra".to_string(),
        format!("/_api/v1/repos/{}/nothing", fixture.repo),
        format!("/_api/v1/repos/{}/merges/1/approve", fixture.repo),
    ] {
        let page = fixture.call("GET", &uri, Some(&fixture.bearer)).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{uri}");
        let body: Value = serde_json::from_str(&page.body).unwrap();
        assert_eq!(body["message"], "no such endpoint", "{uri}");
    }
}

#[tokio::test]
async fn the_index_lists_what_the_document_describes() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let spec = fixture.get("/_api/v1/openapi.json").await;
    let index = fixture.get("/_api/v1").await;

    assert_eq!(index["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(index["openapi"], "http://git.example.com/_api/v1/openapi.json");
    let mut listed = BTreeSet::new();
    for resource in index["resources"].as_array().unwrap() {
        assert!(resource["name"].is_string());
        let template = resource["url_template"].as_str().unwrap();
        let path = template.strip_prefix("http://git.example.com").unwrap();
        let methods = resource["methods"].as_array().unwrap();
        assert_eq!(methods.len(), resource["operations"].as_array().unwrap().len());
        for method in methods {
            listed.insert((path.to_string(), method.as_str().unwrap().to_string()));
        }
    }
    assert_eq!(listed, operations(&spec));
    same_fields(&spec, "Index", &index);
}

#[tokio::test]
async fn the_schemas_hold_the_fields_the_answers_send() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixture(dir.path()).await;
    let spec = fixture.get("/_api/v1/openapi.json").await;
    let repo = format!("/_api/v1/repos/{}", fixture.repo);

    let whoami = fixture.get("/_api/v1/whoami").await;
    same_fields(&spec, "Whoami", &whoami);
    same_fields(&spec, "Repo", &fixture.get(&repo).await);
    same_fields(&spec, "Rules", &fixture.get(&format!("{repo}/rules")).await);
    let bob = account(&fixture.ctx, "bob", None).await.uid;
    let (ctx, uid) = (&fixture.ctx, &fixture.repo);
    let given = repo::set_permission(ctx, uid, "bob", Some(Permission::Guest), Locale::En).await;
    assert_eq!(given.unwrap(), Cas::Ok);
    let members = fixture.get(&format!("{repo}/members")).await;
    same_fields(&spec, "RepoMemberPage", &members);
    same_fields(&spec, "RepoMember", &members["items"][0]);
    assert_eq!(members["items"][0]["user_uid"], bob.as_str());
    webhook_to(ctx, uid, "https://hooks.example.com/", &[WebhookEvent::Push]).await;
    let webhooks = fixture.get(&format!("{repo}/webhooks")).await;
    same_fields(&spec, "WebhookPage", &webhooks);
    same_fields(&spec, "Webhook", &webhooks["items"][0]);
    let settings = fixture.get(&format!("{repo}/tracker/settings")).await;
    same_fields(&spec, "TrackerSettings", &settings);
    let list = fixture.get("/_api/v1/repos").await;
    same_fields(&spec, "RepoPage", &list);
    same_fields(&spec, "Repo", &list["items"][0]);
    let tree = fixture.get(&format!("{repo}/tree")).await;
    same_fields(&spec, "Tree", &tree);
    same_fields(
        &spec,
        "Blob",
        &fixture.get(&format!("{repo}/blob?path=README.md")).await,
    );
    same_fields(&spec, "Commits", &fixture.get(&format!("{repo}/commits")).await);
    same_fields(&spec, "Diff", &fixture.get(&format!("{repo}/diff?base=main")).await);
    same_fields(&spec, "Search", &fixture.get(&format!("{repo}/search?q=fn")).await);
    same_fields(&spec, "MergeRequestPage", &fixture.get(&format!("{repo}/merges")).await);
    same_fields(&spec, "ReleasePage", &fixture.get(&format!("{repo}/releases")).await);
    same_fields(&spec, "AuditPage", &fixture.get("/_api/v1/tokens/self/audit").await);

    let users = fixture.get("/_api/v1/users?username=alice").await;
    same_fields(&spec, "UserPage", &users);
    same_fields(&spec, "User", &users["items"][0]);
    let tokens = fixture.get("/_api/v1/tokens").await;
    same_fields(&spec, "TokenPage", &tokens);
    same_fields(&spec, "Token", &tokens["items"][0]);
    let _ = domain::group::create(&fixture.ctx, "team", None, fixture.alice.clone(), None, Locale::DEFAULT)
        .await
        .unwrap()
        .unwrap();
    let groups = fixture.get("/_api/v1/groups").await;
    same_fields(&spec, "GroupPage", &groups);
    same_fields(&spec, "Group", &groups["items"][0]);

    let hits = fixture.get("/_api/v1/search?type=repos&q=proj").await;
    same_fields(&spec, "SearchHits", &hits);
    same_fields(&spec, "Repo", &hits["items"][0]);
    let backend = fixture.ctx.backend();
    let mr = MergeRequestMeta {
        number: 1,
        title: "proj fix".to_string(),
        ..MergeRequestMeta::default()
    };
    let _ = merge_requests::put_merge_request(backend.as_ref(), &fixture.ctx.cipher, &fixture.repo, &mr, None)
        .await
        .unwrap();
    let merges = fixture.get("/_api/v1/search?type=merges&q=proj").await;
    same_fields(&spec, "MergeRequestHit", &merges["items"][0]);
    same_fields(&spec, "SearchRepo", &merges["items"][0]["repo"]);
    let index = SearchIndex {
        last_indexed_sha: Some("a".repeat(40)),
        files: Vec::new(),
        commits: vec![IndexedCommit {
            sha: "b".repeat(40),
            subject: "proj start".to_string(),
        }],
    };
    let _ = search_index::put_search_index(backend.as_ref(), &fixture.ctx.cipher, &fixture.repo, &index, None)
        .await
        .unwrap();
    let commits = fixture.get("/_api/v1/search?type=commits&q=proj").await;
    same_fields(&spec, "CommitHit", &commits["items"][0]);
    same_fields(
        &spec,
        "Search",
        &fixture
            .get(&format!("/_api/v1/search?type=code&q=fn&repo={}", fixture.repo))
            .await,
    );

    let missing = fixture.call("GET", "/_api/v1/nope", Some(&fixture.bearer)).await;
    same_fields(&spec, "Error", &serde_json::from_str(&missing.body).unwrap());
}
