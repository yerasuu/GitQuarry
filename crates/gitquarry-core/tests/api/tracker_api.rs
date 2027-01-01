//! Drives `tracker_api::run_server` over a real socket, token and wire
//! version included, the way `gitquarry-tracker`'s `CoreClient` calls it.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::{self, NewUser};
use gitquarry_core::auth::entities::User;
use gitquarry_core::domain::merge_request::{NewMergeRequest, create};
use gitquarry_core::storage;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_wire::ipc::{AcceptedTokens, INTERNAL_TOKEN_HEADER, SignedRequestBuilderExt};
use reqwest::StatusCode;
use s3db::Entity;
use std::sync::Arc;
use std::time::Duration;

const TOKEN: &str = "tracker-test-token";

struct Server {
    ctx: Arc<AppContext>,
    base: String,
    _bucket: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        let bucket = tempfile::tempdir().unwrap();
        let ctx = Arc::new(gitquarry_test_support::ctx(bucket.path()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_ctx = Arc::clone(&ctx);
        tokio::spawn(async move {
            gitquarry_core::tracker_api::serve(listener, server_ctx, AcceptedTokens::new(TOKEN.to_string(), None))
                .await
                .unwrap();
        });
        Server {
            ctx,
            base: format!("http://127.0.0.1:{port}/_internal"),
            _bucket: bucket,
        }
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> (StatusCode, serde_json::Value) {
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.base)).unwrap();
        url.query_pairs_mut().extend_pairs(query);
        let resp = reqwest::Client::new().get(url).signed(TOKEN).send().await.unwrap();
        let status = resp.status();
        (status, resp.json().await.unwrap())
    }

    async fn corrupt(&self, key: &str) {
        let _ = self
            .ctx
            .backend()
            .put_cas(key, b"not a sealed object".to_vec(), None)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn labels_of_an_existing_repo_are_listed() {
    let server = Server::start().await;
    let repo = gitquarry_test_support::repo(&server.ctx, "alice/proj").await;
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    config.full_name = "alice/proj".to_string();
    config.labels = vec![storage::entities::Label {
        name: "bug".to_string(),
        color: "#d73a4a".to_string(),
    }];
    let _ = storage::settings::put_repo_config(
        server.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();
    let (status, json) = server.get("/repos/labels", &[("uid", repo.uid.as_str())]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["labels"], serde_json::json!(["bug"]));
    assert_eq!(
        json["colors"],
        serde_json::json!([{ "name": "bug", "color": "#d73a4a" }])
    );
}

#[tokio::test]
async fn labels_of_a_missing_repo_are_a_404() {
    let server = Server::start().await;
    let (status, _) = server.get("/repos/labels", &[("uid", "nope")]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A config that no longer opens must not read as "no such repo": tracker
/// would then reject every label as unknown and hide the fault.
#[tokio::test]
async fn labels_of_a_repo_whose_config_does_not_decrypt_are_a_500() {
    let server = Server::start().await;
    server.corrupt(&RepoConfig::COLLECTION.key("broken-uid").unwrap()).await;
    let (status, _) = server.get("/repos/labels", &[("uid", "broken-uid")]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn user_exists_tells_a_real_user_from_a_missing_one() {
    let server = Server::start().await;
    gitquarry_test_support::account(&server.ctx, "alice", None).await;
    let (status, json) = server.get("/users/exists", &[("username", "alice")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["exists"], true);
    let (status, json) = server.get("/users/exists", &[("username", "bob")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["exists"], false);
}

/// Tracker stores who reads a confidential issue by uid, and tells by the date
/// whether the name was somebody else's when the issue was filed.
#[tokio::test]
async fn an_account_is_given_by_its_name_with_the_date_it_was_created() {
    let server = Server::start().await;
    let earliest = gitquarry_wire::time::now_stamp();
    let alice = NewUser {
        username: "alice",
        email: None,
        pubkey: None,
        password_plain: None,
        is_admin: false,
        repos_field: "",
        locale: Locale::En,
    };
    // The fixture's accounts are dated long ago.
    let _ = user::create(&server.ctx, alice, &mut Vec::new()).await.unwrap();
    let (stored, _etag) = access::get_user(server.ctx.backend().as_ref(), &server.ctx.cipher, "alice")
        .await
        .unwrap();
    let (status, json) = server.get("/users/account", &[("username", "alice")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["account"]["uid"], stored.unwrap().uid.as_str());
    let created_at = json["account"]["created_at"].as_str().unwrap();
    assert!(
        (earliest.as_str()..=&gitquarry_wire::time::now_stamp()).contains(&created_at),
        "{created_at}"
    );
    assert!(json["account"].get("vouched_since").is_none(), "{json}");

    // From before the date was recorded, with an operator's word instead.
    let backend = server.ctx.backend();
    let (stored, etag) = access::get_user(backend.as_ref(), &server.ctx.cipher, "alice")
        .await
        .unwrap();
    let vouched = User {
        created_at: None,
        vouched_since: Some("2025-03-01T10:00:00Z".to_string()),
        ..stored.unwrap()
    };
    let _ = access::put_user(backend.as_ref(), &server.ctx.cipher, &vouched, etag.as_deref())
        .await
        .unwrap();
    let (_, json) = server.get("/users/account", &[("username", "alice")]).await;
    assert_eq!(json["account"]["vouched_since"], "2025-03-01T10:00:00Z");
    assert!(json["account"].get("created_at").is_none(), "{json}");

    let (status, json) = server.get("/users/account", &[("username", "bob")]).await;
    assert_eq!((status, &json["account"]), (StatusCode::OK, &serde_json::Value::Null));
    let (status, _) = server.get("/users/account", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    server.corrupt(&User::COLLECTION.key("mallory").unwrap()).await;
    let (status, _) = server.get("/users/account", &[("username", "mallory")]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

/// An issue author who types a username into the assignee field must get the
/// same answer for an account that doesn't exist and one that exists but holds
/// nothing on the repo, or the field probes the user list.
#[tokio::test]
async fn with_a_repo_only_people_holding_a_grant_on_it_exist() {
    let server = Server::start().await;
    for name in ["alice", "bob", "carol"] {
        gitquarry_test_support::account(&server.ctx, name, None).await;
    }
    let repo = gitquarry_test_support::repo(&server.ctx, "alice/proj").await;
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    config.full_name = "alice/proj".to_string();
    let _ = storage::settings::put_repo_config(
        server.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();
    let _ = gitquarry_core::auth::domain::user::set_repo_perm(
        &server.ctx,
        "bob",
        "alice/proj",
        Some(gitquarry_core::auth::entities::Permission::Reporter),
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    for (name, holds) in [("alice", true), ("bob", true), ("carol", false), ("nobody", false)] {
        let (status, json) = server
            .get("/users/exists", &[("username", name), ("uid", repo.uid.as_str())])
            .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(json, serde_json::json!({ "exists": holds }), "{name}");
    }
    let (_, json) = server
        .get("/users/exists", &[("username", "bob"), ("uid", "no-such-repo")])
        .await;
    assert_eq!(json, serde_json::json!({ "exists": false }));
}

/// Who can read a repo and with what, for each tier, and one answer for all who
/// can't, whether or not they have an account.
#[tokio::test]
async fn a_reader_of_a_repo_is_told_with_what_they_see_there() {
    use gitquarry_core::auth::entities::Permission;
    use gitquarry_core::storage::entities::Visibility;

    let server = Server::start().await;
    let accounts = [
        ("dev", Some(Permission::Developer)),
        ("reporter", Some(Permission::Reporter)),
        ("guest", Some(Permission::Guest)),
        ("stranger", None),
    ];
    let mut uids = std::collections::HashMap::new();
    for (name, _) in accounts {
        let user = gitquarry_test_support::account(&server.ctx, name, None).await;
        uids.insert(name, user.uid);
    }
    gitquarry_test_support::user(&server.ctx, "root", true).await;
    let repo = gitquarry_core::domain::repo::create(&server.ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    for (name, permission) in accounts {
        if permission.is_some() {
            let _ = gitquarry_core::auth::domain::user::set_repo_perm(
                &server.ctx,
                name,
                "team/proj",
                permission,
                gitquarry_i18n::Locale::En,
            )
            .await
            .unwrap();
        }
    }
    let reader = async |name: &str| {
        let query = [("username", name), ("uid", repo.uid.as_str())];
        let (status, json) = server.get("/repos/reader", &query).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        json["reader"].clone()
    };
    for visibility in [Visibility::Public, Visibility::Unlisted, Visibility::Limited] {
        set_visibility(&server.ctx, &repo, visibility).await;
        for (name, permission) in accounts {
            let mut viewer = serde_json::json!({ "uid": uids[name] });
            if name == "dev" {
                viewer["sees_confidential"] = true.into();
            }
            let expected = serde_json::json!({ "viewer": viewer, "holds_role": permission.is_some() });
            assert_eq!(reader(name).await, expected, "{name} {visibility:?}");
        }
    }

    set_visibility(&server.ctx, &repo, Visibility::Private).await;
    for name in ["guest", "stranger", "nobody", "", "..", "a/b"] {
        assert_eq!(reader(name).await, serde_json::Value::Null, "{name:?}");
    }
    assert_eq!(reader("reporter").await["viewer"]["uid"], uids["reporter"].as_str());
    // An administrator opens any repo, and has no say in this one for it.
    let root = reader("root").await;
    assert_eq!(root["holds_role"], false);
    assert!(root["viewer"].get("sees_confidential").is_none(), "{root}");
}

async fn set_visibility(
    ctx: &AppContext,
    repo: &gitquarry_core::app::ResolvedRepo,
    visibility: storage::entities::Visibility,
) {
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    config.visibility = visibility;
    let stored = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
    assert_eq!(stored.unwrap(), storage::Cas::Ok);
}

#[tokio::test]
async fn user_exists_for_a_user_that_does_not_decrypt_is_a_500() {
    let server = Server::start().await;
    server.corrupt(&User::COLLECTION.key("mallory").unwrap()).await;
    let (status, _) = server.get("/users/exists", &[("username", "mallory")]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn a_request_without_the_token_is_a_401_and_a_wrong_wire_version_a_409() {
    let server = Server::start().await;
    let url = format!("{}/users/exists?username=alice", server.base);
    let client = reqwest::Client::new();
    let unsigned = client.get(&url).send().await.unwrap();
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
    let wrong_token = client.get(&url).signed("not-the-token").send().await.unwrap();
    assert_eq!(wrong_token.status(), StatusCode::UNAUTHORIZED);
    // A starting module asks for a path core doesn't route.
    for url in [url, format!("{}/health", server.base)] {
        let old_wire = client
            .get(&url)
            .header(INTERNAL_TOKEN_HEADER, TOKEN)
            .header(gitquarry_wire::WIRE_VERSION_HEADER, "0")
            .send()
            .await
            .unwrap();
        assert_eq!(old_wire.status(), StatusCode::CONFLICT, "{url}");
    }
}

#[tokio::test]
async fn labels_and_users_need_their_query_parameter() {
    let server = Server::start().await;
    let (status, _) = server.get("/repos/labels", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = server.get("/users/exists", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

async fn seed_merge_request(server: &Server) -> Uid {
    let uid = Uid::from("team/proj".to_string());
    gitquarry_test_support::repo_config(server.ctx.backend().as_ref(), &server.ctx.cipher, &uid, "team/proj").await;
    let target = gitquarry_core::app::ResolvedRepo {
        uid: uid.clone(),
        remote: server.ctx.remote_for_uid(&uid),
    };
    propose(server, &target).await;
    uid
}

/// Gives the empty `target` two branches and merge request #1 between them.
async fn propose(server: &Server, target: &gitquarry_core::app::ResolvedRepo) {
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/main".to_string(), "a".repeat(40));
    manifest.refs.insert("refs/heads/feature".to_string(), "b".repeat(40));
    let _ = target.remote.put_manifest(&manifest, None).await.unwrap();
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Fixes #3",
        description: "d",
        author: "alice",
    };
    create(&server.ctx, target, new, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_merge_request_is_found_by_uid_and_number_whatever_its_visibility() {
    let server = Server::start().await;
    let uid = seed_merge_request(&server).await;
    let (status, json) = server
        .get("/tracker/merge-request", &[("uid", uid.as_str()), ("number", "1")])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["number"], 1);
    assert_eq!(json["title"], "Fixes #3");
}

#[tokio::test]
async fn a_missing_merge_request_is_a_404() {
    let server = Server::start().await;
    let uid = seed_merge_request(&server).await;
    let (status, _) = server
        .get("/tracker/merge-request", &[("uid", uid.as_str()), ("number", "9")])
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_merge_request_lookup_needs_uid_and_a_numeric_number() {
    let server = Server::start().await;
    let (status, _) = server.get("/tracker/merge-request", &[("number", "1")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for number in ["", "abc", "-1"] {
        let (status, _) = server
            .get("/tracker/merge-request", &[("uid", "team/proj"), ("number", number)])
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "number {number:?}");
    }
}

#[tokio::test]
async fn a_tracker_event_is_accepted_and_garbage_is_a_400() {
    let server = Server::start().await;
    let url = format!("{}/tracker/event", server.base);
    let client = reqwest::Client::new();
    let event = serde_json::json!({ "repo_uid": "0123456789abcdef0123456789abcdef", "kind": { "IssueOpened": { "number": 4 } } });
    let ok = client.post(&url).signed(TOKEN).json(&event).send().await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let bad = client.post(&url).signed(TOKEN).body("not json").send().await.unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_tracker_event_reaches_the_bus_with_its_action() {
    use gitquarry_core::events::{IssueAction, RepoEvent};
    let server = Server::start().await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    server.ctx.events.register(Arc::new(move |event| {
        if let RepoEvent::Issue { number, action, .. } = event {
            sink.lock().unwrap().push((number, action));
        }
    }));
    let url = format!("{}/tracker/event", server.base);
    let client = reqwest::Client::new();
    for (kind, number) in [("IssueOpened", 1), ("IssueClosed", 2), ("IssueReopened", 3)] {
        let event = serde_json::json!({ "repo_uid": "0123456789abcdef0123456789abcdef", "kind": { kind: { "number": number } } });
        let ok = client.post(&url).signed(TOKEN).json(&event).send().await.unwrap();
        assert_eq!(ok.status(), StatusCode::OK, "{kind}");
    }
    let seen = seen.lock().unwrap();
    assert!(matches!(
        seen.as_slice(),
        [
            (1, IssueAction::Opened),
            (2, IssueAction::Closed),
            (3, IssueAction::Reopened)
        ]
    ));
}

/// Tracker sends an event once, so one a stopping server doesn't wait for is
/// a webhook that never fires.
#[tokio::test]
async fn a_drain_waits_for_an_event_still_arriving() {
    use tokio::io::AsyncWriteExt;

    let server = Server::start().await;
    let (seen, mut events) = tokio::sync::mpsc::unbounded_channel();
    server.ctx.events.register(Arc::new(move |event| {
        let _ = seen.send(event);
    }));
    let body = r#"{"repo_uid":"0123456789abcdef0123456789abcdef","kind":{"IssueOpened":{"number":4}}}"#;
    let (start, rest) = body.split_at(20);
    let address = server.base.trim_start_matches("http://").trim_end_matches("/_internal");
    let head = format!(
        "POST /_internal/tracker/event HTTP/1.1\r\nhost: {address}\r\n{INTERNAL_TOKEN_HEADER}: {TOKEN}\r\n\
         {}: {}\r\ncontent-length: {}\r\n\r\n{start}",
        gitquarry_wire::WIRE_VERSION_HEADER,
        gitquarry_wire::WIRE_PROTOCOL_VERSION,
        body.len()
    );
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client.write_all(head.as_bytes()).await.unwrap();
    let arrived = async {
        while server.ctx.shutdown.in_flight().tasks == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .expect("the request isn't counted as in flight");

    server.ctx.shutdown.begin_drain();
    client.write_all(rest.as_bytes()).await.unwrap();
    server.ctx.shutdown.wait_idle().await;
    assert!(events.try_recv().is_ok(), "the drain ended before the event");
}

#[tokio::test]
async fn workflow_states_of_a_repo_that_never_edited_them_are_the_default_pair() {
    let server = Server::start().await;
    let repo = gitquarry_test_support::repo(&server.ctx, "alice/proj").await;
    let (config, etag) = repo.remote.get_repo_config().await.unwrap();
    let _ = storage::settings::put_repo_config(
        server.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();
    let (status, json) = server
        .get("/repos/workflow-states", &[("uid", repo.uid.as_str())])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json["states"],
        serde_json::json!([
            {"id": "open", "name": "Open", "terminal": false},
            {"id": "closed", "name": "Closed", "terminal": true},
        ])
    );
}

#[tokio::test]
async fn workflow_states_answer_the_saved_list_in_order() {
    let server = Server::start().await;
    let repo = gitquarry_test_support::repo(&server.ctx, "alice/proj").await;
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    config.workflow_states = vec![
        storage::entities::WorkflowState {
            id: "todo".to_string(),
            name: "To do".to_string(),
            terminal: false,
        },
        storage::entities::WorkflowState {
            id: "done".to_string(),
            name: "Done".to_string(),
            terminal: true,
        },
    ];
    let _ = storage::settings::put_repo_config(
        server.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();
    let (status, json) = server
        .get("/repos/workflow-states", &[("uid", repo.uid.as_str())])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["states"][0]["id"], "todo");
    assert_eq!(json["states"][1]["id"], "done");
    assert_eq!(json["states"][1]["terminal"], true);
}

#[tokio::test]
async fn workflow_states_of_a_missing_repo_are_a_404() {
    let server = Server::start().await;
    let (status, _) = server.get("/repos/workflow-states", &[("uid", "nope")]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn issue_fields_of_a_repo_that_never_edited_them_are_the_defaults() {
    let server = Server::start().await;
    let repo = gitquarry_test_support::repo(&server.ctx, "alice/proj").await;
    let (config, etag) = repo.remote.get_repo_config().await.unwrap();
    let _ = storage::settings::put_repo_config(
        server.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();
    let (status, json) = server.get("/repos/issue-fields", &[("uid", repo.uid.as_str())]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json["priorities"][0],
        serde_json::json!({"id": "urgent", "name": "Urgent"})
    );
    assert_eq!(json["priorities"].as_array().unwrap().len(), 4);
    assert_eq!(
        json["kinds"][2],
        serde_json::json!({"id": "task", "name": "Task", "level": 3})
    );
}

#[tokio::test]
async fn issue_fields_answer_the_saved_lists_in_order() {
    let server = Server::start().await;
    let repo = gitquarry_test_support::repo(&server.ctx, "alice/proj").await;
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    let choice = |id: &str, name: &str| storage::entities::IssueChoice {
        id: id.to_string(),
        name: name.to_string(),
        level: None,
    };
    config.issue_priorities = vec![choice("p0", "P0"), choice("p1", "P1")];
    config.issue_kinds = vec![choice("chore", "Chore")];
    let _ = storage::settings::put_repo_config(
        server.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();
    let (status, json) = server.get("/repos/issue-fields", &[("uid", repo.uid.as_str())]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["priorities"][0]["id"], "p0");
    assert_eq!(json["priorities"][1]["id"], "p1");
    assert_eq!(json["kinds"], serde_json::json!([{"id": "chore", "name": "Chore"}]));
}

#[tokio::test]
async fn issue_fields_of_a_missing_repo_are_a_404() {
    let server = Server::start().await;
    let (status, _) = server.get("/repos/issue-fields", &[("uid", "nope")]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_deleted_repo_answers_like_a_missing_one() {
    let server = Server::start().await;
    let repo = gitquarry_test_support::repo(&server.ctx, "alice/proj").await;
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    config.deleted_at = Some(1);
    let _ = storage::settings::put_repo_config(
        server.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();
    for path in ["/repos/labels", "/repos/workflow-states", "/repos/issue-fields"] {
        let deleted = server.get(path, &[("uid", repo.uid.as_str())]).await;
        assert_eq!(deleted, server.get(path, &[("uid", "nope")]).await, "{path}");
        assert_eq!(deleted.0, StatusCode::NOT_FOUND, "{path}");
    }
}

/// Its grants and merge requests stay in the bucket for a restore.
#[tokio::test]
async fn a_deleted_repo_keeps_its_people_and_merge_requests_to_itself() {
    let server = Server::start().await;
    gitquarry_test_support::account(&server.ctx, "alice", None).await;
    let target = gitquarry_test_support::repo(&server.ctx, "team/proj").await;
    let uid = target.uid.clone();
    propose(&server, &target).await;
    let _ = gitquarry_core::auth::domain::user::set_repo_perm(
        &server.ctx,
        "alice",
        "team/proj",
        Some(gitquarry_core::auth::entities::Permission::Reporter),
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let routes = [
        ("/users/exists", ("username", "alice")),
        ("/repos/reader", ("username", "alice")),
        ("/tracker/merge-request", ("number", "1")),
    ];
    let mut live = Vec::new();
    for (path, param) in routes {
        let of_live = server.get(path, &[param, ("uid", uid.as_str())]).await;
        let of_missing = server.get(path, &[param, ("uid", "nope")]).await;
        assert_ne!(of_live, of_missing, "{path}");
        live.push(of_live);
    }

    gitquarry_core::domain::repo::delete(&server.ctx, &target, "team/proj")
        .await
        .unwrap();
    for (path, param) in routes {
        let of_deleted = server.get(path, &[param, ("uid", uid.as_str())]).await;
        let of_missing = server.get(path, &[param, ("uid", "nope")]).await;
        assert_eq!(of_deleted, of_missing, "{path}");
    }

    gitquarry_core::domain::repo::restore(&server.ctx, &target)
        .await
        .unwrap();
    for ((path, param), before) in routes.into_iter().zip(live) {
        assert_eq!(
            server.get(path, &[param, ("uid", uid.as_str())]).await,
            before,
            "{path}"
        );
    }
}
