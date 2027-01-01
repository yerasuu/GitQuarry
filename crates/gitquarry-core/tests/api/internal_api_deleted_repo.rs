//! A soft-deleted repo through federation's public API: the real router of
//! `gitquarry-federation` talking to core's real `/_internal/*` listener.
//! Until it is restored, the repo answers as one that doesn't exist, both to
//! anonymous callers and to a token that covers it.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::{merge_request, repo};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_i18n::Locale;
use gitquarry_test_support::in_process;
use gitquarry_test_support::{Work, federation_state, send};
use gitquarry_wire::ipc::AcceptedTokens;
use std::sync::Arc;

const REPO: &str = "alice/proj";
const TITLE: &str = "Rotate the signing key";

struct Lab {
    _core_dir: tempfile::TempDir,
    _federation_dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    repo: ResolvedRepo,
    alice: gitquarry_wire::Uid,
    federation: Router,
    /// A read and write token of alice's, who owns the repo it covers.
    token: String,
}

impl Lab {
    /// `alice/proj` with the open merge request 1, from `feature` into `main`.
    async fn new(visibility: Visibility) -> Self {
        Self::served_by(visibility, Arc::clone).await
    }

    /// [`Self::new`], where core answers through a read cache and [`Self::ctx`] is
    /// another process on the same bucket.
    async fn behind_a_cache(visibility: Visibility) -> Self {
        Self::served_by(visibility, |ctx| {
            Arc::new(AppContext {
                backend: Arc::new(s3db::CachedBackend::new(ctx.backend(), s3db::CacheConfig::default())),
                cipher: Arc::clone(&ctx.cipher),
                ..gitquarry_test_support::ctx(&ctx.mirrors_root.join("served"))
            })
        })
        .await
    }

    async fn served_by(visibility: Visibility, serve: impl Fn(&Arc<AppContext>) -> Arc<AppContext>) -> Self {
        let core_dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(gitquarry_test_support::ctx(core_dir.path()));
        let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
        let repo = repo::create(&ctx, REPO, None, Some(OwnerRef::User(alice.clone())), None, visibility)
            .await
            .unwrap()
            .unwrap();
        let work = Work::new().await;
        work.commit(&[("README.md", "# proj\n")], "first").await;
        gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
        work.commit(&[("key.txt", "new\n")], "second").await;
        work.push(&repo, "refs/heads/main").await;
        let new = merge_request::NewMergeRequest {
            source_repo: &repo.uid,
            source_branch: "feature",
            target_branch: "main",
            title: TITLE,
            description: "",
            author: "alice",
        };
        merge_request::create(&ctx, &repo, new, Locale::En).await.unwrap();

        let served = serve(&ctx);
        let bind = in_process::serve(move |address| {
            let served = Arc::clone(&served);
            let accepted = AcceptedTokens::new("unused".to_string(), None);
            async move { gitquarry_core::internal_api::run_server(&address, served, accepted).await }
        })
        .await;

        let federation_dir = tempfile::tempdir().unwrap();
        let state = federation_state(federation_dir.path(), &format!("http://{bind}/_internal"));
        let covers = [repo.uid.clone()].into_iter().collect();
        let (_, token) = gitquarry_federation::domain::token::create(
            state.backend.as_ref(),
            &state.cipher,
            &gitquarry_federation::entities::TokenOwner {
                username: "alice".to_string(),
                uid: alice.clone(),
            },
            "pulls",
            covers,
            gitquarry_federation::domain::token::Ceiling {
                write: true,
                merge: true,
            },
            None,
        )
        .await
        .unwrap()
        .unwrap();
        Lab {
            _core_dir: core_dir,
            _federation_dir: federation_dir,
            ctx,
            repo,
            alice,
            federation: gitquarry_federation::web::router(state),
            token,
        }
    }

    async fn get(&self, path: &str, token: Option<&str>) -> (StatusCode, String) {
        let mut request = Request::get(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let page = send(&self.federation, request.body(Body::empty()).unwrap()).await;
        (page.status, page.body)
    }

    async fn post(&self, path: &str, body: serde_json::Value) -> (StatusCode, String) {
        let request = Request::post(path)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let page = send(&self.federation, request).await;
        (page.status, page.body)
    }

    async fn delete(&self) {
        repo::delete(&self.ctx, &self.repo, REPO).await.unwrap();
    }
}

const READS: [&str; 2] = [
    "/_api/pulls?repo=alice/proj",
    "/_api/pulls/detail?repo=alice/proj&number=1",
];

#[tokio::test]
async fn anyone_reads_a_public_repo_s_merge_requests_only_until_it_is_deleted() {
    let lab = Lab::new(Visibility::Public).await;
    for path in READS {
        let (status, body) = lab.get(path, None).await;
        assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
        assert!(body.contains(TITLE), "GET {path}: {body}");
    }

    lab.delete().await;
    for path in READS {
        let deleted = lab.get(path, None).await;
        let missing = lab.get(&path.replace("proj", "nothing"), None).await;
        assert_eq!(deleted, missing, "GET {path}");
        assert_eq!(deleted.0, StatusCode::UNAUTHORIZED, "GET {path}");
    }

    repo::restore(&lab.ctx, &lab.repo).await.unwrap();
    for path in READS {
        assert_eq!(lab.get(path, None).await.0, StatusCode::OK, "GET {path}");
    }
}

#[tokio::test]
async fn a_token_loses_a_deleted_repo_s_merge_requests() {
    let lab = Lab::new(Visibility::Private).await;
    for path in READS {
        assert_eq!(lab.get(path, Some(&lab.token)).await.0, StatusCode::OK, "GET {path}");
    }

    lab.delete().await;
    for path in READS {
        let (status, body) = lab.get(path, Some(&lab.token)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "GET {path}: {body}");
    }
    for (path, body) in [
        (
            "/_api/pulls",
            serde_json::json!({ "repo": REPO, "source_branch": "feature", "target_branch": "main", "title": "again" }),
        ),
        (
            "/_api/pulls/comment",
            serde_json::json!({ "repo": REPO, "number": 1, "body": "still here" }),
        ),
        ("/_api/pulls/merge", serde_json::json!({ "repo": REPO, "number": 1 })),
    ] {
        let (status, body) = lab.post(path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "POST {path}: {body}");
    }
}

/// Federation acts on core's answer, and core itself never asks again who may.
#[tokio::test]
async fn a_token_does_nothing_in_a_repo_another_process_has_just_deleted() {
    let lab = Lab::behind_a_cache(Visibility::Private).await;
    let comment = serde_json::json!({ "repo": REPO, "number": 1, "body": "still here" });
    let (status, body) = lab.post("/_api/pulls/comment", comment.clone()).await;
    assert!(status.is_success(), "{status}: {body}");

    lab.delete().await;

    let (status, body) = lab.post("/_api/pulls/comment", comment).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let merge = serde_json::json!({ "repo": REPO, "number": 1 });
    let (status, body) = lab.post("/_api/pulls/merge", merge).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn a_token_s_repo_listing_leaves_a_deleted_repo_out() {
    let lab = Lab::new(Visibility::Private).await;
    assert!(lab.get("/_api/repos", Some(&lab.token)).await.1.contains(REPO));

    lab.delete().await;
    let (status, body) = lab.get("/_api/repos", Some(&lab.token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains(REPO), "{body}");
    let (status, _) = lab.get("/_api/repos/alice/proj", Some(&lab.token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Core's own answers, which federation is not the only possible reader of:
/// each one refuses on its own, whatever the caller checked before.
#[tokio::test]
async fn every_internal_route_that_takes_a_repo_refuses_a_deleted_one() {
    use axum::body::Bytes;
    use axum::extract::{Path, Query, State};
    use gitquarry_core::internal_api::*;

    let lab = Lab::new(Visibility::Public).await;
    lab.delete().await;
    let alice = &lab.alice;
    let ctx = || State(Arc::clone(&lab.ctx));
    let query = |pairs: &[(&str, &str)]| Query(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
    let json = |body: serde_json::Value| Bytes::from(body.to_string());

    let refused = [
        handler_public_repo(ctx(), Path(REPO.to_string())).await,
        handler_uid_for_name(ctx(), query(&[("name", REPO)])).await,
        handler_mr_list(ctx(), query(&[("repo", REPO)])).await,
        handler_mr_detail(ctx(), query(&[("repo", REPO), ("number", "1")])).await,
        handler_mr_comment(
            ctx(),
            json(
                serde_json::json!({ "repo": REPO, "number": 1, "author": "alice", "author_uid": alice, "body": "hi" }),
            ),
        )
        .await,
        handler_mr_merge(
            ctx(),
            json(serde_json::json!({ "repo": REPO, "number": 1, "merged_by": "alice", "merged_by_uid": alice })),
        )
        .await,
    ];
    for (index, response) in refused.iter().enumerate() {
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "route {index}");
    }

    let authorized = handler_authorize(
        ctx(),
        json(serde_json::json!({ "username": "alice", "user_uid": alice, "repo": REPO, "require": "reporter" })),
    )
    .await;
    let body = axum::body::to_bytes(authorized.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], br#"{"ok":false}"#);
}

/// A merge request shows its source's commits to whoever reads the target.
#[tokio::test]
async fn a_deleted_fork_cannot_be_proposed_from() {
    let lab = Lab::new(Visibility::Public).await;
    let bob = gitquarry_test_support::account(&lab.ctx, "bob", None).await;
    let fork = repo::fork(
        &lab.ctx,
        &lab.repo,
        "bob/proj",
        None,
        OwnerRef::User(bob.uid),
        "bob",
        Locale::En,
    )
    .await
    .unwrap()
    .unwrap();
    let from_fork = || merge_request::NewMergeRequest {
        source_repo: &fork.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "from the fork",
        description: "",
        author: "bob",
    };
    merge_request::preview_create(&lab.ctx, &lab.repo, &from_fork(), Locale::En)
        .await
        .unwrap();

    repo::delete(&lab.ctx, &fork, "bob/proj").await.unwrap();
    let error = merge_request::create(&lab.ctx, &lab.repo, from_fork(), Locale::En)
        .await
        .unwrap_err();
    let refused = merge_request::Rejection::of(&error).expect("a refusal, not a failure");
    assert_eq!(refused.kind(), merge_request::RejectionKind::NotFound);
}

/// The refusal of a deleted source must not carry the uid its name still has.
#[tokio::test]
async fn proposing_from_a_deleted_repo_answers_as_from_a_missing_one() {
    use axum::body::Bytes;
    use axum::extract::State;

    let lab = Lab::new(Visibility::Public).await;
    let gone = repo::create(&lab.ctx, "alice/gone", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    repo::delete(&lab.ctx, &gone, "alice/gone").await.unwrap();
    let propose = async |source: &str| {
        let body = serde_json::json!({
            "repo": REPO, "source_repo": source, "source_branch": "feature", "target_branch": "main",
            "title": "again", "description": "", "author": "alice", "author_uid": lab.alice,
        });
        let ctx = State(Arc::clone(&lab.ctx));
        let answer = gitquarry_core::internal_api::handler_mr_create(ctx, Bytes::from(body.to_string())).await;
        let status = answer.status();
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        (status, body)
    };
    let of_deleted = propose("alice/gone").await;
    assert_eq!(of_deleted, propose("alice/nothing").await);
    assert_eq!(of_deleted.0, StatusCode::NOT_FOUND);
}
