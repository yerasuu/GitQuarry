use crate::server::{REPO, Server};

async fn head(server: &Server, refname: &str) -> Option<String> {
    let repo = server.ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let (manifest, _) = repo.remote.get_manifest().await.unwrap();
    manifest.refs.get(refname).cloned()
}

#[tokio::test(flavor = "multi_thread")]
async fn branches_and_tags_are_created_and_deleted() {
    let server = Server::start().await;
    let token = server.refs_token().await;
    let main = head(&server, "refs/heads/main").await.unwrap();
    for (command, name, refname) in [
        ("branch", "fix/login", "refs/heads/fix/login"),
        ("tag", "v2/rc1", "refs/tags/v2/rc1"),
    ] {
        let create = [command, "create", "-R", REPO, name, "--target", "main"];
        let dry = server.gq_as(&token, &[&create[..], &["--dry-run"]].concat()).await;
        assert_eq!(
            dry.ok().stdout.trim_end(),
            format!("Dry run, nothing changed. Would create {command} {name} at {main}")
        );
        assert_eq!(head(&server, refname).await, None);

        let made = server.gq_as(&token, &[&create[..], &["--json"]].concat()).await;
        assert_eq!(made.ok().json()["ref"], refname);
        assert_eq!(head(&server, refname).await.as_ref(), Some(&main));
        server.gq_as(&token, &create).await.exits(5);

        let delete = [command, "delete", "-R", REPO, name];
        server.gq_as(&token, &delete).await.exits(2);
        let elsewhere = "1".repeat(40);
        let moved = [&delete[..], &["--sha", &elsewhere, "--yes", "--json"]].concat();
        let moved = server.gq_as(&token, &moved).await;
        assert_eq!(moved.exits(5).json()["error"]["code"], "stale_head");
        assert_eq!(head(&server, refname).await.as_ref(), Some(&main));

        let gone = server
            .gq_as(&token, &[&delete[..], &["--sha", &main, "--yes"]].concat())
            .await;
        assert_eq!(
            gone.ok().stdout.trim_end(),
            format!("Deleted {command} {name}, which was at {main}")
        );
        assert_eq!(head(&server, refname).await, None);
        server.gq_as(&token, &[&delete[..], &["--yes"]].concat()).await.exits(4);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_without_refs_write_is_told_what_it_lacks() {
    let server = Server::start().await;
    let refused = server
        .gq(&["branch", "create", "-R", REPO, "topic", "--target", "main", "--json"])
        .await;
    refused.exits(3);
    let error = &refused.json()["error"];
    assert!(error["message"].as_str().unwrap().contains("refs:write"), "{error}");
}
