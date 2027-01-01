//! A module that gives up on a call to core, as its client's timeout makes it
//! do, once core has started on it: what it asked for is still finished.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request;
use gitquarry_core::domain::repo::set_permission;
use gitquarry_core::events::{MergeRequestAction, RepoEvent};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::merge_requests::MrStatus;
use gitquarry_i18n::Locale;
use gitquarry_test_support::in_process;
use gitquarry_test_support::leaving_client::HeldWrite;
use gitquarry_test_support::{Work, account, git, repo};
use gitquarry_wire::ipc::{AcceptedTokens, SignedRequestBuilderExt};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const TOKEN: &str = "loopback-test-token";

fn accepted() -> AcceptedTokens {
    AcceptedTokens::new(TOKEN.to_string(), None)
}

fn held_ctx(dir: &Path) -> (Arc<HeldWrite>, Arc<AppContext>) {
    let base = gitquarry_test_support::ctx(dir);
    let held = HeldWrite::over(Arc::clone(&base.backend));
    let ctx = AppContext {
        backend: held.clone(),
        ..base
    };
    (held, Arc::new(ctx))
}

/// Posts `body` to `url` and gives up while core writes a key ending in
/// `suffix`. Returns once core is done with it.
async fn give_up(ctx: &AppContext, held: &HeldWrite, url: &str, body: &Value, suffix: &'static str) {
    let address = url.split('/').nth(2).unwrap();
    while tokio::net::TcpStream::connect(address).await.is_err() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    held.arm(suffix);
    let call = tokio::spawn(reqwest::Client::new().post(url).signed(TOKEN).json(body).send());
    tokio::time::timeout(Duration::from_secs(60), held.reached())
        .await
        .expect("the call never got to the write");
    call.abort();
    // The time to notice the closed connection, which nothing here can see.
    tokio::time::sleep(Duration::from_millis(500)).await;
    held.let_go();
    ctx.shutdown.begin_drain();
    tokio::time::timeout(Duration::from_secs(60), ctx.shutdown.wait_idle())
        .await
        .expect("the drain never finished");
}

#[tokio::test]
async fn a_peer_s_merge_is_finished_after_federation_gave_up() {
    let dir = tempfile::tempdir().unwrap();
    let (held, ctx) = held_ctx(dir.path());
    let target = repo(&ctx, "acme/demo").await;
    let bob = account(&ctx, "bob", None).await.uid;
    let _ = set_permission(&ctx, &target.uid, "bob", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "first").await;
    git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("f.txt", "two\n")], "second").await;
    work.push(&target, "refs/heads/main").await;
    let new = merge_request::NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "",
        author: "alice",
    };
    merge_request::create(&ctx, &target, new, Locale::En).await.unwrap();
    let (events, raised) = mpsc::channel();
    let events = Mutex::new(events);
    ctx.events.register(Arc::new(move |event| {
        let _ = events.lock().unwrap().send(event);
    }));
    let served = Arc::clone(&ctx);
    let bind = in_process::serve(move |address| {
        let served = Arc::clone(&served);
        async move { gitquarry_core::internal_api::run_server(&address, served, accepted()).await }
    })
    .await;
    let url = format!("http://{bind}/_internal/merge-requests/merge");

    let merge = json!({ "repo": "acme/demo", "number": 1, "merged_by": "bob", "merged_by_uid": bob });
    // The stamp of the last push, the first write after the branch has moved.
    give_up(&ctx, &held, &url, &merge, "/config.json").await;

    let mr = merge_request::get(&ctx, &target, 1).await.unwrap().unwrap();
    assert_eq!(mr.status, MrStatus::Merged);
    let raised: Vec<_> = raised.try_iter().collect();
    assert!(
        raised.iter().any(|event| matches!(
            event,
            RepoEvent::MergeRequest {
                action: MergeRequestAction::Merged,
                ..
            }
        )),
        "no merge event: {raised:?}"
    );
}

#[tokio::test]
async fn a_package_removal_is_audited_after_artifacts_gave_up() {
    let dir = tempfile::tempdir().unwrap();
    let (held, ctx) = held_ctx(dir.path());
    let alice = account(&ctx, "alice", None).await;
    let served = Arc::clone(&ctx);
    let bind = in_process::serve(move |address| {
        let served = Arc::clone(&served);
        async move { gitquarry_core::artifacts_api::run_server(&address, served, accepted()).await }
    })
    .await;
    let url = format!("http://{bind}/_internal/artifacts/package-removal");

    let report = json!({
        "username": "alice",
        "owner": { "kind": "user", "uid": alice.uid },
        "removal": {
            "format": "npm",
            "name": "pad",
            "versions": ["1.0.0"],
            "package_removed": false,
            "freed_bytes": 9,
        },
        "complete": true,
    });
    give_up(&ctx, &held, &url, &report, ".json").await;

    let entries = audit::list_recent_for(&ctx.backend(), &ctx.cipher, "alice/npm/pad")
        .await
        .unwrap();
    assert_eq!(entries.len(), 1, "the removal has no audit entry");
}
