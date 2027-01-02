use crate::server::{REPO, Server};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::domain::webhook;
use gitquarry_core::webhooks::WebhookEvent;
use gitquarry_test_support::webhooks::{WEBHOOK_SECRET, webhook_to};

#[tokio::test(flavor = "multi_thread")]
async fn a_maintainer_lists_and_deletes_them() {
    let server = Server::start().await;
    let repo = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let url = "https://hooks.example.com/hidden-path";
    let hook = webhook_to(&server.ctx, &repo, url, &[WebhookEvent::Push]).await;
    let id = hook.id.to_string();
    let reads = server.reader_with(&[(Subject::Webhooks, Level::Read)]).await;
    let writes = server.reader_with(&[(Subject::Webhooks, Level::Write)]).await;

    for args in [
        &["webhook", "list", "-R", REPO][..],
        &["webhook", "list", "-R", REPO, "--json"],
    ] {
        let listed = server.gq_as(&reads, args).await;
        for shown in [&id[..], "hooks.example.com", "push"] {
            assert!(listed.ok().stdout.contains(shown), "{}", listed.stdout);
        }
        for hidden in ["hidden-path", WEBHOOK_SECRET] {
            assert!(!listed.stdout.contains(hidden), "{}", listed.stdout);
        }
    }

    let delete = ["webhook", "delete", "-R", REPO, &id];
    let refused = server.gq_as(&reads, &[&delete[..], &["--yes"]].concat()).await;
    refused.exits(3);
    assert!(refused.stderr.contains("`webhooks:write`"), "{}", refused.stderr);
    // Nobody to ask whether to.
    server.gq_as(&writes, &delete).await.exits(2);
    let dry = server.gq_as(&writes, &[&delete[..], &["--dry-run"]].concat()).await;
    let expected = format!("Dry run, nothing changed. Would delete webhook {id}, which went to hooks.example.com");
    assert!(dry.ok().stdout.starts_with(&expected), "{}", dry.stdout);
    assert_eq!(webhook::list(&server.ctx, &repo).await.unwrap().len(), 1);

    let gone = server
        .gq_as(&writes, &[&delete[..], &["--yes", "--json"]].concat())
        .await;
    assert_eq!(gone.ok().json()["id"], id);
    assert!(webhook::list(&server.ctx, &repo).await.unwrap().is_empty());
    server
        .gq_as(&writes, &[&delete[..], &["--yes"]].concat())
        .await
        .exits(4);
}
