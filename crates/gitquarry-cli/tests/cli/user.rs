use crate::server::Server;
use gitquarry_core::auth::entities::ApiScope;

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_creates_edits_and_deletes_a_user() {
    let server = Server::start().await;
    let admin = server
        .account_token("alice", &[ApiScope::AccountWrite, ApiScope::AdminWrite])
        .await;

    let dry = server
        .gq_as(
            &admin,
            &[
                "user",
                "create",
                "carol",
                "--email",
                "carol@example.com",
                "--dry-run",
                "--json",
            ],
        )
        .await;
    assert_eq!(dry.ok().json()["account"]["email"], "carol@example.com");
    server.gq_as(&admin, &["user", "view", "carol"]).await.exits(4);

    let created = server
        .gq_as(
            &admin,
            &["user", "create", "carol", "--email", "carol@example.com", "--json"],
        )
        .await;
    let uid = created.ok().json()["uid"].as_str().unwrap().to_string();
    server.gq_as(&admin, &["user", "create", "carol"]).await.exits(5);

    let listed = server.gq_as(&admin, &["user", "list", "--json"]).await;
    let listed = listed.ok().json();
    let names: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["username"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alice", "carol"]);

    let edited = server
        .gq_as(
            &admin,
            &[
                "user",
                "edit",
                "carol",
                "--admin",
                "true",
                "--storage-quota",
                "1000",
                "--json",
            ],
        )
        .await;
    let account = &edited.ok().json()["account"];
    assert_eq!(account["is_admin"], true);
    assert_eq!(account["storage_quota_bytes"], 1000);
    let cleared = server
        .gq_as(&admin, &["user", "edit", "carol", "--storage-quota", "none", "--json"])
        .await;
    assert_eq!(
        cleared.ok().json()["account"]["storage_quota_bytes"],
        serde_json::Value::Null
    );
    server.gq_as(&admin, &["user", "edit", "carol"]).await.exits(2);
    server
        .gq_as(&admin, &["user", "edit", "--admin", "false"])
        .await
        .exits(3);

    let human = server.gq_as(&admin, &["user", "view", "carol"]).await;
    assert!(human.ok().stdout.contains(&uid), "{}", human.stdout);
    assert!(human.stdout.contains("carol@example.com"), "{}", human.stdout);

    server.gq_as(&admin, &["user", "delete", "carol"]).await.exits(2);
    server
        .gq_as(&admin, &["user", "delete", "carol", "--dry-run"])
        .await
        .ok();
    gitquarry_test_support::avatar(&server.ctx, "carol").await;
    server.gq_as(&admin, &["user", "delete", "carol", "--yes"]).await.ok();
    let avatars = gitquarry_test_support::avatar_owners(server.ctx.backend().as_ref()).await;
    assert!(avatars.is_empty(), "{avatars:?}");
    server.gq_as(&admin, &["user", "view", "carol"]).await.exits(4);
    server
        .gq_as(&admin, &["user", "delete", "alice", "--yes"])
        .await
        .exits(3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_sets_their_own_preferences_and_sees_only_usernames_of_others() {
    let server = Server::start().await;
    gitquarry_test_support::user(&server.ctx, "bob", false).await;
    let bob = server
        .account_token("bob", &[ApiScope::AccountRead, ApiScope::AccountWrite])
        .await;

    let own = server
        .gq_as(
            &bob,
            &["user", "edit", "--theme", "dark", "--text-size", "lg", "--json"],
        )
        .await;
    let preferences = &own.ok().json()["account"]["preferences"];
    assert_eq!(preferences["theme"], "dark");
    assert_eq!(preferences["text_size"], "lg");
    let reset = server
        .gq_as(&bob, &["user", "edit", "--theme", "default", "--json"])
        .await;
    assert_eq!(
        reset.ok().json()["account"]["preferences"]["theme"],
        serde_json::Value::Null
    );

    let alice = server.gq_as(&bob, &["user", "view", "alice", "--json"]).await;
    assert_eq!(alice.ok().json()["account"], serde_json::Value::Null);
    let found = server
        .gq_as(&bob, &["user", "list", "--username", "alice", "--json"])
        .await;
    assert_eq!(found.ok().json()["items"][0]["username"], "alice");
    server.gq_as(&bob, &["user", "list"]).await.exits(3);
    server.gq_as(&bob, &["user", "create", "eve"]).await.exits(3);
    server
        .gq_as(&bob, &["user", "edit", "alice", "--theme", "dark"])
        .await
        .exits(3);
    server.gq_as(&bob, &["user", "view", "nobody"]).await.exits(4);
}
