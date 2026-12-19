use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::merge_request::{NewMergeRequest, close, create, source_push_consumer};
use gitquarry_core::events::{self, MergeRequestAction, RefUpdate, RepoEvent};
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::ctx;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAIN: &str = "1111111111111111111111111111111111111111";
const OLD: &str = "2222222222222222222222222222222222222222";
const NEW: &str = "3333333333333333333333333333333333333333";

fn repo(ctx: &AppContext, uid: &str) -> ResolvedRepo {
    let uid = Uid::from(uid.to_string());
    ResolvedRepo {
        remote: ctx.remote_for_uid(&uid),
        uid,
    }
}

async fn put_branches(repo: &ResolvedRepo, branches: &[(&str, &str)]) {
    let mut manifest = Manifest::default();
    for (branch, sha) in branches {
        manifest.refs.insert(format!("refs/heads/{branch}"), sha.to_string());
    }
    repo.remote.put_manifest(&manifest, None).await.unwrap();
}

async fn open_mr(ctx: &AppContext, target: &ResolvedRepo, source: &ResolvedRepo, branch: &str) -> u64 {
    let new = NewMergeRequest {
        source_repo: &source.uid,
        source_branch: branch,
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(ctx, target, new, gitquarry_i18n::Locale::En)
        .await
        .unwrap()
        .number
}

/// Every merge request event from now on, with the push consumer under test
/// registered on the same bus.
fn record_merge_request_events(ctx: &Arc<AppContext>) -> Arc<Mutex<Vec<RepoEvent>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    ctx.events.register(Arc::new(move |event| {
        if matches!(event, RepoEvent::MergeRequest { .. }) {
            sink.lock().unwrap().push(event);
        }
    }));
    ctx.events.register(source_push_consumer(Arc::clone(ctx)));
    seen
}

fn push(ctx: &AppContext, repo: &ResolvedRepo, refs: &[(&str, Option<&str>)]) {
    let refs = refs
        .iter()
        .map(|(branch, new)| RefUpdate {
            refname: format!("refs/heads/{branch}"),
            old: Some(OLD.to_string()),
            new: new.map(str::to_string),
        })
        .collect();
    events::emit(
        ctx,
        RepoEvent::Push {
            repo_uid: repo.uid.clone(),
            refs,
            pusher: Some("bob".to_string()),
        },
    );
}

/// The events seen a moment after at least `count` arrived (so one too many
/// shows up too), or after two seconds.
async fn settle(seen: &Mutex<Vec<RepoEvent>>, count: usize) -> Vec<RepoEvent> {
    for _ in 0..100 {
        if seen.lock().unwrap().len() >= count {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    seen.lock().unwrap().clone()
}

#[tokio::test]
async fn a_push_to_an_open_merge_requests_source_raises_one_update_and_skips_closed_ones() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let target = repo(&ctx, "team/proj");
    put_branches(&target, &[("main", MAIN), ("feature", OLD), ("stale", OLD)]).await;
    let open = open_mr(&ctx, &target, &target, "feature").await;
    let closed = open_mr(&ctx, &target, &target, "stale").await;
    close(&ctx, &target, closed, None, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let seen = record_merge_request_events(&ctx);

    push(
        &ctx,
        &target,
        &[("feature", Some(NEW)), ("stale", Some(NEW)), ("main", None)],
    );

    let seen = settle(&seen, 1).await;
    let [
        RepoEvent::MergeRequest {
            repo_uid,
            number,
            action: MergeRequestAction::SourceMoved,
            actor: Some(actor),
            head_sha: Some(head),
            merge_commit_sha: None,
        },
    ] = seen.as_slice()
    else {
        panic!("{seen:?}");
    };
    assert_eq!(repo_uid, &target.uid);
    assert_eq!(*number, open);
    assert_eq!(actor, "bob");
    assert_eq!(head, NEW);
}

#[tokio::test]
async fn a_push_to_a_forks_branch_updates_the_merge_request_on_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let target = repo(&ctx, "team/proj");
    let fork = repo(&ctx, "bob/proj");
    put_branches(&target, &[("main", MAIN)]).await;
    put_branches(&fork, &[("main", MAIN), ("feature", OLD)]).await;
    let (mut config, etag) = fork.remote.get_repo_config().await.unwrap();
    config.forked_from = Some(target.uid.clone());
    settings::put_repo_config(
        ctx.backend().as_ref(),
        fork.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let number = open_mr(&ctx, &target, &fork, "feature").await;
    let seen = record_merge_request_events(&ctx);

    push(&ctx, &fork, &[("feature", Some(NEW))]);

    let seen = settle(&seen, 1).await;
    let [
        RepoEvent::MergeRequest {
            repo_uid,
            number: updated,
            action: MergeRequestAction::SourceMoved,
            head_sha: Some(head),
            ..
        },
    ] = seen.as_slice()
    else {
        panic!("{seen:?}");
    };
    assert_eq!(repo_uid, &target.uid);
    assert_eq!(*updated, number);
    assert_eq!(head, NEW);
}
