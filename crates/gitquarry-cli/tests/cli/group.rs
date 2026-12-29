use crate::server::Server;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::ApiScope;

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_runs_a_group_and_its_members() {
    let server = Server::start().await;
    gitquarry_test_support::user(&server.ctx, "bob", false).await;
    let admin = server
        .account_token("alice", &[ApiScope::AccountWrite, ApiScope::AdminWrite])
        .await;
    let bob = server.groups_token("bob").await;

    server.gq_as(&bob, &["group", "create", "team"]).await.exits(3);
    let team = server
        .gq_as(
            &admin,
            &["group", "create", "team", "--description", "The team", "--json"],
        )
        .await;
    assert_eq!(team.ok().json()["role"], "owner");
    server.gq_as(&bob, &["group", "view", "team"]).await.exits(4);

    let add_bob = ["group", "member", "add", "team", "bob", "--role", "developer", "--json"];
    let refused = server.gq_as(&admin, &add_bob).await;
    refused.exits(3);
    assert!(refused.stdout.contains("/_groups"), "{}", refused.stdout);
    let (team, etag) = access::get_group(server.ctx.backend().as_ref(), &server.ctx.cipher, "team")
        .await
        .unwrap();
    let mut team = team.unwrap();
    group::set_member(&server.ctx, &mut team, "bob", "owner", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let _ = access::put_group(
        server.ctx.backend().as_ref(),
        &server.ctx.cipher,
        &team,
        etag.as_deref(),
    )
    .await
    .unwrap();

    let only_reads = server.account_token("bob", &[ApiScope::AccountWrite]).await;
    server.gq_as(&only_reads, &["group", "view", "team"]).await.ok();
    let refused = server
        .gq_as(
            &only_reads,
            &["group", "member", "edit", "team", "bob", "--role", "developer"],
        )
        .await;
    refused.exits(3);
    assert!(refused.stderr.contains("`groups:write`"), "{}", refused.stderr);

    let sub = server
        .gq_as(&bob, &["group", "create", "infra", "--parent", "team", "--json"])
        .await;
    assert_eq!(sub.ok().json()["name"], "team/infra");
    let listed = server.gq_as(&bob, &["group", "list", "--json"]).await;
    let listed = listed.ok().json();
    let names: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["team", "team/infra"]);

    server
        .gq_as(&bob, &["group", "edit", "team", "--description", "Ours", "--json"])
        .await
        .ok();
    server
        .gq_as(&bob, &["group", "edit", "team", "--storage-quota", "10"])
        .await
        .exits(3);
    gitquarry_test_support::user(&server.ctx, "carol", false).await;
    let member = async |args: &[&str]| server.gq_as(&bob, &[&["group", "member"], args].concat()).await;
    let added = member(&["add", "team", "carol", "--role", "guest", "--json"]).await;
    assert_eq!(added.ok().json()["members"].as_array().unwrap().len(), 3);
    member(&["edit", "team", "carol", "--role", "developer"]).await.ok();
    member(&["edit", "team", "carol", "--role", "owner"]).await.exits(2);
    member(&["remove", "team", "carol", "--yes"]).await.ok();
    member(&["remove", "team", "alice", "--yes"]).await.exits(3);
    member(&["edit", "team", "alice", "--role", "developer"]).await.exits(3);

    let human = server.gq_as(&bob, &["group", "view", "team"]).await;
    assert!(human.ok().stdout.contains("Ours"), "{}", human.stdout);
    assert!(human.stdout.contains("bob"), "{}", human.stdout);

    server
        .gq_as(&bob, &["group", "delete", "team/infra", "--yes"])
        .await
        .exits(3);
    server
        .gq_as(&admin, &["group", "delete", "team", "--yes"])
        .await
        .exits(5);
    server
        .gq_as(&admin, &["group", "delete", "team/infra", "--yes"])
        .await
        .ok();
    server.gq_as(&admin, &["group", "delete", "team", "--yes"]).await.ok();
    server.gq_as(&admin, &["group", "view", "team"]).await.exits(4);
}
