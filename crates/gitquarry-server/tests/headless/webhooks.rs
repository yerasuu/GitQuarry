//! `gitquarry webhook`: a repo's webhooks without its settings tab.

use crate::instance::Instance;
use gitquarry_core::app::AppContext;
use gitquarry_core::events::{RefUpdate, RepoEvent};
use gitquarry_core::storage::audit;
use gitquarry_core::webhooks::SystemResolver;
use gitquarry_core::webhooks::delivery::{Clock, Engine};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Two addresses a delivery may go to; the second one is nobody's.
const DESTINATIONS: &str = "[webhooks]\nallow_http = true\nallow_cidrs = [\"127.0.0.1/32\", \"198.51.100.7/32\"]\n";

struct Now;

impl Clock for Now {
    fn now_ms(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
    }
}

async fn with_repo(dir: &std::path::Path) -> Instance {
    let instance = Instance::new(dir, DESTINATIONS);
    instance.ok(&["init"], "");
    gitquarry_test_support::repo(&instance.ctx().await, "alice/proj").await;
    instance
}

/// The columns of each webhook `list` shows.
fn listed(instance: &Instance) -> Vec<Vec<String>> {
    let text = instance.ok(&["webhook", "list", "alice/proj"], "");
    text.lines()
        .skip(1)
        .map(|line| line.split('\t').map(str::to_string).collect())
        .collect()
}

#[tokio::test]
async fn a_webhook_is_added_edited_and_removed_without_showing_its_url_or_secret() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_repo(dir.path()).await;
    let url_file = dir.path().join("url");
    std::fs::write(&url_file, "https://198.51.100.7/services/PATH-TOKEN\n").unwrap();
    let url_file = url_file.to_string_lossy();

    let add = ["webhook", "add", "alice/proj", "--events"];
    let args = |rest: &[&'static str]| [add.as_slice(), rest].concat();
    let error = instance.refused(&args(&["push,deploy", "--url", "https://198.51.100.7/"]), "");
    assert!(error.contains("'deploy' is no webhook event"), "{error}");
    let error = instance.refused(&args(&["push", "--url", "https://10.0.0.1/"]), "");
    assert!(error.contains("10.0.0.1"), "{error}");
    let error = instance.refused(&args(&["push"]), "");
    assert!(error.contains("--url or --url-file is required"), "{error}");
    assert!(listed(&instance).is_empty());

    let added = instance.run(
        &[add.as_slice(), &["push,issue", "--show", "--url-file", &url_file]].concat(),
        "",
    );
    assert!(added.status.success());
    let secret = String::from_utf8(added.stdout).unwrap();
    assert_eq!(secret.lines().count(), 1);
    let said = String::from_utf8(added.stderr).unwrap();
    assert!(!said.contains("PATH-TOKEN") && !said.contains(secret.trim()), "{said}");

    let hooks = listed(&instance);
    let id = hooks[0][0].clone();
    assert_eq!(hooks, [[id.as_str(), "198.51.100.7", "active", "push,issue"]]);
    let error = instance.refused(&["webhook", "edit", "alice/proj", &id], "");
    assert!(error.contains("nothing to change"), "{error}");
    let edit = ["webhook", "edit", "alice/proj", &id];
    instance.ok(&[edit.as_slice(), &["--active", "off"]].concat(), "");
    instance.ok(&[edit.as_slice(), &["--events", "merge_request"]].concat(), "");
    assert_eq!(
        listed(&instance),
        [[id.as_str(), "198.51.100.7", "off", "merge_request"]]
    );

    let own = dir.path().join("secret");
    std::fs::write(&own, "a-secret-of-the-operators-own-0123\n").unwrap();
    let rotate = ["webhook", "rotate-secret", "alice/proj", &id];
    assert_ne!(instance.ok(&[rotate.as_slice(), &["--show"]].concat(), ""), secret);
    let own = own.to_string_lossy();
    assert_eq!(
        instance.ok(&[rotate.as_slice(), &["--secret-file", &own]].concat(), ""),
        ""
    );

    instance.ok(&["webhook", "remove", "alice/proj", &id], "");
    assert!(listed(&instance).is_empty());
    let error = instance.refused(&["webhook", "remove", "alice/proj", &id], "");
    assert!(!error.is_empty());

    let ctx = instance.ctx().await;
    let mut entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    entries.reverse();
    let hook_entries: Vec<_> = entries
        .into_iter()
        .filter(|entry| entry.action.starts_with("webhook."))
        .collect();
    let actions: Vec<_> = hook_entries.iter().map(|entry| entry.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "webhook.create",
            "webhook.update",
            "webhook.update",
            "webhook.rotate_secret",
            "webhook.rotate_secret",
            "webhook.delete"
        ]
    );
    let detail = format!("id={id} host=198.51.100.7");
    assert!(hook_entries.iter().all(|entry| entry.target == "alice/proj"
        && entry.actor == "operator"
        && entry.detail.as_deref() == Some(&detail)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_is_listed_and_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_repo(dir.path()).await;
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let receiver = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
        let again = headers.contains_key("x-gitquarry-redelivery");
        sent.send(again).unwrap();
        async {}
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });
    instance.ok(
        &[
            "webhook",
            "add",
            "alice/proj",
            "--events",
            "push",
            "--url",
            &url,
            "--show",
        ],
        "",
    );
    let id = listed(&instance)[0][0].clone();

    let ctx = Arc::new(AppContext {
        webhooks: toml::from_str("allow_http = true\nallow_cidrs = [\"127.0.0.1/32\"]").unwrap(),
        ..instance.ctx().await
    });
    let repo_uid = ctx.resolve_repo("alice/proj").await.unwrap().unwrap().uid;
    let engine = Engine::new(ctx, Arc::new(SystemResolver), Arc::new(Now));
    let push = RepoEvent::Push {
        repo_uid,
        refs: vec![RefUpdate {
            refname: "refs/heads/main".to_string(),
            old: None,
            new: Some("1111111111111111111111111111111111111111".to_string()),
        }],
        pusher: None,
    };
    assert_eq!(engine.enqueue(&push).await.unwrap(), 1);
    engine.poll().await.unwrap();
    assert!(!received.recv().await.unwrap());

    let deliveries = instance.ok(&["webhook", "deliveries", "alice/proj", &id], "");
    let row: Vec<_> = deliveries.lines().nth(1).unwrap().split('\t').collect();
    assert_eq!(row[2..], ["push", "succeeded", "1", "200", "-"], "{deliveries}");
    let again = ["webhook", "redeliver", "alice/proj", &id, row[0]];
    instance.ok(&again, "");
    instance.refused(&again, "");
    engine.recover().await.unwrap();
    engine.poll().await.unwrap();
    assert!(received.recv().await.unwrap());
}
