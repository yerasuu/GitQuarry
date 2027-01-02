use crate::server::{REPO, Server};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::domain::repo;
use gitquarry_i18n::Locale;

async fn given(server: &Server, name: &str) -> Option<Permission> {
    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let (user, _) = access::get_user(server.ctx.backend().as_ref(), &server.ctx.cipher, name)
        .await
        .unwrap();
    user.unwrap().repos.get(&uid).copied()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_maintainer_runs_who_was_given_access() {
    let server = Server::start().await;
    for name in ["bob", "mel"] {
        gitquarry_test_support::user(&server.ctx, name, false).await;
    }
    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let _ = repo::set_permission(&server.ctx, &uid, "mel", Some(Permission::Maintainer), Locale::En)
        .await
        .unwrap();
    let held = [(Subject::Members, Level::Write), (Subject::Profile, Level::Read)];
    let token = server.reader_with(&held).await;
    let member = async |args: &[&str]| {
        let args = [&["repo", "member", args[0], "-R", REPO], &args[1..]].concat();
        server.gq_as(&token, &args).await
    };

    let dry = member(&["add", "bob", "--role", "guest", "--dry-run"]).await;
    assert_eq!(
        dry.ok().stdout.trim(),
        "Dry run, nothing changed. Would make bob guest",
        "{}",
        dry.stdout
    );
    assert_eq!(given(&server, "bob").await, None);
    let added = member(&["add", "bob", "--role", "guest", "--json"]).await;
    assert_eq!(added.ok().json()["role"], "guest");
    let edited = member(&["edit", "bob", "--role", "developer"]).await;
    assert!(
        edited.ok().stdout.starts_with("Made bob developer"),
        "{}",
        edited.stdout
    );
    assert_eq!(given(&server, "bob").await, Some(Permission::Developer));

    let listed = member(&["list", "--limit", "1", "--json"]).await;
    let listed = listed.ok().json();
    assert_eq!(listed["items"][0]["username"], "bob");
    assert!(listed["next_cursor"].is_string(), "{listed}");
    let listed = member(&["list", "--all"]).await;
    for shown in ["bob", "developer", "mel", "maintainer"] {
        assert!(listed.ok().stdout.contains(shown), "{}", listed.stdout);
    }

    member(&["edit", "bob", "--role", "maintainer"]).await.exits(2);
    for args in [
        &["edit", "mel", "--role", "guest"][..],
        &["add", "mel", "--role", "guest"],
        &["remove", "mel", "--yes"],
    ] {
        member(args).await.exits(3);
    }
    assert_eq!(given(&server, "mel").await, Some(Permission::Maintainer));
    member(&["add", "nobody", "--role", "guest"]).await.exits(4);

    // Nobody to ask whether to.
    member(&["remove", "bob"]).await.exits(2);
    assert_eq!(given(&server, "bob").await, Some(Permission::Developer));
    let gone = member(&["remove", "bob", "--yes"]).await;
    assert!(
        gone.ok().stdout.starts_with("Removed bob, who was developer"),
        "{}",
        gone.stdout
    );
    assert_eq!(given(&server, "bob").await, None);
    member(&["remove", "bob", "--yes"]).await.exits(4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_without_the_permission_is_told_which() {
    let server = Server::start().await;
    let reads = server.reader_with(&[(Subject::Members, Level::Read), (Subject::Profile, Level::Read)]);
    let (reads, none) = (reads.await, server.reader_with(&[]).await);
    server.gq_as(&reads, &["repo", "member", "list", "-R", REPO]).await.ok();
    let add = ["repo", "member", "add", "-R", REPO, "alice", "--role", "guest"];
    let refused = server.gq_as(&reads, &add).await;
    refused.exits(3);
    assert!(refused.stderr.contains("`members:write`"), "{}", refused.stderr);
    let refused = server.gq_as(&none, &["repo", "member", "list", "-R", REPO]).await;
    refused.exits(3);
    assert!(refused.stderr.contains("`members:read`"), "{}", refused.stderr);
}
