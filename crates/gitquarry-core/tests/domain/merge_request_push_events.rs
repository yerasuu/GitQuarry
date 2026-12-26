use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::merge_request::{
    MergeOutcome, NewMergeRequest, close, create, merge, source_push_consumer,
};
use gitquarry_core::events::{self, MergeRequestAction, RefUpdate, RepoEvent};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::merge_requests::MergeStrategy;
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Work, ctx, git};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAIN: &str = "1111111111111111111111111111111111111111";
const OLD: &str = "2222222222222222222222222222222222222222";
const NEW: &str = "3333333333333333333333333333333333333333";

async fn repo(ctx: &AppContext, name: &str) -> ResolvedRepo {
    let uid = Uid::from(name.to_string());
    gitquarry_test_support::repo_config(ctx.backend().as_ref(), &ctx.cipher, &uid, name).await;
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
    let _ = repo.remote.put_manifest(&manifest, None).await.unwrap();
}

async fn open_mr(ctx: &AppContext, target: &ResolvedRepo, source: &ResolvedRepo, branch: &str) -> u64 {
    open_mr_into(ctx, target, source, branch, "main").await
}

async fn open_mr_into(ctx: &AppContext, target: &ResolvedRepo, source: &ResolvedRepo, branch: &str, into: &str) -> u64 {
    let new = NewMergeRequest {
        source_repo: &source.uid,
        source_branch: branch,
        target_branch: into,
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
    let target = repo(&ctx, "team/proj").await;
    put_branches(&target, &[("main", MAIN), ("feature", OLD), ("stale", OLD)]).await;
    let open = open_mr(&ctx, &target, &target, "feature").await;
    let closed = open_mr(&ctx, &target, &target, "stale").await;
    let _ = close(&ctx, &target, closed, None, gitquarry_i18n::Locale::En)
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
    let target = repo(&ctx, "team/proj").await;
    let fork = repo(&ctx, "bob/proj").await;
    put_branches(&target, &[("main", MAIN)]).await;
    put_branches(&fork, &[("main", MAIN), ("feature", OLD)]).await;
    let (mut config, etag) = fork.remote.get_repo_config().await.unwrap();
    config.forked_from = Some(target.uid.clone());
    let _ = settings::put_repo_config(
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

/// Merging `topic` into `feature` moves `feature` with no client push: the
/// merge raises the push itself, so the open merge request from `feature`
/// gets its `SourceMoved` and the closed one doesn't.
#[tokio::test]
async fn merging_into_a_branch_updates_the_open_merge_requests_from_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let target = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("a.txt", "a\n")], "base").await;
    git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
    let feature = work.commit(&[("b.txt", "b\n")], "feature").await;
    git(work.path(), &["checkout", "-q", "-b", "topic"]).await;
    let topic = work.commit(&[("c.txt", "c\n")], "topic").await;
    work.push(&target, "refs/heads/main").await;
    let closed = open_mr(&ctx, &target, &target, "feature").await;
    let _ = close(&ctx, &target, closed, None, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let stacked = open_mr(&ctx, &target, &target, "feature").await;
    let base = open_mr_into(&ctx, &target, &target, "topic", "feature").await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    ctx.events
        .register(Arc::new(move |event| sink.lock().unwrap().push(event)));
    ctx.events.register(source_push_consumer(Arc::clone(&ctx)));

    let merged_as = match merge(
        &ctx,
        &target,
        base,
        "carol",
        MergeStrategy::FastForward,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Merged(sha) => sha,
        MergeOutcome::Conflict(paths) => panic!("a fast-forward can't conflict: {paths:?}"),
    };
    assert_eq!(merged_as, topic);

    let seen = settle(&seen, 3).await;
    let [
        RepoEvent::Push {
            repo_uid: pushed,
            refs,
            pusher: Some(pusher),
        },
        RepoEvent::MergeRequest {
            number: merged,
            action: MergeRequestAction::Merged,
            ..
        },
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
    assert_eq!(pushed, &target.uid);
    let [RefUpdate { refname, old, new }] = refs.as_slice() else {
        panic!("{refs:?}");
    };
    assert_eq!(refname, "refs/heads/feature");
    assert_eq!(old.as_deref(), Some(feature.as_str()));
    assert_eq!(new.as_deref(), Some(topic.as_str()));
    assert_eq!(pusher, "carol");
    assert_eq!(*merged, base);
    assert_eq!(repo_uid, &target.uid);
    assert_eq!(*number, stacked);
    assert_eq!(actor, "carol");
    assert_eq!(head, &topic);
}

/// The rest of the repo's merge requests lost their events to one damaged
/// record: no webhook, no pipeline (#932).
#[tokio::test]
async fn a_damaged_merge_request_costs_only_its_own_event() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let target = repo(&ctx, "team/proj").await;
    put_branches(&target, &[("main", MAIN), ("next", MAIN), ("feature", OLD)]).await;
    let open = open_mr(&ctx, &target, &target, "feature").await;
    let damaged = open_mr_into(&ctx, &target, &target, "feature", "next").await;
    let merges = gitquarry_core::storage::merge_requests::merges_collection(&target.uid);
    let (backend, name) = (ctx.backend(), damaged.to_string());
    let (_, etag) = merges
        .get::<serde_json::Value>(backend.as_ref(), &ctx.cipher, &name)
        .await
        .unwrap();
    let record = serde_json::json!({ "number": damaged, "status": "Archived" });
    let _ = merges
        .put(backend.as_ref(), &ctx.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();
    let seen = record_merge_request_events(&ctx);

    push(&ctx, &target, &[("feature", Some(NEW))]);

    let seen = settle(&seen, 1).await;
    let [
        RepoEvent::MergeRequest {
            number,
            action: MergeRequestAction::SourceMoved,
            ..
        },
    ] = seen.as_slice()
    else {
        panic!("{seen:?}");
    };
    assert_eq!(*number, open);
}
