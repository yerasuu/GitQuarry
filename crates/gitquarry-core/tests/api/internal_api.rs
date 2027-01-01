use gitquarry_core::internal_api::*;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::storage;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::{Backend, Cas};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

async fn body_status(resp: Response) -> (StatusCode, serde_json::Value) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// The uid of the account `username`, or one of nobody.
async fn uid_of(ctx: &gitquarry_core::app::AppContext, username: &str) -> storage::uid::Uid {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    user.map_or_else(storage::uid::Uid::new, |user| user.uid)
}

#[tokio::test]
async fn authorize_reflects_a_real_owner_grant() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
    gitquarry_test_support::repo(&ctx, "alice/proj").await;

    let body = serde_json::to_vec(&serde_json::json!({
        "username": "alice", "user_uid": alice, "repo": "alice/proj", "require": "developer"
    }))
    .unwrap();
    let resp = handler_authorize(State(Arc::clone(&ctx)), Bytes::from(body)).await;
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["ok"], true);
}

#[tokio::test]
async fn authorize_rejects_a_stranger() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let mallory = gitquarry_test_support::account(&ctx, "mallory", None).await.uid;
    gitquarry_test_support::repo(&ctx, "alice/proj").await;

    let body = serde_json::to_vec(&serde_json::json!({
        "username": "mallory", "user_uid": mallory, "repo": "alice/proj", "require": "reporter"
    }))
    .unwrap();
    let resp = handler_authorize(State(Arc::clone(&ctx)), Bytes::from(body)).await;
    let (_status, json) = body_status(resp).await;
    assert_eq!(json["ok"], false);
}

#[tokio::test]
async fn authorize_and_summarize_returns_a_private_repos_summary_only_to_someone_entitled() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
    let mallory = gitquarry_test_support::account(&ctx, "mallory", None).await.uid;
    let resolved = gitquarry_test_support::repo(&ctx, "alice/proj").await;
    let (mut config, etag) = resolved.remote.get_repo_config().await.unwrap();
    config.full_name = "alice/proj".to_string();
    config.visibility = Visibility::Private;
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    let body = serde_json::to_vec(&serde_json::json!({
        "username": "alice", "user_uid": alice, "uid": resolved.uid.as_str(), "require": "reporter"
    }))
    .unwrap();
    let resp = handler_authorize_and_summarize(State(Arc::clone(&ctx)), Bytes::from(body)).await;
    let (_status, json) = body_status(resp).await;
    assert_eq!(json["ok"], true);
    assert_eq!(json["repo"]["name"], "alice/proj");

    let body = serde_json::to_vec(&serde_json::json!({
        "username": "mallory", "user_uid": mallory, "uid": resolved.uid.as_str(), "require": "reporter"
    }))
    .unwrap();
    let resp = handler_authorize_and_summarize(State(Arc::clone(&ctx)), Bytes::from(body)).await;
    let (_status, json) = body_status(resp).await;
    assert_eq!(json["ok"], false);
    assert!(json.get("repo").is_none());
}

#[tokio::test]
async fn uid_for_name_finds_a_private_repo_by_exact_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let resolved = gitquarry_test_support::repo(&ctx, "alice/secret").await;
    let (mut config, etag) = resolved.remote.get_repo_config().await.unwrap();
    config.full_name = "alice/secret".to_string();
    config.visibility = Visibility::Private;
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    let resp = handler_uid_for_name(
        State(Arc::clone(&ctx)),
        Query(HashMap::from([("name".to_string(), "alice/secret".to_string())])),
    )
    .await;
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["uid"], resolved.uid.as_str());
}

#[tokio::test]
async fn uid_for_name_404s_for_a_nonexistent_repo() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let resp = handler_uid_for_name(
        State(ctx),
        Query(HashMap::from([("name".to_string(), "nobody/nothing".to_string())])),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn public_repos_lists_only_visible_public_repos() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let resolved = ctx.create_repo("acme/demo").await.unwrap().unwrap();
    let config = storage::entities::RepoConfig {
        uid: resolved.uid.clone(),
        full_name: "acme/demo".to_string(),
        visibility: Visibility::Public,
        ..Default::default()
    };
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        None,
        &ctx.cipher,
    )
    .await
    .unwrap();
    storage::settings::set_visible_index(ctx.backend().as_ref(), &ctx.cipher, &resolved.uid, true).await;

    let resp = handler_public_repos(State(Arc::clone(&ctx))).await;
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json.as_array().unwrap().len(), 1);
    assert_eq!(json[0]["name"], "acme/demo");
}

/// A peer drops what a listing leaves out, so one that couldn't be read whole
/// is an error rather than a shorter list.
#[tokio::test]
async fn public_repos_fails_when_a_listed_repo_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let backend = ctx.backend();
    let resolved = ctx.create_repo("acme/demo").await.unwrap().unwrap();
    let config = storage::entities::RepoConfig {
        uid: resolved.uid.clone(),
        full_name: "acme/demo".to_string(),
        visibility: Visibility::Public,
        ..Default::default()
    };
    let _ = storage::settings::put_repo_config(backend.as_ref(), resolved.uid.as_str(), &config, None, &ctx.cipher)
        .await
        .unwrap();
    storage::settings::set_visible_index(backend.as_ref(), &ctx.cipher, &resolved.uid, true).await;
    let key = s3db::list_all_keys(backend.as_ref(), "")
        .await
        .unwrap()
        .into_iter()
        .find(|k| k.contains(resolved.uid.as_str()) && k.ends_with("config.json"))
        .expect("the repo's config object");
    let (_, etag) = backend.get(&key).await.unwrap();
    let _ = backend
        .put_cas(&key, b"not a sealed record".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let resp = handler_public_repos(State(ctx)).await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

/// The real backend, except that reading a repo's config takes a while, less
/// for each one than for the one before, and counts how many are under way.
#[derive(Debug)]
struct SlowConfigs {
    inner: Arc<dyn Backend>,
    started: AtomicU64,
    under_way: AtomicUsize,
    most: AtomicUsize,
    /// Every key read, once for each time.
    read: Mutex<Vec<String>>,
}

impl SlowConfigs {
    fn over(inner: Arc<dyn Backend>) -> Arc<Self> {
        Arc::new(SlowConfigs {
            inner,
            started: AtomicU64::new(0),
            under_way: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            read: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl Backend for SlowConfigs {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.read.lock().unwrap().push(key.to_string());
        if !key.ends_with("/config.json") {
            return self.inner.get(key).await;
        }
        let earlier = self.started.fetch_add(1, Ordering::SeqCst);
        let now = self.under_way.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100_u64.saturating_sub(earlier * 2))).await;
        let read = self.inner.get(key).await;
        self.under_way.fetch_sub(1, Ordering::SeqCst);
        read
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// One after another, a few hundred repos on a slow bucket outlast the time
/// federation gives the call. The order is still the index's, whichever read
/// ends first.
#[tokio::test]
async fn public_repos_are_read_a_bounded_number_at_a_time_and_listed_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = gitquarry_test_support::ctx(dir.path());
    let mut names = HashMap::new();
    for n in 0..40 {
        let name = format!("acme/demo{n}");
        let uid = gitquarry_test_support::repo(&ctx, &name).await.uid;
        storage::settings::set_visible_index(ctx.backend().as_ref(), &ctx.cipher, &uid, true).await;
        names.insert(uid, name);
    }
    let indexed = storage::settings::list_visible_repo_uids(ctx.backend().as_ref())
        .await
        .unwrap();
    let slow = SlowConfigs::over(ctx.backend());
    ctx.backend = Arc::clone(&slow) as Arc<dyn Backend>;

    let (status, json) = body_status(handler_public_repos(State(Arc::new(ctx))).await).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    let listed: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|repo| repo["name"].as_str().unwrap())
        .collect();
    let expected: Vec<&str> = indexed.iter().map(|uid| names[uid].as_str()).collect();
    assert_eq!(listed, expected);
    let most = slow.most.load(Ordering::SeqCst);
    assert!((2..40).contains(&most), "{most} reads at once");
}

#[tokio::test]
async fn fork_from_remote_rejects_a_namespace_the_acting_user_doesnt_control() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let mallory = gitquarry_test_support::account(&ctx, "mallory", None).await;

    let body = serde_json::to_vec(&serde_json::json!({
        "source_git_base_url": "http://127.0.0.1:1",
        "source_repo_name": "acme/demo",
        "dest_full_name": "alice/demo",
        "dest_owner_kind": "user",
        "dest_owner_uid": "not-mallorys-uid",
        "description": null,
        "peer_label": "instance-b",
        "acting_username": "mallory",
        "acting_uid": mallory.uid,
    }))
    .unwrap();
    let resp = handler_fork_from_remote(State(ctx), Bytes::from(body)).await;
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["ok"], false);
    assert!(json["reason"].as_str().unwrap().contains("doesn't control"));
}

#[tokio::test]
async fn an_admin_another_process_has_just_demoted_forks_into_nobody_s_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = gitquarry_test_support::ctx(dir.path());
    let ctx = Arc::new(gitquarry_core::app::AppContext {
        backend: Arc::new(s3db::CachedBackend::new(
            elsewhere.backend(),
            s3db::CacheConfig::default(),
        )),
        cipher: Arc::clone(&elsewhere.cipher),
        ..gitquarry_test_support::ctx(&dir.path().join("server"))
    });
    let alice = gitquarry_test_support::account(&elsewhere, "alice", None).await;
    let mallory = gitquarry_test_support::account(&elsewhere, "mallory", None).await;
    let set_admin = |is_admin| {
        let elsewhere = &elsewhere;
        async move {
            let backend = elsewhere.backend();
            let (user, etag) = access::get_user(backend.as_ref(), &elsewhere.cipher, "mallory")
                .await
                .unwrap();
            let user = User {
                is_admin,
                ..user.unwrap()
            };
            access::put_user(backend.as_ref(), &elsewhere.cipher, &user, etag.as_deref())
                .await
                .unwrap()
        }
    };
    assert_eq!(set_admin(true).await, Cas::Ok);
    access::get_user(ctx.backend().as_ref(), &ctx.cipher, "mallory")
        .await
        .unwrap();
    assert_eq!(set_admin(false).await, Cas::Ok);

    let body = serde_json::json!({
        "source_git_base_url": "http://127.0.0.1:1",
        "source_repo_name": "acme/demo",
        "dest_full_name": "alice/demo",
        "dest_owner_kind": "user",
        "dest_owner_uid": alice.uid.as_str(),
        "description": null,
        "peer_label": "instance-b",
        "acting_username": "mallory",
        "acting_uid": mallory.uid,
    });
    let (_, json) = body_status(handler_fork_from_remote(State(ctx), Bytes::from(body.to_string())).await).await;

    assert!(json["reason"].as_str().unwrap().contains("doesn't control"), "{json}");
}

/// Federation passes a 404 or 422 on to whoever called it and turns the rest
/// into "try again later", so a refused merge request must be one of those.
#[tokio::test]
async fn a_refused_merge_request_is_told_apart_from_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::repo(&ctx, "acme/demo").await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
    let bytes = |json: serde_json::Value| Bytes::from(serde_json::to_vec(&json).unwrap());

    let create = bytes(serde_json::json!({
        "repo": "acme/demo", "source_repo": "acme/demo", "source_branch": "nope",
        "target_branch": "main", "title": "t", "description": "", "author": "alice", "author_uid": alice
    }));
    let (status, json) = body_status(handler_mr_create(State(Arc::clone(&ctx)), create).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    assert!(json["error"].as_str().unwrap().contains("nope"), "{json}");

    let comment = bytes(serde_json::json!({
        "repo": "acme/demo", "number": 9, "author": "alice", "author_uid": alice, "body": "hi"
    }));
    let (status, _) = body_status(handler_mr_comment(State(Arc::clone(&ctx)), comment).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let merge = bytes(serde_json::json!({
        "repo": "acme/demo", "number": 9, "merged_by": "alice", "merged_by_uid": alice
    }));
    let (status, _) = body_status(handler_mr_merge(State(ctx), merge).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Federation opens, comments on and merges through here, never through the
/// public API's gate, and an archived repo takes none of it (#1167).
#[tokio::test]
async fn an_archived_repo_takes_no_merge_request_change_from_a_peer() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("f.txt", "one\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("f.txt", "two\n")], "second").await;
    work.push(&target, "refs/heads/main").await;
    let bytes = |json: serde_json::Value| Bytes::from(serde_json::to_vec(&json).unwrap());
    let create = bytes(serde_json::json!({
        "repo": "acme/demo", "source_repo": "acme/demo", "source_branch": "feature",
        "target_branch": "main", "title": "t", "description": "d", "author": "alice", "author_uid": alice
    }));
    let (status, json) = body_status(handler_mr_create(State(Arc::clone(&ctx)), create.clone()).await).await;
    assert!(status.is_success(), "{json}");
    gitquarry_test_support::set_archived(&ctx, &target, true).await;

    let comment = bytes(serde_json::json!({
        "repo": "acme/demo", "number": 1, "author": "alice", "author_uid": alice, "body": "hi"
    }));
    let merge = bytes(serde_json::json!({
        "repo": "acme/demo", "number": 1, "merged_by": "alice", "merged_by_uid": alice
    }));
    let answers = [
        ("create", handler_mr_create(State(Arc::clone(&ctx)), create).await),
        ("comment", handler_mr_comment(State(Arc::clone(&ctx)), comment).await),
        ("merge", handler_mr_merge(State(Arc::clone(&ctx)), merge).await),
    ];
    let mut accepted = Vec::new();
    for (what, answer) in answers {
        let (status, json) = body_status(answer).await;
        if status != StatusCode::UNPROCESSABLE_ENTITY || !json["error"].as_str().unwrap().contains("archiv") {
            accepted.push(format!("{what}: {status}"));
        }
    }
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
}

/// What this repo's own members read names who must approve and who lost
/// access; whoever merges from another instance gets neither.
#[tokio::test]
async fn a_peer_is_not_told_whose_approval_a_merge_is_missing() {
    use gitquarry_core::domain::{merge_request, repo};
    use gitquarry_i18n::Locale;

    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    let bob = gitquarry_test_support::account(&ctx, "bob", None).await.uid;
    for name in ["carol", "erin", "dave"] {
        gitquarry_test_support::account(&ctx, name, None).await;
    }
    let grant = async |name: &str, permission| {
        repo::set_permission(&ctx, &target.uid, name, permission, Locale::En)
            .await
            .unwrap()
    };
    let _ = grant("carol", Some(Permission::Reporter)).await;
    let _ = grant("erin", Some(Permission::Reporter)).await;
    let _ = repo::set_required_reviewers(&ctx, &target, "carol, erin", Locale::En)
        .await
        .unwrap();
    let _ = grant("carol", None).await;

    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("CODEOWNERS", "key.txt @dave\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("key.txt", "new\n")], "second").await;
    work.push(&target, "refs/heads/main").await;
    let new = merge_request::NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    merge_request::create(&ctx, &target, new, Locale::En).await.unwrap();

    let local = merge_request::merge(&ctx, &target, 1, "bob", Default::default(), Locale::En).await;
    let local = local.err().expect("the merge is refused").to_string();
    let merge = serde_json::json!({ "repo": "acme/demo", "number": 1, "merged_by": "bob", "merged_by_uid": bob });
    let body = Bytes::from(serde_json::to_vec(&merge).unwrap());
    let (status, json) = body_status(handler_mr_merge(State(Arc::clone(&ctx)), body).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    let expected = gitquarry_i18n::shared::merge_request::merge_request_missing_required_approvals(Locale::DEFAULT);
    assert_eq!(json["error"], expected);
    for name in ["carol", "erin", "dave"] {
        assert!(local.contains(name), "{local}");
        assert!(!json.to_string().contains(name), "{json}");
    }
}

/// A review records its author's account for this instance alone.
#[tokio::test]
async fn a_peer_reads_a_review_without_its_author_s_account_id() {
    use gitquarry_core::domain::merge_request;
    use gitquarry_core::storage::merge_requests::ReviewVerdict;
    use gitquarry_i18n::Locale;

    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    let bob = gitquarry_test_support::account(&ctx, "bob", None).await.uid;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    let head = work.commit(&[("a.txt", "two\n")], "second").await;
    work.push(&target, "refs/heads/main").await;
    let new = merge_request::NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    merge_request::create(&ctx, &target, new, Locale::En).await.unwrap();
    let review = merge_request::NewReview {
        author: "bob",
        verdict: ReviewVerdict::Approved,
        body: "",
        seen_head: Some(&head),
    };
    merge_request::add_review(&ctx, &target, 1, review, Locale::En)
        .await
        .unwrap();
    let stored = merge_request::list_reviews(&ctx, &target, 1).await.unwrap();
    assert_eq!(stored[0].author_uid.as_ref(), Some(&bob));

    let resp = handler_mr_detail(State(ctx), query(&[("repo", "acme/demo"), ("number", "1")])).await;
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["reviews"][0]["author"], "bob");
    assert!(!json.to_string().contains(bob.as_str()), "{json}");
}

/// The same for who opened a merge request and who commented on it.
#[tokio::test]
async fn a_peer_reads_no_account_id_of_an_author() {
    use gitquarry_core::domain::merge_request;

    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("a.txt", "two\n")], "second").await;
    work.push(&target, "refs/heads/main").await;

    let new = serde_json::json!({
        "repo": "acme/demo", "source_repo": "acme/demo", "source_branch": "feature",
        "target_branch": "main", "title": "t", "description": "d", "author": "alice", "author_uid": alice,
    });
    let body = Bytes::from(serde_json::to_vec(&new).unwrap());
    let created = body_status(handler_mr_create(State(Arc::clone(&ctx)), body).await).await;
    let comment = serde_json::json!({
        "repo": "acme/demo", "number": 1, "author": "alice", "author_uid": alice, "body": "hi"
    });
    let body = Bytes::from(serde_json::to_vec(&comment).unwrap());
    let commented = body_status(handler_mr_comment(State(Arc::clone(&ctx)), body).await).await;
    let stored = merge_request::get(&ctx, &target, 1).await.unwrap().unwrap();
    assert_eq!(stored.author_uid.as_ref(), Some(&alice));
    let comments = merge_request::list_comments(&ctx, &target, 1).await.unwrap();
    assert_eq!(comments[0].1.author_uid.as_ref(), Some(&alice));

    let listed = handler_mr_list(State(Arc::clone(&ctx)), query(&[("repo", "acme/demo")])).await;
    let detail = handler_mr_detail(State(ctx), query(&[("repo", "acme/demo"), ("number", "1")])).await;
    let answers = [created, commented, body_status(listed).await, body_status(detail).await];
    for (status, json) in answers {
        assert_eq!(status, StatusCode::OK, "{json}");
        assert!(!json.to_string().contains(alice.as_str()), "{json}");
        assert!(!json.to_string().contains("author_uid"), "{json}");
    }
}

/// The reason is shown to the user who asked for the fork; git's own failure
/// names its command line, the peer's address and this server's paths.
#[tokio::test]
async fn a_fork_whose_fetch_fails_says_so_without_git_s_output() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::lab_peers(dir.path()));
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await;
    let body = serde_json::to_vec(&serde_json::json!({
        "source_git_base_url": "http://127.0.0.1:1",
        "source_repo_name": "acme/demo",
        "dest_full_name": "alice/demo",
        "dest_owner_kind": "user",
        "dest_owner_uid": alice.uid,
        "description": null,
        "peer_label": "instance-b",
        "acting_username": "alice",
        "acting_uid": alice.uid,
    }))
    .unwrap();
    let (_, json) = body_status(handler_fork_from_remote(State(ctx), Bytes::from(body)).await).await;
    assert_eq!(json["ok"], false);
    assert_eq!(json["reason"], "couldn't copy the repo from the peer, try again later");
}

/// Overwrites every object whose key passes `pick` with bytes that don't open.
async fn corrupt(ctx: &gitquarry_core::app::AppContext, pick: impl Fn(&str) -> bool) {
    let backend = ctx.backend();
    let keys = s3db::list_all_keys(backend.as_ref(), "").await.unwrap();
    let picked: Vec<String> = keys.into_iter().filter(|key| pick(key)).collect();
    assert!(!picked.is_empty(), "nothing to corrupt");
    for key in picked {
        let (_, etag) = backend.get(&key).await.unwrap();
        let _ = backend
            .put_cas(&key, b"not a sealed record".to_vec(), etag.as_deref())
            .await
            .unwrap();
    }
}

fn query(pairs: &[(&str, &str)]) -> Query<HashMap<String, String>> {
    Query(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
}

/// Federation reads a 404 as "no such repo" and shows a 404's text to whoever
/// asked, so an unreadable bucket must be neither, nor quoted.
#[tokio::test]
async fn an_unreadable_repo_is_a_server_error_without_the_storage_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
    let resolved = ctx.create_repo("alice/proj").await.unwrap().unwrap();
    let config = storage::entities::RepoConfig {
        uid: resolved.uid.clone(),
        full_name: "alice/proj".to_string(),
        visibility: Visibility::Public,
        ..Default::default()
    };
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        None,
        &ctx.cipher,
    )
    .await
    .unwrap();
    let state = || State(Arc::clone(&ctx));
    let public = || handler_public_repo(state(), axum::extract::Path("alice/proj".to_string()));
    assert_eq!(public().await.status(), StatusCode::OK);

    corrupt(&ctx, |key| {
        key.contains(resolved.uid.as_str()) && key.ends_with("config.json")
    })
    .await;
    let summarize =
        serde_json::json!({ "username": "alice", "user_uid": alice, "uid": resolved.uid, "require": "reporter" });
    let config_unreadable = [
        public().await,
        handler_authorize_and_summarize(state(), Bytes::from(summarize.to_string())).await,
    ];

    corrupt(&ctx, |key| key.contains("/repo-name/")).await;
    let authorize =
        serde_json::json!({ "username": "alice", "user_uid": alice, "repo": "alice/proj", "require": "reporter" });
    let name_unreadable = [
        public().await,
        handler_authorize(state(), Bytes::from(authorize.to_string())).await,
        handler_uid_for_name(state(), query(&[("name", "alice/proj")])).await,
        handler_mr_list(state(), query(&[("repo", "alice/proj")])).await,
        handler_mr_detail(state(), query(&[("repo", "alice/proj"), ("number", "1")])).await,
    ];

    for (i, resp) in config_unreadable.into_iter().chain(name_unreadable).enumerate() {
        let (status, json) = body_status(resp).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "answer {i}: {json}");
        assert_eq!(json["error"], "internal error", "answer {i}");
    }
}

/// Anyone can send one: it is the caller's mistake, not an outage.
#[tokio::test]
async fn a_name_no_repo_can_have_is_not_found_even_when_storage_refuses_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let long = "x".repeat(4096);
    let resp = handler_public_repo(State(Arc::clone(&ctx)), axum::extract::Path(long.clone())).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = handler_uid_for_name(State(ctx), query(&[("name", &long)])).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn federation_tokens_get_the_operator_s_maximum_lifetime() {
    for (configured, told) in [(None, 365), (Some(30), 30), (Some(0), 3650)] {
        let dir = tempfile::tempdir().unwrap();
        let section = gitquarry_core::config::ApiSection {
            max_token_lifetime_days: configured,
            ..Default::default()
        };
        let ctx = Arc::new(gitquarry_core::app::AppContext {
            api_limits: gitquarry_core::api::limits::ApiLimits::new(&section),
            ..gitquarry_test_support::ctx(dir.path())
        });
        let (status, json) = body_status(handler_token_lifetime(State(ctx)).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["max_days"], told, "{configured:?}");
    }
}

/// Federation passes the count on to whoever asked for the list (#918).
#[tokio::test]
async fn the_merge_request_list_counts_a_damaged_one_in_a_header() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::account(&ctx, "alice", None).await;
    let repo = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let list = || {
        let params = HashMap::from([("repo".to_string(), "alice/proj".to_string())]);
        handler_mr_list(State(Arc::clone(&ctx)), Query(params))
    };
    let merges = storage::merge_requests::merges_collection(&repo.uid);
    let put = async |name: &str, record: serde_json::Value| {
        let _ = merges
            .put(ctx.backend().as_ref(), &ctx.cipher, name, &record, None)
            .await
            .unwrap();
    };
    put("1", serde_json::json!({ "number": 1, "title": "fine" })).await;
    let resp = list().await;
    assert!(resp.headers().get("x-gitquarry-unreadable").is_none());

    put("2", serde_json::json!({ "number": 2, "status": "Archived" })).await;
    let resp = list().await;
    assert_eq!(resp.headers()["x-gitquarry-unreadable"], "1");
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json.as_array().unwrap().len(), 1, "{json}");
    assert_eq!(json[0]["number"], 1);
}

/// Everything public and what the token's owner may read of what it names,
/// and nothing else that it names.
#[tokio::test]
async fn visible_repos_lists_the_public_ones_and_those_of_the_token_its_owner_may_read() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    for name in ["alice", "bob"] {
        gitquarry_test_support::account(&ctx, name, None).await;
    }
    let mut uids = vec!["no-such-repo".to_string()];
    for (name, visibility, named) in [
        ("bob/open", Visibility::Public, false),
        ("alice/open", Visibility::Public, true),
        ("alice/private", Visibility::Private, true),
        ("alice/unlisted", Visibility::Unlisted, true),
        ("alice/deleted", Visibility::Private, true),
        ("alice/not-named", Visibility::Private, false),
        ("bob/private", Visibility::Private, true),
        ("bob/limited", Visibility::Limited, true),
    ] {
        let resolved = ctx.create_repo(name).await.unwrap().unwrap();
        let config = storage::entities::RepoConfig {
            uid: resolved.uid.clone(),
            full_name: name.to_string(),
            owner: gitquarry_core::domain::repo::namespace_owner(&ctx, name).await.unwrap(),
            visibility,
            deleted_at: (name == "alice/deleted").then_some(1_700_000_000),
            ..Default::default()
        };
        let (backend, uid) = (ctx.backend(), resolved.uid.as_str());
        let _ = storage::settings::put_repo_config(backend.as_ref(), uid, &config, None, &ctx.cipher)
            .await
            .unwrap();
        let listed = matches!(visibility, Visibility::Public | Visibility::Limited);
        storage::settings::set_visible_index(backend.as_ref(), &ctx.cipher, &resolved.uid, listed).await;
        if named {
            uids.push(uid.to_string());
        }
    }
    let listed = async |username: &str| {
        let user_uid = uid_of(&ctx, username).await;
        let body =
            serde_json::json!({ "username": username, "user_uid": user_uid, "uids": uids, "require": "reporter" });
        let resp = handler_visible_repos(State(Arc::clone(&ctx)), Bytes::from(body.to_string())).await;
        let (status, json) = body_status(resp).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let repos = json.as_array().unwrap().iter();
        let mut names: Vec<String> = repos.map(|r| r["name"].as_str().unwrap().to_string()).collect();
        names.sort();
        names
    };

    // The reference is the route that answers about one repo at a time.
    for username in ["alice", "bob", "nobody"] {
        let mut expected = vec!["alice/open".to_string(), "bob/open".to_string()];
        for uid in &uids {
            let user_uid = uid_of(&ctx, username).await;
            let body =
                serde_json::json!({ "username": username, "user_uid": user_uid, "uid": uid, "require": "reporter" });
            let resp = handler_authorize_and_summarize(State(Arc::clone(&ctx)), Bytes::from(body.to_string())).await;
            if let Some(name) = body_status(resp).await.1["repo"]["name"].as_str() {
                expected.push(name.to_string());
            }
        }
        expected.sort();
        expected.dedup();
        assert_eq!(listed(username).await, expected, "{username}");
    }
    assert_eq!(
        listed("alice").await,
        ["alice/open", "alice/private", "alice/unlisted", "bob/open"]
    );
    assert_eq!(listed("nobody").await, ["alice/open", "bob/open"]);

    corrupt(&ctx, |key| key.contains(&uids[2]) && key.ends_with("config.json")).await;
    let body = serde_json::json!({ "username": "alice", "user_uid": uid_of(&ctx, "alice").await, "uids": uids, "require": "reporter" });
    let resp = handler_visible_repos(State(Arc::clone(&ctx)), Bytes::from(body.to_string())).await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

/// What a token's listing costs the bucket, at the most repos a token may name.
#[tokio::test]
async fn a_token_s_listing_reads_the_owner_once_and_two_objects_for_each_repo() {
    use gitquarry_core::auth::domain::pat::MAX_REPOS_PER_TOKEN;

    let dir = tempfile::tempdir().unwrap();
    let mut ctx = gitquarry_test_support::ctx(dir.path());
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await;
    let _ =
        gitquarry_core::auth::domain::group::create(&ctx, "acme", None, alice.uid, None, gitquarry_i18n::Locale::En)
            .await
            .unwrap()
            .expect("the group's name is free");
    let mut uids = Vec::with_capacity(MAX_REPOS_PER_TOKEN);
    for n in 0..MAX_REPOS_PER_TOKEN {
        let repo = gitquarry_test_support::repo(&ctx, &format!("acme/demo{n}")).await;
        uids.push(repo.uid);
    }
    let slow = SlowConfigs::over(ctx.backend());
    ctx.backend = Arc::clone(&slow) as Arc<dyn Backend>;
    let ctx = Arc::new(ctx);
    let reads_for = async |username: &str, listed: usize| {
        let user_uid = uid_of(&ctx, username).await;
        slow.read.lock().unwrap().clear();
        let body =
            serde_json::json!({ "username": username, "user_uid": user_uid, "uids": uids, "require": "reporter" });
        let resp = handler_visible_repos(State(Arc::clone(&ctx)), Bytes::from(body.to_string())).await;
        let (status, json) = body_status(resp).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json.as_array().unwrap().len(), listed, "{username}");
        std::mem::take(&mut *slow.read.lock().unwrap())
    };

    let read = reads_for("alice", MAX_REPOS_PER_TOKEN).await;
    let of = |part: &str| read.iter().filter(|key| key.contains(part)).count();
    assert_eq!(of("users/"), 1, "of {} reads", read.len());
    assert_eq!(of("/config.json"), MAX_REPOS_PER_TOKEN);
    assert_eq!(of("/repo-name/"), MAX_REPOS_PER_TOKEN);
    // The repos looked at together may all ask for their group before the first
    // answer is there to reuse.
    let groups = of("groups/");
    assert!((1..=16).contains(&groups), "{groups} reads of one group");
    assert_eq!(read.len(), 1 + 2 * MAX_REPOS_PER_TOKEN + groups);

    // A token whose owner is gone opens nothing, whatever it names.
    assert_eq!(reads_for("nobody", 0).await.len(), 1);
}

/// The federation of 0.7.0 speaks wire version 1 and would ask core repo by
/// repo; one of now would ask that core for a route it lacks.
#[tokio::test]
async fn a_federation_of_the_previous_release_is_refused_at_the_door() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let bind = gitquarry_test_support::in_process::serve(move |address| {
        let ctx = Arc::clone(&ctx);
        let accepted = gitquarry_wire::ipc::AcceptedTokens::new("secret".to_string(), None);
        async move { run_server(&address, ctx, accepted).await }
    })
    .await;
    let resp = gitquarry_wire::ipc::loopback_client()
        .unwrap()
        .get(format!("http://{bind}/_internal/repos/public"))
        .header(gitquarry_wire::ipc::INTERNAL_TOKEN_HEADER, "secret")
        .header(gitquarry_wire::WIRE_VERSION_HEADER, "1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 409);
    assert!(resp.text().await.unwrap().contains("redeploy both"));
}

#[tokio::test]
async fn a_peer_reads_a_merge_request_past_a_damaged_comment() {
    use gitquarry_core::domain::merge_request;
    use gitquarry_i18n::Locale;

    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("a.txt", "two\n")], "second").await;
    work.push(&target, "refs/heads/main").await;
    let new = merge_request::NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    merge_request::create(&ctx, &target, new, Locale::En).await.unwrap();
    merge_request::add_comment(&ctx, &target, 1, "alice", "hi", Locale::En)
        .await
        .unwrap();
    let comments = s3db::Collection::new_owned(format!("repos/{}/merges/1/comments", target.uid));
    let backend = ctx.backend();
    let name = comments.list_names(backend.as_ref()).await.unwrap().remove(0);
    let (record, etag) = comments
        .get::<serde_json::Value>(backend.as_ref(), &ctx.cipher, &name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record["created_at"] = serde_json::json!(5);
    let _ = comments
        .put(backend.as_ref(), &ctx.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();

    let resp = handler_mr_detail(State(ctx), query(&[("repo", "acme/demo"), ("number", "1")])).await;
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["unreadable"], 1, "{json}");
    assert_eq!(json["comments"], serde_json::json!([]));
}

/// `acme/demo` with merge request 1 open, from `feature` into `main`.
async fn repo_with_a_merge_request(
    dir: &Path,
) -> (Arc<gitquarry_core::app::AppContext>, gitquarry_core::app::ResolvedRepo) {
    use gitquarry_core::domain::merge_request;

    let ctx = Arc::new(gitquarry_test_support::ctx(dir));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("a.txt", "two\n")], "second").await;
    work.push(&target, "refs/heads/main").await;
    let new = merge_request::NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    merge_request::create(&ctx, &target, new, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    (ctx, target)
}

async fn grant_bob(
    ctx: &gitquarry_core::app::AppContext,
    target: &gitquarry_core::app::ResolvedRepo,
    permission: Option<Permission>,
) {
    let locale = gitquarry_i18n::Locale::En;
    let _ = gitquarry_core::domain::repo::set_permission(ctx, &target.uid, "bob", permission, locale)
        .await
        .unwrap();
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Loss {
    Nothing,
    Token,
    Account,
    /// Its name is another account's, with the same grant.
    AccountReplaced,
    Grant,
}

/// Federation has let the merge in, and core stores the pack it needs while
/// another process takes away what let it in.
#[tokio::test]
async fn a_peer_s_merge_lands_only_if_it_still_may_once_its_pack_is_stored() {
    use gitquarry_federation::domain::token;
    use s3db::Entity;

    for loss in [
        Loss::Nothing,
        Loss::Token,
        Loss::Account,
        Loss::AccountReplaced,
        Loss::Grant,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (elsewhere, target) = repo_with_a_merge_request(&dir.path().join("elsewhere")).await;
        let bob = gitquarry_test_support::account(&elsewhere, "bob", None).await.uid;
        grant_bob(&elsewhere, &target, Some(Permission::Developer)).await;
        let (backend, cipher) = (elsewhere.backend(), &elsewhere.cipher);
        let ceiling = token::Ceiling {
            write: true,
            merge: true,
        };
        let repos = [target.uid.clone()].into();
        let owner = gitquarry_federation::entities::TokenOwner {
            username: "bob".to_string(),
            uid: bob.clone(),
        };
        let created = token::create(backend.as_ref(), cipher, &owner, "peer", repos, ceiling, Some(1)).await;
        let (token, _secret) = created.unwrap().unwrap();
        let main = target.remote.get_manifest().await.unwrap().0.refs["refs/heads/main"].clone();
        let held = gitquarry_test_support::leaving_client::HeldWrite::over(elsewhere.backend());
        let server = Arc::new(gitquarry_core::app::AppContext {
            backend: Arc::new(s3db::CachedBackend::new(held.clone(), s3db::CacheConfig::default())),
            cipher: Arc::clone(cipher),
            ..gitquarry_test_support::ctx(&dir.path().join("server"))
        });
        let body = serde_json::json!({
            "repo": "acme/demo", "number": 1, "merged_by": "bob", "merged_by_uid": bob,
            "token": {"uid": token.uid, "token_hash": token.token_hash, "expires_at": token.expires_at},
        });
        held.arm(".idx");
        let mut merge = std::pin::pin!(handler_mr_merge(State(server), Bytes::from(body.to_string())));
        tokio::select! {
            answer = &mut merge => panic!("answered before its pack was stored: {}", answer.status()),
            () = held.reached() => {}
        }
        match loss {
            Loss::Nothing => {}
            Loss::Token => assert!(
                token::revoke(backend.as_ref(), cipher, &owner, token.uid.as_str())
                    .await
                    .unwrap()
            ),
            Loss::Account => gitquarry_core::auth::domain::user::delete(&elsewhere, "bob")
                .await
                .unwrap(),
            Loss::AccountReplaced => {
                gitquarry_core::auth::domain::user::delete(&elsewhere, "bob")
                    .await
                    .unwrap();
                gitquarry_test_support::account(&elsewhere, "bob", None).await;
                grant_bob(&elsewhere, &target, Some(Permission::Developer)).await;
                // As if its revocation had failed.
                assert_eq!(token.put(backend.as_ref(), cipher, None).await.unwrap(), Cas::Ok);
            }
            Loss::Grant => grant_bob(&elsewhere, &target, None).await,
        }
        held.let_go();
        let (status, json) = body_status(merge.await).await;

        let landed = target.remote.get_manifest().await.unwrap().0.refs["refs/heads/main"] != main;
        assert_eq!(landed, loss == Loss::Nothing, "{loss:?}: {status}: {json}");
        if !landed {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{loss:?}: {json}");
            assert!(
                json["error"].as_str().unwrap().contains("nothing was written"),
                "{json}"
            );
        }
    }
}

/// Federation asked about the account a moment before (#1591).
#[tokio::test]
async fn what_a_token_asks_for_is_refused_once_its_name_is_another_account_s() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, target) = repo_with_a_merge_request(dir.path()).await;
    let gone = gitquarry_test_support::account(&ctx, "bob", None).await.uid;
    gitquarry_core::auth::domain::user::delete(&ctx, "bob").await.unwrap();
    let bob = gitquarry_test_support::account(&ctx, "bob", None).await.uid;
    grant_bob(&ctx, &target, Some(Permission::Developer)).await;
    let bytes = |json: serde_json::Value| Bytes::from(json.to_string());
    let ctx = || State(Arc::clone(&ctx));
    let asked_as = async |uid: &storage::uid::Uid| {
        let authorize = serde_json::json!({
            "username": "bob", "user_uid": uid, "repo": "acme/demo", "require": "developer"
        });
        let comment = serde_json::json!({
            "repo": "acme/demo", "number": 1, "author": "bob", "author_uid": uid, "body": "hi"
        });
        let create = serde_json::json!({
            "repo": "acme/demo", "source_repo": "acme/demo", "source_branch": "feature",
            "target_branch": "main", "title": "t", "description": "", "author": "bob", "author_uid": uid
        });
        let merge = serde_json::json!({
            "repo": "acme/demo", "number": 1, "merged_by": "bob", "merged_by_uid": uid
        });
        let (_, authorized) = body_status(handler_authorize(ctx(), bytes(authorize)).await).await;
        (
            authorized["ok"] == true,
            [
                handler_mr_comment(ctx(), bytes(comment)).await.status(),
                handler_mr_create(ctx(), bytes(create)).await.status(),
                handler_mr_merge(ctx(), bytes(merge)).await.status(),
            ],
        )
    };

    for stranger in [&gone, &storage::uid::Uid::default()] {
        let refused = [StatusCode::UNPROCESSABLE_ENTITY; 3];
        assert_eq!(asked_as(stranger).await, (false, refused), "{stranger:?}");
    }
    assert_eq!(asked_as(&bob).await, (true, [StatusCode::OK; 3]));
}

async fn detail(ctx: &Arc<gitquarry_core::app::AppContext>) -> gitquarry_wire::MrDetail {
    let resp = handler_mr_detail(State(Arc::clone(ctx)), query(&[("repo", "acme/demo"), ("number", "1")])).await;
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    serde_json::from_value(json).unwrap()
}

/// Anyone who may comment can make the thread as long as they like: what a
/// peer reads stays bounded, and a comment just made is always in it.
#[tokio::test]
async fn a_peer_reads_the_newest_of_a_thread_too_large_to_send_whole() {
    use gitquarry_core::storage::merge_requests::{MrComment, MrReview, add_mr_comment, add_mr_review};

    const ENTRIES: usize = 40;
    let dir = tempfile::tempdir().unwrap();
    let (ctx, target) = repo_with_a_merge_request(dir.path()).await;
    let backend = ctx.backend();
    for i in 0..ENTRIES {
        let body = format!("{i} {}", "x".repeat(60 * 1024));
        let comment = MrComment {
            author: "mallory".to_string(),
            body: body.clone(),
            ..Default::default()
        };
        add_mr_comment(backend.as_ref(), &ctx.cipher, &target.uid, 1, &comment)
            .await
            .unwrap();
        let review = MrReview {
            author: "mallory".to_string(),
            body,
            ..Default::default()
        };
        add_mr_review(backend.as_ref(), &ctx.cipher, &target.uid, 1, &review)
            .await
            .unwrap();
    }

    let detail = detail(&ctx).await;

    let sent = serde_json::to_vec(&detail).unwrap().len();
    assert!(sent < 3 * 1024 * 1024, "{sent} bytes sent");
    let number = |body: &str| body.split(' ').next().unwrap().parse::<usize>().unwrap();
    let comments: Vec<_> = detail.comments.iter().map(|c| number(&c.body)).collect();
    let reviews: Vec<_> = detail.reviews.iter().map(|r| number(&r.body)).collect();
    assert!(!comments.is_empty() && !reviews.is_empty());
    assert_eq!(comments, (detail.comments_omitted..ENTRIES).collect::<Vec<_>>());
    assert_eq!(reviews, (detail.reviews_omitted..ENTRIES).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_thread_of_many_short_comments_is_cut_by_their_number() {
    use gitquarry_core::storage::merge_requests::{MrComment, add_mr_comment};
    use gitquarry_wire::MrDetail;

    let dir = tempfile::tempdir().unwrap();
    let (ctx, target) = repo_with_a_merge_request(dir.path()).await;
    let backend = ctx.backend();
    for i in 0..MrDetail::MAX_THREAD_ENTRIES + 3 {
        let comment = MrComment {
            body: i.to_string(),
            ..Default::default()
        };
        add_mr_comment(backend.as_ref(), &ctx.cipher, &target.uid, 1, &comment)
            .await
            .unwrap();
    }

    let detail = detail(&ctx).await;

    assert_eq!(detail.comments.len(), MrDetail::MAX_THREAD_ENTRIES);
    assert_eq!(detail.comments_omitted, 3);
    assert_eq!(detail.comments[0].body, "3");
}

/// Stores merge requests `1..=count` of `target`, each with the description
/// `describe` gives its number.
async fn store_merge_requests(
    ctx: &gitquarry_core::app::AppContext,
    target: &gitquarry_core::app::ResolvedRepo,
    count: u64,
    describe: impl Fn(u64) -> String,
) {
    use gitquarry_core::storage::merge_requests::{MergeRequestMeta, put_merge_request};

    for number in 1..=count {
        let mr = MergeRequestMeta {
            number,
            description: describe(number),
            ..Default::default()
        };
        let stored = put_merge_request(ctx.backend().as_ref(), &ctx.cipher, &target.uid, &mr, None).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }
}

/// The numbers a peer is given of `acme/demo`, how many it is told are
/// missing, and the length of the answer.
async fn listed(ctx: &Arc<gitquarry_core::app::AppContext>) -> (Vec<u64>, Option<String>, usize) {
    let resp = handler_mr_list(State(Arc::clone(ctx)), query(&[("repo", "acme/demo")])).await;
    let omitted = resp
        .headers()
        .get("x-gitquarry-omitted")
        .map(|count| count.to_str().unwrap().to_string());
    let (status, json) = body_status(resp).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let numbers = json.as_array().unwrap().iter().map(|mr| mr["number"].as_u64().unwrap());
    (numbers.collect(), omitted, json.to_string().len())
}

#[tokio::test]
async fn a_peer_is_listed_the_newest_of_too_many_merge_requests() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    store_merge_requests(&ctx, &target, 500, |_| String::new()).await;

    let (numbers, omitted, _) = listed(&ctx).await;
    assert_eq!(numbers, (1..=500).rev().collect::<Vec<_>>());
    assert_eq!(omitted, None);

    // Numbers sort as text in the bucket, where 1000 comes before 999.
    let newer = gitquarry_core::storage::merge_requests::MergeRequestMeta {
        number: 1000,
        ..Default::default()
    };
    let _ = gitquarry_core::storage::merge_requests::put_merge_request(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &target.uid,
        &newer,
        None,
    )
    .await
    .unwrap();
    let (numbers, omitted, _) = listed(&ctx).await;
    assert_eq!(numbers.len(), 500);
    assert_eq!(numbers[..2], [1000, 500]);
    assert_eq!(omitted.as_deref(), Some("1"));
}

#[tokio::test]
async fn a_peer_s_list_of_long_merge_requests_is_cut_by_size() {
    const COUNT: u64 = 20;
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    store_merge_requests(&ctx, &target, COUNT, |_| "x".repeat(200 * 1024)).await;

    let (numbers, omitted, sent) = listed(&ctx).await;

    assert!(sent <= 2 * 1024 * 1024, "{sent} bytes sent");
    let omitted: u64 = omitted.expect("some are left out").parse().unwrap();
    assert!(omitted < COUNT);
    assert_eq!(numbers, (omitted + 1..=COUNT).rev().collect::<Vec<_>>());
}

/// The numbers on every page of `acme/demo`'s list, going from one to the next
/// as a peer does.
async fn every_page(ctx: &Arc<gitquarry_core::app::AppContext>) -> Vec<Vec<u64>> {
    let mut pages = Vec::new();
    let mut before: Option<String> = None;
    loop {
        let mut asked = vec![("repo", "acme/demo")];
        asked.extend(before.as_deref().map(|before| ("before", before)));
        let resp = handler_mr_list(State(Arc::clone(ctx)), query(&asked)).await;
        let header = |name: &str| Some(resp.headers().get(name)?.to_str().unwrap().to_string());
        let (next, omitted) = (header("x-gitquarry-next-before"), header("x-gitquarry-omitted"));
        assert_eq!(next.is_some(), omitted.is_some(), "{next:?} {omitted:?}");
        let (status, json) = body_status(resp).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let numbers = json.as_array().unwrap().iter().map(|mr| mr["number"].as_u64().unwrap());
        pages.push(numbers.collect());
        assert!(pages.len() < 10, "it never ends: {pages:?}");
        before = next;
        if before.is_none() {
            return pages;
        }
    }
}

#[tokio::test]
async fn a_peer_reaches_every_merge_request_page_by_page() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    store_merge_requests(&ctx, &target, 1003, |_| String::new()).await;

    let pages = every_page(&ctx).await;

    assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [500, 500, 3]);
    assert_eq!(pages.concat(), (1..=1003).rev().collect::<Vec<_>>());
    for bad in ["", "x", "-1", "1.5"] {
        let asked = query(&[("repo", "acme/demo"), ("before", bad)]);
        let resp = handler_mr_list(State(Arc::clone(&ctx)), asked).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
}

/// A page of nothing but damaged ones still leads to those before.
#[tokio::test]
async fn damaged_merge_requests_do_not_hide_the_ones_before_them() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let target = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    store_merge_requests(&ctx, &target, 502, |_| String::new()).await;
    let merges = gitquarry_core::storage::merge_requests::merges_collection(&target.uid);
    let backend = ctx.backend();
    for number in 3..=502u64 {
        let key = number.to_string();
        let (_, etag) = merges
            .get::<serde_json::Value>(backend.as_ref(), &ctx.cipher, &key)
            .await
            .unwrap();
        let damaged = serde_json::json!({ "number": "not a number" });
        let stored = merges.put(backend.as_ref(), &ctx.cipher, &key, &damaged, etag.as_deref());
        assert_eq!(stored.await.unwrap(), Cas::Ok);
    }

    assert_eq!(every_page(&ctx).await, [vec![], vec![2, 1]]);
}

#[tokio::test]
async fn a_peer_s_empty_comment_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _target) = repo_with_a_merge_request(dir.path()).await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;

    for text in ["", " \n\t\n"] {
        let comment = serde_json::json!({
            "repo": "acme/demo", "number": 1, "author": "alice", "author_uid": alice, "body": text
        });
        let comment = Bytes::from(serde_json::to_vec(&comment).unwrap());
        let (status, json) = body_status(handler_mr_comment(State(Arc::clone(&ctx)), comment).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{text:?}");
        assert_eq!(json["error"], "`body` must not be empty");
    }
    assert!(detail(&ctx).await.comments.is_empty());
}

/// What `/_api/pulls` forwards is held to the size `/_api/v1` takes. 422,
/// because federation passes only that and 404 on to the peer.
#[tokio::test]
async fn a_peer_s_comment_or_description_over_64_kib_is_refused() {
    const MAX: usize = 64 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _target) = repo_with_a_merge_request(dir.path()).await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
    let bytes = |json: serde_json::Value| Bytes::from(serde_json::to_vec(&json).unwrap());

    for (text, refusal) in [
        ("x".repeat(MAX + 1), "text too long (max 65536 bytes)"),
        ("a\0b".to_string(), "invalid text (NUL character)"),
    ] {
        let comment = bytes(serde_json::json!({
            "repo": "acme/demo", "number": 1, "author": "alice", "author_uid": alice, "body": text
        }));
        let (status, json) = body_status(handler_mr_comment(State(Arc::clone(&ctx)), comment).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{}", json["error"]);
        assert_eq!(json["error"], format!("`body`: {refusal}"));

        let create = bytes(serde_json::json!({
            "repo": "acme/demo", "source_repo": "acme/demo", "source_branch": "feature",
            "target_branch": "main", "title": "t", "description": text, "author": "alice", "author_uid": alice
        }));
        let (status, json) = body_status(handler_mr_create(State(Arc::clone(&ctx)), create).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{}", json["error"]);
        assert_eq!(json["error"], format!("`description`: {refusal}"));
    }
    assert!(detail(&ctx).await.comments.is_empty());

    let comment = bytes(serde_json::json!({
        "repo": "acme/demo", "number": 1, "author": "alice", "author_uid": alice, "body": "x".repeat(MAX)
    }));
    let (status, json) = body_status(handler_mr_comment(State(Arc::clone(&ctx)), comment).await).await;
    assert_eq!(status, StatusCode::OK, "{}", json["error"]);
    let create = bytes(serde_json::json!({
        "repo": "acme/demo", "source_repo": "acme/demo", "source_branch": "feature",
        "target_branch": "main", "title": "t", "description": "x".repeat(MAX), "author": "alice", "author_uid": alice
    }));
    let (status, json) = body_status(handler_mr_create(State(ctx), create).await).await;
    assert_eq!(status, StatusCode::OK, "{}", json["error"]);
}

/// The peer's own trail names its user, not the account here whose token it
/// used (#1093).
#[tokio::test]
async fn what_a_peer_s_token_writes_is_audited_under_its_account() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, target) = repo_with_a_merge_request(dir.path()).await;
    let bob = gitquarry_test_support::account(&ctx, "bob", None).await.uid;
    grant_bob(&ctx, &target, Some(Permission::Developer)).await;
    let bytes = |json: serde_json::Value| Bytes::from(serde_json::to_vec(&json).unwrap());
    let comment = async |number: u64| {
        let form = serde_json::json!({
            "repo": "acme/demo", "number": number, "author": "bob", "author_uid": bob, "body": "hi"
        });
        body_status(handler_mr_comment(State(Arc::clone(&ctx)), bytes(form)).await).await
    };
    let create = async |source_branch: &str| {
        let form = serde_json::json!({
            "repo": "acme/demo", "source_repo": "acme/demo", "source_branch": source_branch,
            "target_branch": "main", "title": "t", "description": "", "author": "bob", "author_uid": bob
        });
        body_status(handler_mr_create(State(Arc::clone(&ctx)), bytes(form)).await).await
    };
    let merge = async |number: u64| {
        let form = serde_json::json!({
            "repo": "acme/demo", "number": number, "merged_by": "bob", "merged_by_uid": bob
        });
        body_status(handler_mr_merge(State(Arc::clone(&ctx)), bytes(form)).await).await
    };

    assert_eq!(comment(9).await.0, StatusCode::NOT_FOUND);
    assert_eq!(create("nope").await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(comment(1).await.0, StatusCode::OK);
    let (status, opened) = create("feature").await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    assert_eq!(merge(9).await.0, StatusCode::NOT_FOUND);
    let (status, merged) = merge(1).await;
    assert_eq!((status, &merged["merged"]), (StatusCode::OK, &true.into()), "{merged}");
    assert_eq!(merge(1).await.0, StatusCode::UNPROCESSABLE_ENTITY);

    let mut trail: Vec<_> = storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .map(|e| {
            let detail = e.detail.unwrap_or_default();
            format!("{} {} {} {detail}", e.actor, e.action, e.target)
        })
        .collect();
    trail.sort();
    assert_eq!(
        trail,
        [
            "bob merge_request.comment acme/demo!1 via=federation".to_string(),
            format!("bob merge_request.create acme/demo!{} via=federation", opened["number"]),
            "bob merge_request.merge acme/demo!1 via=federation".to_string(),
        ]
    );
}
