use crate::server::{REPO, Server};
use gitquarry_core::storage::entities::Visibility;

#[tokio::test(flavor = "multi_thread")]
async fn add_a_repo_the_token_created() {
    let server = Server::start().await;
    let created = server.gq(&["repo", "create", "tools", "--json"]).await;
    let uid = created.ok().json()["uid"].as_str().unwrap().to_string();
    let human = server.gq(&["repo", "create", "other"]).await;
    assert!(human.ok().stderr.contains("gq token add-repo "), "{}", human.stderr);

    let by_name = server.gq(&["token", "add-repo", "alice/tools", "--json"]).await;
    by_name.exits(4);
    assert!(
        by_name.json()["error"]["hint"].as_str().unwrap().contains("uid"),
        "{}",
        by_name.stdout
    );

    let dry = server
        .gq(&[
            "token",
            "add-repo",
            &uid,
            "--ceiling",
            "developer",
            "--dry-run",
            "--json",
        ])
        .await;
    dry.ok();
    assert_eq!(dry.json()["repos"][0]["added"], true);
    assert_eq!(dry.json()["repos"][0]["ceiling"], "developer");
    server.gq(&["repo", "view", "alice/tools"]).await.exits(4);

    let added = server.gq(&["token", "add-repo", &uid, "--json"]).await;
    added.ok();
    let body = added.json();
    assert_eq!(body["repos"][0]["repo"], "alice/tools");
    assert_eq!(body["repos"][0]["repo_uid"], uid.as_str());
    assert_eq!(body["repos"][0]["ceiling"], "owner");
    assert_eq!(body["repos"][0]["added"], true);
    assert_eq!(body["named"], 2);
    server.gq(&["repo", "view", "alice/tools"]).await.ok();

    let human = server.gq(&["token", "add-repo", "alice/tools"]).await;
    human.ok();
    assert_eq!(server.gq(&["token", "add-repo", &uid]).await.ok().stdout, human.stdout);
    assert!(human.stdout.contains("already named"), "{}", human.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn adding_a_named_repo_again_changes_nothing() {
    let server = Server::start().await;
    let again = server
        .gq(&["token", "add-repo", REPO, "--ceiling", "reporter", "--json"])
        .await;
    again.ok();
    assert_eq!(again.json()["repos"][0]["added"], false);
    assert_eq!(again.json()["repos"][0]["ceiling"], "owner");
    assert_eq!(again.json()["named"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repo_the_token_did_not_create_is_not_found() {
    let server = Server::start().await;
    let other = gitquarry_core::domain::repo::create(&server.ctx, "alice/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;

    let foreign = server.gq(&["token", "add-repo", other.as_str(), "--json"]).await;
    foreign.exits(4);
    assert_eq!(foreign.json()["error"]["status"], 404);
    let missing_uid = gitquarry_core::storage::uid::Uid::new();
    for missing in [missing_uid.as_str(), "not-a-uid"] {
        let run = server.gq(&["token", "add-repo", missing, "--json"]).await;
        run.exits(4);
        assert_eq!(run.json()["error"], foreign.json()["error"]);
    }
    let by_name = server.gq(&["token", "add-repo", "alice/other", "--json"]).await;
    by_name.exits(4);
    let by_name_missing = server.gq(&["token", "add-repo", "alice/nothing", "--json"]).await;
    by_name_missing.exits(4);
    assert_eq!(
        by_name.json()["error"]["message"],
        by_name_missing.json()["error"]["message"]
            .as_str()
            .unwrap()
            .replace("nothing", "other")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn more_than_the_per_request_cap_is_refused() {
    let server = Server::start().await;
    let names: Vec<String> = (0..33)
        .map(|_| gitquarry_core::storage::uid::Uid::new().to_string())
        .collect();
    let mut args = vec!["token", "add-repo", "--json"];
    args.extend(names.iter().map(String::as_str));
    let run = server.gq(&args).await;
    run.exits(1);
    assert_eq!(run.json()["error"]["code"], "invalid_parameter");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_audit_lists_what_the_token_did() {
    let server = Server::start().await;
    let created = server.gq(&["repo", "create", "tools", "--json"]).await;
    let uid = created.ok().json()["uid"].as_str().unwrap().to_string();
    server.gq(&["token", "add-repo", &uid, "--json"]).await.ok();

    let all = server.gq(&["token", "audit", "--limit", "1", "--all", "--json"]).await;
    all.ok();
    let body = all.json();
    let actions: Vec<_> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| (event["action"].as_str().unwrap(), event["repo"].as_str().unwrap()))
        .collect();
    assert_eq!(
        actions,
        [("pat.add_repo", "alice/tools"), ("repo.create", "alice/tools")]
    );
    assert_eq!(body["next_cursor"], serde_json::Value::Null);

    let filtered = server
        .gq(&[
            "token",
            "audit",
            "--action",
            "repo.create",
            "--since",
            "2000-01-01T00:00:00Z",
            "--json",
        ])
        .await;
    filtered.ok();
    assert_eq!(filtered.json()["items"].as_array().unwrap().len(), 1);

    let human = server.gq(&["token", "audit"]).await;
    human.ok();
    assert!(human.stdout.contains("ACTION"), "{}", human.stdout);
    assert!(human.stdout.contains("pat.add_repo"), "{}", human.stdout);

    server
        .gq(&["token", "audit", "--since", "yesterday", "--json"])
        .await
        .exits(1);
}

/// The stored expiry of the token `uid`.
async fn expires_at(server: &Server, uid: &str) -> Option<String> {
    gitquarry_core::auth::access::get_pat(server.ctx.backend().as_ref(), &server.ctx.cipher, uid)
        .await
        .unwrap()
        .unwrap()
        .expires_at
}

#[tokio::test(flavor = "multi_thread")]
async fn renew_sets_the_expiry_and_a_dry_run_leaves_it() {
    let server = Server::start().await;

    let dry = server
        .gq(&["token", "renew", "--days", "7", "--dry-run", "--json"])
        .await;
    dry.ok();
    let uid = dry.json()["token_uid"].as_str().unwrap().to_string();
    let created = expires_at(&server, &uid).await;
    assert_eq!(dry.json()["previous_expires_at"].as_str(), created.as_deref());
    assert_ne!(dry.json()["expires_at"].as_str(), created.as_deref());

    let renewed = server.gq(&["token", "renew", "--days", "7", "--json"]).await;
    renewed.ok();
    let stored = expires_at(&server, &uid).await;
    assert_eq!(renewed.json()["expires_at"].as_str(), stored.as_deref());
    assert!(stored < created, "7 days is sooner than the default 90");

    let human = server.gq(&["token", "renew"]).await;
    human.ok();
    assert!(
        human.stdout.contains(&format!("Token {uid} expires at ")),
        "{}",
        human.stdout
    );
    server.gq(&["repo", "view", REPO]).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn renew_past_the_longest_lifetime_is_refused() {
    let server = Server::start().await;
    let ceiling = gitquarry_core::auth::domain::pat::MAX_LIFETIME_DAYS + 1;
    let run = server
        .gq(&["token", "renew", "--days", &ceiling.to_string(), "--json"])
        .await;
    run.exits(1);
    assert_eq!(run.json()["error"]["code"], "invalid_parameter");
}

#[tokio::test(flavor = "multi_thread")]
async fn revoke_asks_first_and_then_the_token_stops_working() {
    let server = Server::start().await;

    let unconfirmed = server.gq(&["token", "revoke"]).await;
    unconfirmed.exits(2);
    assert!(unconfirmed.stderr.contains("--yes"), "{}", unconfirmed.stderr);
    let dry = server.gq(&["token", "revoke", "--dry-run", "--json"]).await;
    dry.ok();
    assert_eq!(dry.json()["label"], "cli");
    server.gq(&["repo", "view", REPO]).await.ok();

    let revoked = server.gq(&["token", "revoke", "--yes"]).await;
    revoked.ok();
    assert!(revoked.stdout.contains("Revoked token"), "{}", revoked.stdout);
    let after = server.gq(&["repo", "view", REPO, "--json"]).await;
    after.exits(3);
    assert_eq!(after.json()["error"]["code"], "invalid_token");
    server.gq(&["token", "revoke", "--yes"]).await.exits(3);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_view_and_revoke_tokens_by_uid() {
    let server = Server::start().await;
    let reader = server
        .account_token("alice", &[gitquarry_core::auth::entities::ApiScope::AccountWrite])
        .await;

    let listed = server.gq_as(&reader, &["token", "list", "--json"]).await;
    let items = listed.ok().json()["items"].as_array().unwrap().clone();
    assert_eq!(items.len(), 2);
    let other = items.iter().find(|t| t["current"] == false).unwrap();
    let uid = other["uid"].as_str().unwrap();
    let human = server.gq_as(&reader, &["token", "list"]).await;
    assert!(human.ok().stdout.contains("(this token)"), "{}", human.stdout);

    let viewed = server.gq_as(&reader, &["token", "view", uid, "--json"]).await;
    assert_eq!(viewed.ok().json()["kind"], "api");
    let by_user = server
        .gq_as(&reader, &["token", "list", "--user", "alice", "--json"])
        .await;
    assert_eq!(by_user.ok().json()["items"].as_array().unwrap().len(), 2);

    server.gq_as(&reader, &["token", "revoke", uid, "--dry-run"]).await.ok();
    let revoked = server.gq_as(&reader, &["token", "revoke", uid, "--yes"]).await;
    assert!(revoked.ok().stdout.contains(uid), "{}", revoked.stdout);
    server.gq(&["repo", "view", REPO]).await.exits(3);
    server.gq_as(&reader, &["token", "view", uid]).await.exits(4);
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_narrows_a_token_and_never_widens_it() {
    use gitquarry_core::auth::entities::ApiScope;
    let server = Server::start().await;
    let holds = [ApiScope::AccountWrite, ApiScope::RepoAdmin];
    let writer = server.token_with(&[REPO], &holds, &[]).await;
    let listed = server.gq_as(&writer, &["token", "list", "--json"]).await;
    let items = listed.ok().json()["items"].as_array().unwrap().clone();
    let other = items.iter().find(|t| t["current"] == false).unwrap();
    let uid = other["uid"].as_str().unwrap();
    let manager = server.account_token("alice", &[ApiScope::AccountWrite]).await;
    let uncovered = server
        .gq_as(&manager, &["token", "edit", uid, "--expires-days", "3", "--json"])
        .await;
    uncovered.exits(3);
    let error = uncovered.json()["error"].to_string();
    assert!(error.contains("not even to take from it"), "{error}");
    let repo = other["repos"][0]["repo_uid"].as_str().unwrap();
    let edit = async |rest: &[&str]| {
        let mut args = vec!["token", "edit", uid, "--json"];
        args.extend_from_slice(rest);
        server.gq_as(&writer, &args).await
    };

    let dry = edit(&["--label", "ci", "--dry-run"]).await;
    assert_eq!(dry.ok().json()["label"], "ci");
    let path = format!("{repo}:docs");
    let edited = edit(&["--label", "ci", "--scope", "repo:read", "--path", &path]).await;
    let body = edited.ok().json();
    assert_eq!(body["label"], "ci");
    let held = serde_json::json!({"contents": "read", "merge_requests": "read", "releases": "read"});
    assert_eq!(body["permissions"], held);
    let warned = server
        .gq_as(&writer, &["token", "edit", uid, "--scope", "repo:read"])
        .await;
    assert!(warned.ok().stderr.contains("`permissions`"), "{}", warned.stderr);
    let edited = edit(&["--permission", "contents:read"]).await;
    let held = serde_json::json!({"contents": "read"});
    assert_eq!(edited.ok().json()["permissions"], held);
    let viewed = server.gq_as(&writer, &["token", "view", uid]).await;
    assert!(
        viewed.ok().stdout.contains("May:        contents:read\n"),
        "{}",
        viewed.stdout
    );
    assert_eq!(body["repos"][0]["ceiling"], other["repos"][0]["ceiling"]);
    assert_eq!(body["repos"][0]["paths"], serde_json::json!(["docs"]));

    // A repo given again without paths keeps those it had.
    let tier = format!("{repo}:reporter");
    let edited = edit(&["--repo", &tier]).await;
    assert_eq!(edited.ok().json()["repos"][0]["paths"], serde_json::json!(["docs"]));

    edit(&["--permission", "contents"]).await.exits(2);
    edit(&["--permission", "contents:read", "--permission", "contents:write"])
        .await
        .exits(2);
    edit(&["--permission", "contents:read", "--scope", "repo:read"])
        .await
        .exits(2);
    let wider = edit(&["--permission", "packages:read", "--packages-in", "own"]).await;
    wider.exits(3);
    let hint = wider.json()["error"]["hint"].as_str().unwrap().to_string();
    assert!(hint.contains("/_account/pat"), "{hint}");
    // `packages_in` goes with the older names too: refused by the server, not by gq.
    let older = edit(&["--scope", "packages:read", "--packages-in", "own"]).await;
    older.exits(3);
    edit(&[]).await.exits(2);
    let human = server.gq_as(&writer, &["token", "edit", uid, "--label", "x"]).await;
    assert!(human.ok().stdout.starts_with("Edited token "), "{}", human.stdout);
}

/// The uid of the token `secret`.
async fn uid_of(server: &Server, secret: &str) -> String {
    let status = server.gq_as(secret, &["auth", "status", "--json"]).await;
    status.ok().json()["whoami"]["token"]["uid"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_widens_up_to_the_caller_and_shows_where_a_token_reaches() {
    use gitquarry_core::auth::domain::pat::{self, Edit, Widening};
    use gitquarry_core::auth::entities::{ApiScope, Permission};
    use std::collections::BTreeMap;
    let server = Server::start().await;
    gitquarry_core::domain::repo::create(&server.ctx, "alice/two", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let writer = server
        .token_with(
            &[REPO, "alice/two"],
            &[ApiScope::AccountWrite, ApiScope::RepoAdmin],
            &[],
        )
        .await;
    let status = server.gq_as(&writer, &["auth", "status", "--json"]).await;
    let whoami = status.ok().json()["whoami"].clone();
    let alice = whoami["user"]["uid"].as_str().unwrap().to_string();
    let writer_uid = whoami["token"]["uid"].as_str().unwrap().to_string();
    let owner = gitquarry_core::storage::uid::Uid::from(alice.clone());
    let place = Edit {
        namespaces: Some(BTreeMap::from([(owner.clone(), Permission::Owner)])),
        ..Edit::default()
    };
    pat::edit(&server.ctx, &owner, &writer_uid, &place, Widening::Confirmed)
        .await
        .unwrap();

    let target = server.token_with(&[REPO], &[ApiScope::RepoRead], &[]).await;
    let uid = uid_of(&server, &target).await;
    let edit = async |rest: &[&str]| {
        let mut args = vec!["token", "edit", uid.as_str(), "--json"];
        args.extend_from_slice(rest);
        server.gq_as(&writer, &args).await
    };

    // The other was made to outlast the caller, which it may not once given more.
    edit(&["--add-repo", "alice/two"]).await.exits(3);
    let added = edit(&["--add-repo", "alice/two", "--expires-days", "20"]).await;
    let repos = added.ok().json()["repos"].clone();
    let mut tiers: Vec<_> = repos
        .as_array()
        .unwrap()
        .iter()
        .map(|repo| repo["ceiling"].as_str().unwrap())
        .collect();
    tiers.sort_unstable();
    assert_eq!(tiers, ["owner", "reporter"]);

    let removed = edit(&["--remove-permission", "releases:read"]).await;
    let held = serde_json::json!({"contents": "read", "merge_requests": "read"});
    assert_eq!(removed.ok().json()["permissions"], held);
    edit(&["--remove-permission", "releases:read"]).await.exits(2);
    edit(&["--remove-permission", "contents:write"]).await.exits(2);

    let namespace = format!("{alice}:reporter");
    let placed = edit(&["--namespace", &namespace]).await;
    let namespaces = serde_json::json!([{"uid": alice, "ceiling": "reporter"}]);
    assert_eq!(placed.ok().json()["namespaces"], namespaces);
    let listed = server.gq_as(&writer, &["token", "list"]).await;
    let line = format!("namespaces {alice}:reporter");
    assert!(listed.ok().stdout.contains(&line), "{}", listed.stdout);
    let viewed = server.gq_as(&writer, &["token", "view", &uid]).await;
    let line = format!("Namespaces: {alice}:reporter\n");
    assert!(viewed.ok().stdout.contains(&line), "{}", viewed.stdout);
    let status = server.gq_as(&target, &["auth", "status"]).await;
    assert!(
        status.ok().stdout.contains("Namespaces:\n  alice  reporter"),
        "{}",
        status.stdout
    );
    let cleared = edit(&["--no-namespaces"]).await;
    assert_eq!(cleared.ok().json()["namespaces"], serde_json::json!([]));

    let forks = edit(&[
        "--permission",
        "contents:read",
        "--permission",
        "fork:write",
        "--adds-created",
        "true",
    ])
    .await;
    assert_eq!(forks.ok().json()["adds_created"], true);
    let viewed = server.gq_as(&writer, &["token", "view", &uid]).await;
    assert!(viewed.ok().stdout.contains("Adds made:  true"), "{}", viewed.stdout);
    let forks = edit(&["--adds-created", "false"]).await;
    assert_eq!(forks.ok().json()["adds_created"], false);

    // What the caller lacks is refused, with where to go for it.
    let wider = edit(&["--permission", "packages:read", "--packages-in", "own"]).await;
    wider.exits(3);
    let hint = wider.json()["error"]["hint"].as_str().unwrap().to_string();
    assert!(hint.contains("/_account/pat"), "{hint}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_takes_from_itself_without_a_uid_and_never_gives_itself_more() {
    let server = Server::start().await;
    let before = server.gq(&["auth", "status", "--json"]).await;
    assert_eq!(before.ok().json()["whoami"]["token"]["permissions"]["merge"], "write");

    let narrowed = server
        .gq(&["token", "edit", "--remove-permission", "merge:write", "--json"])
        .await;
    assert_eq!(narrowed.ok().json()["permissions"]["merge"], serde_json::Value::Null);
    assert_eq!(narrowed.json()["current"], true);

    let wider = server
        .gq(&["token", "edit", "--permission", "merge:write", "--json"])
        .await;
    wider.exits(3);
    server.gq(&["token", "edit"]).await.exits(2);
}
