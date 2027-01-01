use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::*;
use gitquarry_core::domain::repo;
use gitquarry_core::events::{MergeRequestAction, RepoEvent};
use gitquarry_core::mirror;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::merge_requests::{
    self, CommentAnchor, DiffSide, MergeRequestMeta, MergeStrategy, MrReview, MrStatus, ReviewVerdict,
};
use gitquarry_core::storage::remote::{Manifest, Remote};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Work, ctx, git};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// What a caller with no page to protect passes as `diff`'s `max_bytes`.
const NO_CAP: u64 = u64::MAX;

async fn test_target(ctx: &AppContext) -> ResolvedRepo {
    let uid = Uid::from("team/proj".to_string());
    gitquarry_test_support::repo_config(ctx.backend().as_ref(), &ctx.cipher, &uid, "team/proj").await;
    let remote = Remote::new(ctx.backend(), "repos/team/proj".to_string(), ctx.cipher.clone());
    ResolvedRepo { uid, remote }
}

async fn seed_label(ctx: &AppContext, target: &ResolvedRepo, name: &str, color: &str) {
    let (mut config, etag) = target.remote.get_repo_config().await.unwrap();
    config.labels.push(gitquarry_core::storage::entities::Label {
        name: name.to_string(),
        color: color.to_string(),
    });
    let _ = gitquarry_core::storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        target.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

async fn put_branch(target: &ResolvedRepo, branch: &str, sha: &str) {
    let (mut manifest, etag) = target
        .remote
        .get_manifest()
        .await
        .unwrap_or((Manifest::default(), None));
    manifest.refs.insert(format!("refs/heads/{branch}"), sha.to_string());
    let _ = target.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
}

#[tokio::test]
async fn create_rejects_a_nonexistent_branch() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    let err = create(&ctx, &target, new, gitquarry_i18n::Locale::En)
        .await
        .unwrap_err();
    assert_eq!(Rejection::of(&err).map(Rejection::kind), Some(RejectionKind::Invalid));
    assert_eq!(err.to_string(), "'feature' isn't a branch of this repo");
}

/// The hook of a push stores it from a process of its own, so for a while the
/// server's cache still answers with the refs from before.
#[tokio::test]
async fn create_takes_a_branch_pushed_while_the_cache_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let hook = ctx(&dir.path().join("hook"));
    let pushed = test_target(&hook).await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "base\n")], "base\n").await;
    work.push(&pushed, "refs/heads/main").await;
    let server = AppContext {
        backend: Arc::new(s3db::CachedBackend::new(hook.backend(), s3db::CacheConfig::default())),
        cipher: Arc::clone(&hook.cipher),
        ..ctx(&dir.path().join("server"))
    };
    let target = ResolvedRepo {
        uid: pushed.uid.clone(),
        remote: server.remote_for_uid(&pushed.uid),
    };
    server.open_mirror(&target).await.unwrap();

    git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
    let tip = work.commit(&[("f.txt", "feature\n")], "Subject\n\nBody\n").await;
    work.push(&pushed, "refs/heads/main").await;
    let stale = target.remote.get_manifest().await.unwrap().0;
    assert!(!stale.refs.contains_key("refs/heads/feature"));
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "",
        description: "",
        author: "alice",
    };

    let mr = create(&server, &target, new, Locale::En).await.unwrap();

    assert_eq!(mr.title, "Subject");
    assert_eq!(source_head(&server, &target, &mr).await.unwrap(), Some(tip));
}

#[tokio::test]
async fn create_rejects_a_branch_into_itself() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "main",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };

    let err = create(&ctx, &target, new, gitquarry_i18n::Locale::En)
        .await
        .unwrap_err();

    assert_eq!(Rejection::of(&err).map(Rejection::kind), Some(RejectionKind::Invalid));
    assert!(err.to_string().contains("itself"), "{err:#}");
    assert!(list(&ctx, &target, None).await.unwrap().items.is_empty());
}

#[tokio::test]
async fn create_then_get_roundtrips_and_numbers_increment() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;

    let new = |title: &'static str| NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title,
        description: "d",
        author: "alice",
    };
    let first = create(&ctx, &target, new("First"), gitquarry_i18n::Locale::Es)
        .await
        .unwrap();
    assert_eq!(first.number, 1);
    let second = create(&ctx, &target, new("Second"), gitquarry_i18n::Locale::Es)
        .await
        .unwrap();
    assert_eq!(second.number, 2);

    let fetched = get(&ctx, &target, 1).await.unwrap().unwrap();
    assert_eq!(fetched.title, "First");
    assert_eq!(fetched.status, MrStatus::Open);
}

/// As a restore of an earlier release left a repo: its counter at a number
/// taken long ago.
#[tokio::test]
async fn create_goes_past_the_numbers_a_rewound_counter_forgot() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let new = |title| NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title,
        description: "d",
        author: "alice",
    };
    for _ in 0..3 {
        create(&ctx, &target, new("old"), Locale::En).await.unwrap();
    }
    let collection = merge_requests::merges_collection(&target.uid);
    let backend = ctx.backend();
    let (_, etag) = collection
        .get::<serde_json::Value>(backend.as_ref(), &ctx.cipher, "_counter")
        .await
        .unwrap();
    let rewound = serde_json::json!({ "next": 2 });
    let _ = collection
        .put(backend.as_ref(), &ctx.cipher, "_counter", &rewound, etag.as_deref())
        .await
        .unwrap();

    let first = create(&ctx, &target, new("new"), Locale::En).await.unwrap();
    let second = create(&ctx, &target, new("new"), Locale::En).await.unwrap();

    assert_eq!((first.number, second.number), (4, 5));
    let stored = list(&ctx, &target, None).await.unwrap().items;
    let titles: Vec<_> = stored.iter().map(|mr| (mr.number, mr.title.as_str())).collect();
    assert_eq!(titles, [(5, "new"), (4, "new"), (3, "old"), (2, "old"), (1, "old")]);
}

#[tokio::test]
async fn list_returns_newest_first_and_filters_by_status() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;

    let new = |title: &'static str| NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title,
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new("First"), gitquarry_i18n::Locale::Es)
        .await
        .unwrap();
    create(&ctx, &target, new("Second"), gitquarry_i18n::Locale::Es)
        .await
        .unwrap();
    let _ = close(&ctx, &target, 1, None, gitquarry_i18n::Locale::Es).await.unwrap();

    let all = list(&ctx, &target, None).await.unwrap();
    assert_eq!(all.items.iter().map(|mr| mr.number).collect::<Vec<_>>(), vec![2, 1]);

    let open = list(&ctx, &target, Some(MrStatus::Open)).await.unwrap();
    assert_eq!(open.items.iter().map(|mr| mr.number).collect::<Vec<_>>(), vec![2]);
}

#[tokio::test]
async fn close_then_reopen_roundtrips_and_rejects_wrong_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    // Can't reopen an already-open MR.
    assert!(
        reopen(&ctx, &target, 1, None, gitquarry_i18n::Locale::Es)
            .await
            .is_err()
    );

    assert_eq!(
        close(&ctx, &target, 1, None, gitquarry_i18n::Locale::Es).await.unwrap(),
        Cas::Ok
    );
    assert_eq!(get(&ctx, &target, 1).await.unwrap().unwrap().status, MrStatus::Closed);

    // Can't close an already-closed MR.
    assert!(close(&ctx, &target, 1, None, gitquarry_i18n::Locale::Es).await.is_err());

    assert_eq!(
        reopen(&ctx, &target, 1, None, gitquarry_i18n::Locale::Es)
            .await
            .unwrap(),
        Cas::Ok
    );
    assert_eq!(get(&ctx, &target, 1).await.unwrap().unwrap().status, MrStatus::Open);
}

#[tokio::test]
async fn transition_on_a_nonexistent_number_errs() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    assert!(
        close(&ctx, &target, 999, None, gitquarry_i18n::Locale::Es)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn add_comment_rejects_a_nonexistent_number() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    assert!(
        add_comment(&ctx, &target, 999, "alice", "hi", gitquarry_i18n::Locale::Es)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn add_comment_then_list_comments_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    assert!(list_comments(&ctx, &target, 1).await.unwrap().is_empty());
    add_comment(&ctx, &target, 1, "bob", "looks good", gitquarry_i18n::Locale::Es)
        .await
        .unwrap();
    add_comment(&ctx, &target, 1, "alice", "thanks!", gitquarry_i18n::Locale::Es)
        .await
        .unwrap();

    let comments = list_comments(&ctx, &target, 1).await.unwrap();
    assert_eq!(
        comments.iter().map(|(_id, c)| c.body.as_str()).collect::<Vec<_>>(),
        vec!["looks good", "thanks!"]
    );
}

/// Creates MR #1 on `target`, authored by `alice`, from a manifest-only
/// `feature` -> `main` pair — enough for anything that only needs the MR
/// to exist, not a real git tree behind it.
async fn create_mr_authored_by_alice(ctx: &AppContext, target: &ResolvedRepo) {
    put_branch(target, "main", &"a".repeat(40)).await;
    put_branch(target, "feature", &"b".repeat(40)).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(ctx, target, new, gitquarry_i18n::Locale::Es).await.unwrap();
}

/// Submits a review the way the merge-request page does: against the source
/// head as it stands right now.
async fn review_current_head(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    author: &str,
    verdict: ReviewVerdict,
    body: &str,
) -> anyhow::Result<()> {
    let mr = get(ctx, target, number).await.unwrap().unwrap();
    let head = source_head(ctx, target, &mr).await.unwrap();
    let new = NewReview {
        author,
        verdict,
        body,
        seen_head: head.as_deref(),
    };
    add_review(ctx, target, number, new, gitquarry_i18n::Locale::En).await
}

async fn set_grant(ctx: &AppContext, target: &ResolvedRepo, name: &str, permission: Option<Permission>) {
    let cas = repo::set_permission(ctx, &target.uid, name, permission, gitquarry_i18n::Locale::En).await;
    assert_eq!(cas.unwrap(), Cas::Ok);
}

/// An account that can review `target` with its approval counting.
async fn reviewer(ctx: &AppContext, target: &ResolvedRepo, name: &str) {
    gitquarry_test_support::account(ctx, name, None).await;
    set_grant(ctx, target, name, Some(Permission::Reporter)).await;
}

#[tokio::test]
async fn add_line_comment_rejects_a_malformed_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;

    let anchor = |path: &str, line| CommentAnchor {
        path: path.to_string(),
        side: DiffSide::New,
        line,
    };
    for bad in [anchor("", 3), anchor("f.txt", 0)] {
        assert!(
            add_line_comment(&ctx, &target, 1, "bob", "here", bad, gitquarry_i18n::Locale::Es)
                .await
                .is_err()
        );
    }
    assert!(
        add_line_comment(
            &ctx,
            &target,
            1,
            "bob",
            "here",
            anchor("f.txt", 3),
            gitquarry_i18n::Locale::Es
        )
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn a_line_comment_lands_on_the_same_thread_as_a_plain_one() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;

    add_comment(&ctx, &target, 1, "bob", "plain", gitquarry_i18n::Locale::Es)
        .await
        .unwrap();
    add_line_comment(
        &ctx,
        &target,
        1,
        "carol",
        "anchored",
        CommentAnchor {
            path: "f.txt".to_string(),
            side: DiffSide::Old,
            line: 7,
        },
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();

    let comments = list_comments(&ctx, &target, 1).await.unwrap();
    assert_eq!(comments.len(), 2);
    assert!(comments[0].1.anchor.is_none());
    assert_eq!(comments[1].1.anchor.as_ref().unwrap().line, 7);
}

#[tokio::test]
async fn add_review_rejects_a_nonexistent_number() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let new = NewReview {
        author: "bob",
        verdict: ReviewVerdict::Approved,
        body: "",
        seen_head: None,
    };
    assert!(
        add_review(&ctx, &target, 999, new, gitquarry_i18n::Locale::Es)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_author_may_comment_on_but_never_approve_their_own_mr() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;

    for verdict in [ReviewVerdict::Approved, ReviewVerdict::ChangesRequested] {
        assert!(
            review_current_head(&ctx, &target, 1, "alice", verdict, "")
                .await
                .is_err()
        );
    }
    assert!(
        review_current_head(&ctx, &target, 1, "alice", ReviewVerdict::Commented, "ping")
            .await
            .is_ok()
    );
}

/// The page a reviewer submits from names the head it showed them; once the
/// branch has moved on from it, what they reviewed is no longer what would
/// merge, so the review is refused instead of being stored against either
/// head.
#[tokio::test]
async fn a_review_of_a_head_the_branch_has_moved_on_from_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;
    let seen = "b".repeat(40);
    put_branch(&target, "feature", &"c".repeat(40)).await;

    let stale = NewReview {
        author: "bob",
        verdict: ReviewVerdict::Approved,
        body: "",
        seen_head: Some(&seen),
    };
    let err = add_review(&ctx, &target, 1, stale, gitquarry_i18n::Locale::En)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("changed since you loaded"), "{err}");
    assert!(list_reviews(&ctx, &target, 1).await.unwrap().is_empty());

    review_current_head(&ctx, &target, 1, "bob", ReviewVerdict::Approved, "")
        .await
        .unwrap();
    let reviews = list_reviews(&ctx, &target, 1).await.unwrap();
    assert_eq!(reviews[0].head_sha, Some("c".repeat(40)));
}

#[tokio::test]
async fn add_review_then_list_reviews_roundtrips_chronologically() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;

    assert!(list_reviews(&ctx, &target, 1).await.unwrap().is_empty());
    review_current_head(&ctx, &target, 1, "bob", ReviewVerdict::ChangesRequested, "needs work")
        .await
        .unwrap();
    review_current_head(&ctx, &target, 1, "carol", ReviewVerdict::Approved, "")
        .await
        .unwrap();

    let reviews = list_reviews(&ctx, &target, 1).await.unwrap();
    assert_eq!(
        reviews.iter().map(|r| r.author.as_str()).collect::<Vec<_>>(),
        vec!["bob", "carol"]
    );
    assert_eq!(reviews[0].body, "needs work");
}

const HEAD: &str = "1111111111111111111111111111111111111111";
const OLD_HEAD: &str = "2222222222222222222222222222222222222222";

fn review_on(author: &str, verdict: ReviewVerdict, head_sha: Option<&str>) -> MrReview {
    MrReview {
        author: author.to_string(),
        verdict,
        head_sha: head_sha.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn review_summary_keeps_only_each_reviewers_latest_verdict() {
    let review = |author, verdict| review_on(author, verdict, Some(HEAD));
    let summary = review_summary(
        &[
            review("bob", ReviewVerdict::ChangesRequested),
            review("carol", ReviewVerdict::Approved),
            // Bob changed his mind — only this later verdict counts.
            review("bob", ReviewVerdict::Approved),
            review("dave", ReviewVerdict::ChangesRequested),
        ],
        Some(HEAD),
    );
    assert_eq!(summary.approved_by, vec!["bob".to_string(), "carol".to_string()]);
    assert_eq!(summary.changes_requested_by, vec!["dave".to_string()]);
}

#[test]
fn a_later_neutral_review_drops_that_reviewer_from_both_sides() {
    let review = |author, verdict| review_on(author, verdict, Some(HEAD));
    let summary = review_summary(
        &[
            review("bob", ReviewVerdict::Approved),
            review("bob", ReviewVerdict::Commented),
        ],
        Some(HEAD),
    );
    assert_eq!(summary, ReviewSummary::default());
}

/// An approval is of the code at one head. One given on another head, one
/// stored before reviews recorded a head, and any approval when the head is
/// unknown all count for nothing; a change request still blocks whatever
/// head it was made on.
#[test]
fn review_summary_counts_approvals_of_the_current_head_only() {
    let summary = review_summary(
        &[
            review_on("bob", ReviewVerdict::Approved, Some(OLD_HEAD)),
            review_on("carol", ReviewVerdict::Approved, None),
            review_on("dave", ReviewVerdict::Approved, Some(HEAD)),
            review_on("erin", ReviewVerdict::ChangesRequested, Some(OLD_HEAD)),
        ],
        Some(HEAD),
    );
    assert_eq!(summary.approved_by, vec!["dave".to_string()]);
    assert_eq!(summary.changes_requested_by, vec!["erin".to_string()]);

    let unknown_head = review_summary(&[review_on("dave", ReviewVerdict::Approved, Some(HEAD))], None);
    assert!(unknown_head.approved_by.is_empty());
}

const TEST: (&str, &str) = ("Test", "test@example.com");

/// Plumbing against the bare repo at `git_dir` that the shared `git` can't
/// run: it feeds `stdin` (`hash-object --stdin`, `mktree`) and authors as
/// `author` (`commit-tree`), which the rebase test needs to vary per commit.
async fn plumb(git_dir: &Path, args: &[&str], stdin: &str, (name, email): (&str, &str)) -> String {
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("git")
        .env("GIT_DIR", git_dir)
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", TEST.0)
        .env("GIT_COMMITTER_EMAIL", TEST.1)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin.as_bytes()).await.unwrap();
    drop(input);
    let out = child.wait_with_output().await.unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A single-file (`f.txt`) commit on `parent`, plus any `extra` tree
/// entries (`mode type sha\tpath` lines).
async fn commit_file(
    git_dir: &Path,
    content: &str,
    extra: &str,
    parent: Option<&str>,
    message: &str,
    author: (&str, &str),
) -> String {
    let blob = plumb(git_dir, &["hash-object", "-w", "--stdin"], content, author).await;
    let tree = plumb(
        git_dir,
        &["mktree"],
        &format!("100644 blob {blob}\tf.txt\n{extra}"),
        author,
    )
    .await;
    let mut args = vec!["commit-tree", tree.as_str(), "-m", message];
    if let Some(parent) = parent {
        args.extend(["-p", parent]);
    }
    plumb(git_dir, &args, "", author).await
}

async fn init_bare(git_dir: &Path) {
    std::fs::create_dir_all(git_dir).unwrap();
    git(git_dir, &["init", "--quiet", "--bare"]).await;
}

/// A real bare repo with `main` and a `feature` branch one commit ahead —
/// `diff` shells real `git diff`/`git log` against this, unlike the
/// manifest-only fake shas the other tests above write (which only need
/// to satisfy `branch_exists`'s existence check at MR-creation time).
async fn init_repo_with_branches(root: &Path) -> PathBuf {
    let git_dir = root.join("bare.git");
    let _ = init_mirror_with_branches(&git_dir).await;
    git_dir
}

/// Same as [`init_repo_with_branches`] but at an exact, caller-chosen
/// `git_dir` — `merge`'s tests need it placed exactly where
/// `AppContext::open_mirror` would put it (`mirrors_root/<uid>`), not an
/// arbitrary subdirectory. Returns `(main_sha, feature_sha)` — `feature`
/// is a descendant of `main`, so merging it in is always a trivial
/// clean merge (fast-forward-shaped), never a conflict.
async fn init_mirror_with_branches(git_dir: &Path) -> (String, String) {
    init_bare(git_dir).await;
    let main_sha = commit_file(git_dir, "hello\n", "", None, "initial", TEST).await;
    git(git_dir, &["update-ref", "refs/heads/main", &main_sha]).await;
    let feature_sha = commit_file(git_dir, "hello\nworld\n", "", Some(&main_sha), "add world", TEST).await;
    git(git_dir, &["update-ref", "refs/heads/feature", &feature_sha]).await;
    (main_sha, feature_sha)
}

/// Same shape as [`init_mirror_with_branches`], plus a `CODEOWNERS` file
/// (`f.txt @dave`) present on *both* commits — `missing_required_reviewers`
/// reads it from the target branch's tree, so it has to exist there, not
/// just on `feature`.
async fn init_mirror_with_branches_and_codeowners(git_dir: &Path) -> (String, String) {
    init_bare(git_dir).await;
    let codeowners_blob = plumb(git_dir, &["hash-object", "-w", "--stdin"], "f.txt @dave\n", TEST).await;
    let codeowners = format!("100644 blob {codeowners_blob}\tCODEOWNERS\n");
    let main_sha = commit_file(git_dir, "hello\n", &codeowners, None, "initial", TEST).await;
    git(git_dir, &["update-ref", "refs/heads/main", &main_sha]).await;
    let feature_sha = commit_file(
        git_dir,
        "hello\nworld\n",
        &codeowners,
        Some(&main_sha),
        "add world",
        TEST,
    )
    .await;
    git(git_dir, &["update-ref", "refs/heads/feature", &feature_sha]).await;
    (main_sha, feature_sha)
}

/// `main` and `feature` both edit the same line of the same file,
/// independently from a shared base — merging one into the other always
/// conflicts. Returns `(main_sha, feature_sha)`.
async fn init_mirror_with_conflicting_branches(git_dir: &Path) -> (String, String) {
    init_bare(git_dir).await;
    let base_sha = commit_file(git_dir, "line1\n", "", None, "base", TEST).await;
    let main_sha = commit_file(git_dir, "main version\n", "", Some(&base_sha), "main edit", TEST).await;
    git(git_dir, &["update-ref", "refs/heads/main", &main_sha]).await;
    let feature_sha = commit_file(git_dir, "feature version\n", "", Some(&base_sha), "feature edit", TEST).await;
    git(git_dir, &["update-ref", "refs/heads/feature", &feature_sha]).await;
    (main_sha, feature_sha)
}

/// `feature` has two commits ahead of `main`, each by a different author —
/// enough commits to actually exercise the rebase strategy's per-commit
/// replay loop, and distinct authors to prove each replayed commit keeps
/// its own authorship rather than collapsing to whoever clicked merge.
/// Returns `(main_sha, first_feature_sha, second_feature_sha)`.
async fn init_mirror_with_multi_commit_feature(git_dir: &Path) -> (String, String, String) {
    init_bare(git_dir).await;
    let main_sha = commit_file(git_dir, "hello\n", "", None, "initial", TEST).await;
    git(git_dir, &["update-ref", "refs/heads/main", &main_sha]).await;
    let alice = ("Alice", "alice@example.com");
    let f1_sha = commit_file(git_dir, "hello\nalice\n", "", Some(&main_sha), "alice's commit", alice).await;
    let bob = ("Bob", "bob@example.com");
    let f2_sha = commit_file(git_dir, "hello\nalice\nbob\n", "", Some(&f1_sha), "bob's commit", bob).await;
    git(git_dir, &["update-ref", "refs/heads/feature", &f2_sha]).await;
    (main_sha, f1_sha, f2_sha)
}

#[tokio::test]
async fn diff_returns_the_commits_and_the_diff_between_branches() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let git_dir = init_repo_with_branches(dir.path()).await;
    let mr = MergeRequestMeta {
        number: 1,
        source_repo: target.uid.clone(),
        source_branch: "feature".to_string(),
        target_branch: "main".to_string(),
        ..Default::default()
    };

    let d = diff(&ctx, &target, &git_dir, &mr, NO_CAP).await.unwrap();
    assert_eq!(d.commits.len(), 1);
    assert_eq!(d.commits[0].subject, "add world");
    assert!(d.diff.contains("world"), "{}", d.diff);
}

/// The merge request page renders `diff` for anyone who can read the repo:
/// past `max_bytes` it gets a prefix and the flag, not the whole patch.
#[tokio::test]
async fn diff_stops_at_max_bytes_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let git_dir = init_repo_with_branches(dir.path()).await;
    let mr = MergeRequestMeta {
        number: 1,
        source_repo: target.uid.clone(),
        source_branch: "feature".to_string(),
        target_branch: "main".to_string(),
        ..Default::default()
    };

    let whole = diff(&ctx, &target, &git_dir, &mr, NO_CAP).await.unwrap();
    assert!(!whole.truncated);
    let capped = diff(&ctx, &target, &git_dir, &mr, 16).await.unwrap();
    assert!(capped.truncated);
    assert!(capped.diff.len() <= 16, "{}", capped.diff);
    assert!(whole.diff.starts_with(&capped.diff));
}

/// A cross-fork merge request whose fork has no such branch — the fork was
/// deleted, or never pushed it. Renders as an empty diff rather than
/// failing: this is a read view, and a 500 there hides the merge request's
/// own title, description and discussion behind a data problem the reader
/// can do nothing about.
#[tokio::test]
async fn diff_is_empty_when_the_forks_branch_doesnt_exist() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let git_dir = init_repo_with_branches(dir.path()).await;
    // `AppContext::open_mirror` creates an empty bare repo on demand for
    // a uid it's never seen — this fork has no `feature` branch at all.
    let fork_uid = Uid::from("team/fork".to_string());
    let mr = MergeRequestMeta {
        number: 1,
        source_repo: fork_uid,
        source_branch: "feature".to_string(),
        target_branch: "main".to_string(),
        ..Default::default()
    };
    let d = diff(&ctx, &target, &git_dir, &mr, NO_CAP).await.unwrap();
    assert!(d.diff.is_empty());
    assert!(d.commits.is_empty());
}

#[tokio::test]
async fn a_merge_is_refused_as_not_a_branch_once_the_fork_deleted_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let fork_uid = Uid::from("team/fork".to_string());
    gitquarry_test_support::repo_config(ctx.backend().as_ref(), &ctx.cipher, &fork_uid, "team/fork").await;
    let _ = ctx
        .remote_for_uid(&fork_uid)
        .put_manifest(&Manifest::default(), None)
        .await
        .unwrap();
    let mr = MergeRequestMeta {
        number: 1,
        source_repo: fork_uid,
        source_branch: "feature".to_string(),
        target_branch: "main".to_string(),
        status: MrStatus::Open,
        ..Default::default()
    };
    let _ = merge_requests::put_merge_request(ctx.backend().as_ref(), &ctx.cipher, &target.uid, &mr, None)
        .await
        .unwrap();

    let err = preview_merge(&ctx, &target, 1, &MergeStrategy::Merge, Locale::En)
        .await
        .err()
        .expect("nothing to merge");
    let refusal = err
        .downcast_ref::<Rejection>()
        .unwrap_or_else(|| panic!("not a refusal: {err:#}"));
    assert_eq!(refusal.kind(), RejectionKind::Blocked, "{err:#}");
    assert!(err.to_string().contains("'feature' isn't a branch"), "{err:#}");
}

/// A dry run only reads, so one must not queue behind a clone or a page.
#[tokio::test]
async fn a_merge_preview_does_not_wait_for_who_is_reading_the_repo() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("a.txt", "a\n")], "first").await;
    git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("b.txt", "b\n")], "second").await;
    work.push(&target, "refs/heads/main").await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    let mr = create(&ctx, &target, new, Locale::En).await.unwrap();

    let _reader = ctx.open_mirror_read(&target).await.unwrap();
    let preview = preview_merge(&ctx, &target, mr.number, &MergeStrategy::Merge, Locale::En);
    let preview = tokio::time::timeout(Duration::from_secs(20), preview)
        .await
        .expect("the preview waited for the reader");
    assert!(matches!(preview.unwrap(), MergePreview::Clean { .. }));
}

#[tokio::test]
async fn diff_supports_a_cross_fork_mr() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let target_git_dir = init_repo_with_branches(dir.path()).await;

    // A separate fork repo (distinct uid), its mirror pre-placed exactly
    // where `AppContext::open_mirror` would put it — same technique
    // `domain::release::tests::generate_source_archives_...` uses — with
    // a manifest that matches, so `sync_bare_repo_from_s3`'s ref
    // reconciliation keeps the branch instead of deleting it as "not in
    // the manifest".
    let fork_uid = Uid::from("team/fork".to_string());
    let fork_git_dir = ctx.mirrors_root.join(fork_uid.as_str());
    init_bare(&fork_git_dir).await;
    // Seed the fork with the target's history first — a real fork
    // starts as a full copy of its upstream (`Remote::copy_contents_to`), so
    // its new commit always has a common ancestor with the target;
    // without this, `git diff base...head` has no merge base at all.
    git(
        &fork_git_dir,
        &[
            "fetch",
            "--no-tags",
            "--end-of-options",
            target_git_dir.to_str().unwrap(),
            "refs/heads/main:refs/heads/main",
        ],
    )
    .await;
    let main_sha = git(&fork_git_dir, &["rev-parse", "refs/heads/main"]).await;

    let fork_sha = commit_file(
        &fork_git_dir,
        "hello\nfrom the fork\n",
        "",
        Some(&main_sha),
        "fork commit",
        TEST,
    )
    .await;
    git(&fork_git_dir, &["update-ref", "refs/heads/feature", &fork_sha]).await;

    gitquarry_test_support::repo_config(ctx.backend().as_ref(), &ctx.cipher, &fork_uid, "team/fork").await;
    let fork_remote = ctx.remote_for_uid(&fork_uid);
    let mut fork_manifest = Manifest::default();
    fork_manifest.refs.insert("refs/heads/feature".to_string(), fork_sha);
    let _ = fork_remote.put_manifest(&fork_manifest, None).await.unwrap();

    let mr = MergeRequestMeta {
        number: 1,
        source_repo: fork_uid,
        source_branch: "feature".to_string(),
        target_branch: "main".to_string(),
        ..Default::default()
    };

    let d = diff(&ctx, &target, &target_git_dir, &mr, NO_CAP).await.unwrap();
    assert_eq!(d.commits.len(), 1);
    assert_eq!(d.commits[0].subject, "fork commit");
    assert!(d.diff.contains("from the fork"), "{}", d.diff);
}

#[tokio::test]
async fn create_rejects_a_cross_repo_mr_when_source_isnt_a_fork_of_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;

    // An unrelated repo (never forked from `target`) with its own
    // matching branch — `create` must still refuse it as an MR source.
    let other_uid = Uid::from("team/other".to_string());
    let other_remote = ctx.remote_for_uid(&other_uid);
    let mut other_manifest = Manifest::default();
    other_manifest
        .refs
        .insert("refs/heads/feature".to_string(), "b".repeat(40));
    let _ = other_remote.put_manifest(&other_manifest, None).await.unwrap();
    let _ = gitquarry_core::storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        other_uid.as_str(),
        &gitquarry_core::storage::entities::RepoConfig::default(),
        None,
        &ctx.cipher,
    )
    .await
    .unwrap();

    let new = NewMergeRequest {
        source_repo: &other_uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    assert!(create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.is_err());
}

/// Places `target`'s mirror exactly where `AppContext::open_mirror`
/// would put it (`mirrors_root/<uid>`) — `merge` opens its own mirror,
/// unlike `diff`'s tests which pass one in — with a manifest that
/// matches, so `sync_bare_repo_from_s3`'s ref reconciliation keeps both
/// branches instead of deleting them as "not in the manifest". Returns
/// `(main_sha, feature_sha)`.
async fn init_target_mirror(ctx: &AppContext, target: &ResolvedRepo, conflicting: bool) -> (String, String) {
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let (main_sha, feature_sha) = if conflicting {
        init_mirror_with_conflicting_branches(&git_dir).await
    } else {
        init_mirror_with_branches(&git_dir).await
    };
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/main".to_string(), main_sha.clone());
    manifest
        .refs
        .insert("refs/heads/feature".to_string(), feature_sha.clone());
    let _ = target.remote.put_manifest(&manifest, None).await.unwrap();
    (main_sha, feature_sha)
}

/// A merged merge request whose source branch was deleted afterwards — the
/// merge form's own "delete branch" checkbox does exactly that — must still
/// render. `diff` resolves the head by *branch name* for a same-repo MR, so
/// once the branch is gone every `git diff base...head` behind the merge
/// request page failed, and the page 500'd.
#[tokio::test]
async fn diff_survives_a_source_branch_deleted_after_the_merge() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();

    // What `delete_branch=1` on the merge form does.
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    git(&git_dir, &["branch", "-D", "feature"]).await;
    let (mut manifest, etag) = target.remote.get_manifest().await.unwrap();
    manifest.refs.remove("refs/heads/feature");
    let _ = target.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    let d = diff(&ctx, &target, &git_dir, &mr, NO_CAP)
        .await
        .expect("a merged merge request must still render after its branch is deleted");
    // The merge commit preserves what the merge request landed, so the diff
    // is still the real thing rather than a blank stand-in.
    assert!(d.diff.contains("f.txt"), "{}", d.diff);
}

/// The far commoner half of the same problem: merged, and the branch kept.
/// `diff` compared the target branch against the source, and after the
/// merge the source is an ancestor of the target -- so `base...head` was
/// empty and every merged merge request rendered as having changed
/// nothing. The merge commit is what actually holds what it landed.
#[tokio::test]
async fn diff_shows_what_a_merge_landed_when_the_branch_outlives_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();

    // No `delete_branch=1` this time: `refs/heads/feature` is still there,
    // pointing at a commit the target now contains.
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    let merge_sha = mr.merge_commit_sha.as_deref().expect("merged");
    let subject = git(&git_dir, &["log", "-1", "--format=%s", merge_sha]).await;
    assert_eq!(subject, "Merge merge request !1 from feature");
    // What a sync does, and what makes this the production case: the local
    // mirror's target branch catches up to the merge. Until it does, the
    // merge base is still the pre-merge tip and the stale comparison looks
    // fine -- which is exactly why this went unnoticed.
    let merge_sha = mr.merge_commit_sha.clone().expect("merged");
    git(&git_dir, &["update-ref", "refs/heads/main", &merge_sha]).await;
    let d = diff(&ctx, &target, &git_dir, &mr, NO_CAP).await.unwrap();
    assert!(
        d.diff.contains("f.txt"),
        "a merged merge request showed no changes at all: {:?}",
        d.diff
    );
    assert!(!d.commits.is_empty(), "and no commits either");
}

/// The last-resort case: closed *without* merging, and the branch deleted
/// afterwards. Nothing survives to reconstruct a diff from, so the page
/// renders with an empty one rather than failing — a closed merge request's
/// title, description and discussion are still worth reading.
#[tokio::test]
async fn diff_is_empty_rather_than_an_error_when_nothing_survives() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    let _ = close(&ctx, &target, 1, None, gitquarry_i18n::Locale::Es).await.unwrap();

    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    git(&git_dir, &["branch", "-D", "feature"]).await;

    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    let d = diff(&ctx, &target, &git_dir, &mr, NO_CAP).await.unwrap();
    assert!(d.diff.is_empty());
    assert!(d.commits.is_empty());
}

/// Fast-forward lands the author's own commits untouched: no new object is
/// created, so the target branch ends up pointing at the exact sha the
/// source branch already had. That is the whole reason the strategy exists
/// — a commit the server builds can only ever carry the server's own
/// signature, never the author's.
#[tokio::test]
async fn fast_forward_moves_the_branch_without_creating_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let (_main_sha, feature_sha) = init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    let outcome = merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::FastForward,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();

    match outcome {
        MergeOutcome::Merged(sha) => assert_eq!(sha, feature_sha, "a new commit was created"),
        MergeOutcome::Conflict(paths) => panic!("fast-forward can't conflict, got: {paths:?}"),
    }
    let (manifest, _etag) = target.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&feature_sha));
}

/// Once the branches diverge there is no pointer move that expresses the
/// merge, so this refuses with a message naming the other three strategies
/// rather than quietly building the commit it promised not to.
#[tokio::test]
async fn fast_forward_refuses_a_diverged_branch() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    // The conflicting fixture's two branches each carry their own commit,
    // so neither is an ancestor of the other.
    init_target_mirror(&ctx, &target, true).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    let err = match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::FastForward,
        gitquarry_i18n::Locale::En,
    )
    .await
    {
        Err(e) => e.to_string(),
        Ok(_) => panic!("a diverged branch must not fast-forward"),
    };
    assert!(err.contains("diverged"), "{err}");
}

/// The probe the merge form disables its own option from.
#[tokio::test]
async fn fast_forwardable_tracks_whether_the_branches_diverged() {
    for (conflicting, expected) in [(false, true), (true, false)] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let target = test_target(&ctx).await;
        init_target_mirror(&ctx, &target, conflicting).await;
        let new = NewMergeRequest {
            source_repo: &target.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "t",
            description: "d",
            author: "alice",
        };
        create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
        let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
        let git_dir = ctx.mirrors_root.join(target.uid.as_str());

        let can = fast_forwardable(&ctx, &target, &git_dir, &mr).await.unwrap();
        assert_eq!(can, expected, "conflicting={conflicting}");
    }
}

/// The merge commit the server builds carries the *instance's* signature —
/// never the merger's, whose private key the bucket has no business
/// holding. The author stays whoever merged; the committer becomes the
/// instance, because git matches an SSH signature against the
/// allowed-signers principal for the committer address.
#[tokio::test]
async fn a_merge_commit_is_signed_by_the_instance_and_authored_by_the_merger() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    let sha = match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Merged(sha) => sha,
        MergeOutcome::Conflict(paths) => panic!("expected a clean merge, got {paths:?}"),
    };

    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let raw = git(&git_dir, &["cat-file", "commit", &sha]).await;

    assert!(raw.contains("author bob "), "{raw}");
    assert!(
        raw.contains(&format!(
            "committer {} <{}>",
            gitquarry_core::git::signing::INSTANCE_NAME,
            gitquarry_core::git::signing::INSTANCE_EMAIL
        )),
        "{raw}"
    );
    assert!(raw.contains("-----BEGIN SSH SIGNATURE-----"), "{raw}");
}

/// End to end, the part every earlier piece exists for: git itself grades
/// the merge commit's signature as good (which only happens once the mirror
/// carries this instance's allowed-signers file), and the verification path
/// reports *who* — the instance, not the account that pressed merge.
#[tokio::test]
async fn a_merge_commit_reads_back_as_signed_by_the_instance() {
    use gitquarry_core::domain::commit_signature::{CommitSigner, verified_signer};

    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    let sha = match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Merged(sha) => sha,
        MergeOutcome::Conflict(paths) => panic!("expected a clean merge, got {paths:?}"),
    };

    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let mut found = gitquarry_core::git::browse::log(&git_dir, &sha, 1, None).await.unwrap();
    gitquarry_core::git::browse::mark_signed(&git_dir, &mut found)
        .await
        .unwrap();
    let info = found.into_iter().next().unwrap();
    assert_eq!(
        info.signature_status, 'U',
        "the merge commit came out without a gpgsig header at all"
    );

    let signer = verified_signer(
        &ctx.backend(),
        &ctx.cipher,
        &git_dir,
        &sha,
        info.signature_status,
        &info.author_email,
    )
    .await
    .unwrap();
    assert_eq!(signer, Some(CommitSigner::Instance));
}

#[tokio::test]
async fn merge_rejects_a_nonexistent_number() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    assert!(
        merge(
            &ctx,
            &target,
            999,
            "bob",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::Es
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn merge_rejects_a_mr_thats_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    let _ = close(&ctx, &target, 1, None, gitquarry_i18n::Locale::Es).await.unwrap();

    assert!(
        merge(
            &ctx,
            &target,
            1,
            "bob",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::Es
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn merge_succeeds_cleanly_and_updates_the_manifest_and_mr_status() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let (main_sha, _feature_sha) = init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    let merge_sha = match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Merged(sha) => sha,
        MergeOutcome::Conflict(paths) => panic!("expected a clean merge, got conflicts: {paths:?}"),
    };
    assert_ne!(merge_sha, main_sha);

    let (manifest, _etag) = target.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&merge_sha));

    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    assert_eq!(mr.status, MrStatus::Merged);
    assert_eq!(mr.merge_commit_sha, Some(merge_sha));
    assert_eq!(mr.merged_by, Some("bob".to_string()));
    assert!(mr.merged_at.is_some());

    // Merging an already-merged MR is rejected, same as any other
    // non-`Open` transition.
    assert!(
        merge(
            &ctx,
            &target,
            1,
            "bob",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::Es
        )
        .await
        .is_err()
    );
}

/// An edit saved while the merge was landing used to leave the MR open for
/// good, with its commit already on the target branch (#854).
#[tokio::test]
async fn a_merge_is_recorded_over_an_edit_saved_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let calm = Arc::new(ctx(dir.path()));
    let target = test_target(&calm).await;
    init_target_mirror(&calm, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&calm, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    let editor = Arc::clone(&calm);
    let edit = async move {
        let (backend, uid) = (editor.backend(), Uid::from("team/proj".to_string()));
        let (mr, etag) = merge_requests::get_merge_request(backend.as_ref(), &editor.cipher, &uid, 1)
            .await
            .unwrap();
        let edited = MergeRequestMeta {
            title: "Add a better widget".to_string(),
            ..mr.unwrap()
        };
        let cas =
            merge_requests::put_merge_request(backend.as_ref(), &editor.cipher, &uid, &edited, etag.as_deref()).await;
        assert_eq!(cas.unwrap(), Cas::Ok);
    };
    let bucket = Arc::new(Interrupted::new(
        Arc::clone(&calm.backend),
        Before::Put,
        "repos/team/proj/merges/1.json",
        edit,
    ));
    let raced = AppContext {
        backend: Arc::clone(&bucket) as _,
        ..ctx(dir.path())
    };
    let outcome = merge(
        &raced,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    assert!(bucket.happened().await);
    let MergeOutcome::Merged(merge_sha) = outcome else {
        panic!("expected a clean merge");
    };

    let mr = get(&calm, &target, 1).await.unwrap().unwrap();
    assert_eq!(mr.status, MrStatus::Merged);
    assert_eq!(mr.merge_commit_sha, Some(merge_sha));
    assert_eq!(mr.merged_by.as_deref(), Some("bob"));
    assert_eq!(mr.title, "Add a better widget");
}

/// An MR from `feature`, which adds a file named `100644`, into a `main`
/// whose `CODEOWNERS` entry is the `mode type` given, naming `object`.
async fn open_mr_against_codeowners(ctx: &AppContext, target: &ResolvedRepo, entry: &str, object: &str) -> PathBuf {
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    init_bare(&git_dir).await;
    let inner = plumb(&git_dir, &["hash-object", "-w", "--stdin"], object, TEST).await;
    let object = match entry {
        "040000 tree" => plumb(&git_dir, &["mktree"], &format!("100644 blob {inner}\tx\n"), TEST).await,
        _ => inner.clone(),
    };
    let codeowners = format!("{entry} {object}\tCODEOWNERS\n");
    let main_sha = commit_file(&git_dir, "hello\n", &codeowners, None, "initial", TEST).await;
    let added = format!("{codeowners}100644 blob {inner}\t100644\n");
    let feature_sha = commit_file(&git_dir, "hello\n", &added, Some(&main_sha), "add file", TEST).await;
    put_branch(target, "main", &main_sha).await;
    put_branch(target, "feature", &feature_sha).await;
    git(&git_dir, &["update-ref", "refs/heads/main", &main_sha]).await;
    git(&git_dir, &["update-ref", "refs/heads/feature", &feature_sha]).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(ctx, target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    git_dir
}

/// A folder's listing reads as rules of its own: its entry's mode as the
/// pattern, everything after it as owners.
#[tokio::test]
async fn a_folder_named_codeowners_asks_for_no_reviewers() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    open_mr_against_codeowners(&ctx, &target, "040000 tree", "x").await;

    let outcome = merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, MergeOutcome::Merged(_)));
}

#[tokio::test]
async fn an_unreadable_codeowners_stops_the_merge() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let git_dir = open_mr_against_codeowners(&ctx, &target, "100644 blob", "100644 dave\n").await;
    let blob = plumb(&git_dir, &["rev-parse", "main:CODEOWNERS"], "", TEST).await;
    let object = git_dir.join("objects").join(&blob[..2]).join(&blob[2..]);
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, b"damaged").unwrap();

    let merged = merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await;
    assert!(merged.is_err());
    assert_eq!(get(&ctx, &target, 1).await.unwrap().unwrap().status, MrStatus::Open);
}

/// Merging `feature` into a `main` with the given `CODEOWNERS` is refused with
/// a message that has `reason`, and leaves the merge request open.
async fn assert_codeowners_blocks_merge(entry: &str, content: &str, reason: &str) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    open_mr_against_codeowners(&ctx, &target, entry, content).await;

    let merged = merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await;
    let Err(error) = merged else {
        panic!("merged past a CODEOWNERS that wasn't read");
    };
    assert_eq!(Rejection::of(&error).map(Rejection::kind), Some(RejectionKind::Blocked));
    assert!(error.to_string().contains(reason), "{error}");
    assert_eq!(get(&ctx, &target, 1).await.unwrap().unwrap().status, MrStatus::Open);
}

/// git stores the target's path as the symlink's content, which parses as a
/// rule with no owners.
#[tokio::test]
async fn a_symlinked_codeowners_stops_the_merge() {
    assert_codeowners_blocks_merge("120000 blob", "docs/OWNERS", "is a symlink").await;
}

#[tokio::test]
async fn an_oversize_codeowners_stops_the_merge() {
    let content = "# filler\n".repeat(400 * 1024);
    assert_codeowners_blocks_merge("100644 blob", &content, "is over 3 MiB").await;
}

/// None of the rules is for a path the merge request touches: over the limit
/// they aren't matched at all, so nothing can say nobody is required.
#[tokio::test]
async fn a_codeowners_over_ten_thousand_rules_stops_the_merge() {
    let content = "docs/ @dave\n".repeat(10_001);
    assert_codeowners_blocks_merge("100644 blob", &content, "has over 10000 rules").await;
}

/// Comments and lines naming nobody are no rules. The first rule is the one
/// that decides, so all of them were looked at.
#[tokio::test]
async fn a_codeowners_of_exactly_ten_thousand_rules_is_honoured() {
    let content = format!("# owners\nvendor/\n100644 @dave\n{}", "docs/ @carol\n".repeat(9_999));
    assert_codeowners_blocks_merge("100644 blob", &content, "missing approval from: dave").await;
}

/// The longest pattern that fits: whoever can push it must not be able to
/// take the server down with the next merge.
#[tokio::test]
async fn a_codeowners_of_nothing_but_double_stars_does_not_stop_the_server() {
    let content = format!("{}100644 @dave\n", "**/".repeat(1_000_000));
    assert_codeowners_blocks_merge("100644 blob", &content, "dave").await;
}

/// Merges `feature` into `main` with a stand-in tracker configured and
/// returns the merged notification it received, if any. `default_branch` is
/// the manifest's `head`; the push is fire-and-forget (`tokio::spawn`), so
/// this polls for it instead of asserting right after `merge` returns.
async fn merged_notification(
    default_branch: &str,
    close_issues_on: gitquarry_core::storage::entities::CloseIssuesOn,
) -> (Uid, Option<gitquarry_wire::tracker::MergeRequestMergedNotification>) {
    use axum::Json;
    use axum::extract::State;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Option<gitquarry_wire::tracker::MergeRequestMergedNotification>>>);

    async fn handler(
        State(captured): State<Captured>,
        Json(notification): Json<gitquarry_wire::tracker::MergeRequestMergedNotification>,
    ) -> axum::http::StatusCode {
        *captured.0.lock().unwrap() = Some(notification);
        axum::http::StatusCode::OK
    }

    let captured = Captured::default();
    let app = axum::Router::new()
        .route("/_internal/tracker/merge-request-merged", axum::routing::post(handler))
        .with_state(captured.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let ctx = AppContext {
        tracker: Some(gitquarry_core::app::TrackerLink {
            base_url: format!("http://{addr}"),
            internal_token: "unused".to_string(),
            http: reqwest::Client::new(),
        }),
        ..ctx(dir.path())
    };
    let target = test_target(&ctx).await;
    let (main_sha, _) = init_target_mirror(&ctx, &target, false).await;
    put_branch(&target, default_branch, &main_sha).await;
    let (mut manifest, etag) = target.remote.get_manifest().await.unwrap();
    manifest.head = Some(format!("refs/heads/{default_branch}"));
    let _ = target.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    let _ = gitquarry_core::domain::repo::set_close_issues_on(&ctx, &target, close_issues_on)
        .await
        .unwrap();
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "Closes: #7",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::En).await.unwrap();

    merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if let Some(notification) = captured.0.lock().unwrap().clone() {
            return (target.uid, Some(notification));
        }
        if std::time::Instant::now() >= deadline {
            return (target.uid, None);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// `merge`'s own half of the tracker binary split
/// (`docs/tracker-binary-split-concept.md`): with `ctx.tracker` configured,
/// a merge into the default branch pushes `POST
/// /_internal/tracker/merge-request-merged` carrying the MR's own
/// title/description — `gitquarry-tracker`'s own
/// `close_referenced_by_merge_request` (tested against that payload shape
/// directly in its own crate) is what actually parses the "closes #N"
/// keyword on the receiving end.
#[tokio::test]
async fn merge_into_the_default_branch_pushes_a_notification_to_a_configured_tracker() {
    let (uid, notification) =
        merged_notification("main", gitquarry_core::storage::entities::CloseIssuesOn::DefaultBranch).await;
    let notification = notification.expect("merge never pushed a notification to the configured tracker");
    assert_eq!(notification.repo_uid, uid);
    assert_eq!(notification.mr_number, 1);
    assert_eq!(notification.actor, "bob");
    assert_eq!(notification.title, "Add widget");
    assert_eq!(notification.description, "Closes: #7");
}

/// kb #168: by default only a merge into the default branch closes the
/// issues an MR names, so a merge into any other branch tells tracker
/// nothing.
#[tokio::test]
async fn merge_into_another_branch_closes_nothing_by_default() {
    let (_, notification) = merged_notification(
        "release",
        gitquarry_core::storage::entities::CloseIssuesOn::DefaultBranch,
    )
    .await;
    assert!(notification.is_none());
}

#[tokio::test]
async fn merge_into_another_branch_closes_issues_with_any_branch() {
    let (_, notification) =
        merged_notification("release", gitquarry_core::storage::entities::CloseIssuesOn::AnyBranch).await;
    assert_eq!(
        notification.expect("any_branch must still notify").description,
        "Closes: #7"
    );
}

#[tokio::test]
async fn a_tracker_that_is_down_fails_neither_opening_nor_editing_a_merge_request() {
    let dir = tempfile::tempdir().unwrap();
    // Bound and dropped, so nothing answers on it.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ctx = AppContext {
        tracker: Some(gitquarry_core::app::TrackerLink {
            base_url: format!("http://127.0.0.1:{port}"),
            internal_token: "unused".to_string(),
            http: reqwest::Client::new(),
        }),
        ..ctx(dir.path())
    };
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget for #1",
        description: "d",
        author: "alice",
    };
    let mr = create(&ctx, &target, new, Locale::En).await.unwrap();
    let edit = MrMetadataEdit {
        title: "Add widget",
        description: "for #2",
        labels_csv: "",
        assignees_csv: "",
        reviewers_csv: "",
        milestone: None,
    };
    let cas = edit_metadata(&ctx, &target, mr.number, edit, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);
    let stored = get(&ctx, &target, mr.number).await.unwrap().unwrap();
    assert_eq!(stored.description, "for #2");
}

/// A merge lands code on the target branch exactly like a real push does —
/// but never goes through `mirror::hook::run_pre_receive_hook`, the only
/// other place `RepoConfig::last_push` used to get stamped. Without its own
/// call, the home page's "updated X ago" would silently never move for a
/// repo whose only activity is merged MRs.
#[tokio::test]
async fn merging_into_the_default_branch_stamps_last_push() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let (main_sha, _feature_sha) = init_mirror_with_branches(&git_dir).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/main".to_string(), main_sha.clone());
    manifest
        .refs
        .insert("refs/heads/feature".to_string(), _feature_sha.clone());
    manifest.head = Some("refs/heads/main".to_string());
    let _ = target.remote.put_manifest(&manifest, None).await.unwrap();

    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    let (before, _etag) = target.remote.get_repo_config().await.unwrap();
    assert_eq!(before.last_push, None);

    merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();

    let (after, _etag) = target.remote.get_repo_config().await.unwrap();
    assert!(after.last_push.is_some());
    // The merge commit plus whatever `init_mirror_with_branches` gave
    // `feature` of its own — not pinned to an exact count, just "counted
    // something real".
    assert!(after.last_push_commits.unwrap_or(0) >= 1);
    assert_eq!(after.last_push_branch, Some("main".to_string()));
}

/// Same merge as above, but into a branch that isn't the repo's default —
/// it still counts as activity, same as a push to that branch would.
#[tokio::test]
async fn merging_into_a_non_default_branch_stamps_last_push_too() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let (main_sha, _feature_sha) = init_mirror_with_branches(&git_dir).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/main".to_string(), main_sha.clone());
    manifest
        .refs
        .insert("refs/heads/feature".to_string(), _feature_sha.clone());
    // Default branch is `main`; this MR merges into a different one.
    manifest.head = Some("refs/heads/main".to_string());
    manifest.refs.insert("refs/heads/release".to_string(), main_sha.clone());
    let _ = target.remote.put_manifest(&manifest, None).await.unwrap();

    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "release",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();

    let (after, _etag) = target.remote.get_repo_config().await.unwrap();
    assert!(after.last_push.is_some());
    assert_eq!(after.last_push_branch, Some("release".to_string()));
}

#[tokio::test]
async fn merge_rejects_until_a_required_reviewer_approves() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    reviewer(&ctx, &target, "carol").await;
    init_target_mirror(&ctx, &target, false).await;

    let (mut config, etag) = target.remote.get_repo_config().await.unwrap();
    config.required_reviewers.insert("carol".to_string());
    let _ = gitquarry_core::storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        target.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::En).await.unwrap();

    assert!(
        merge(
            &ctx,
            &target,
            1,
            "bob",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::En
        )
        .await
        .is_err()
    );

    review_current_head(&ctx, &target, 1, "carol", ReviewVerdict::Approved, "")
        .await
        .unwrap();

    assert!(matches!(
        merge(
            &ctx,
            &target,
            1,
            "bob",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::En
        )
        .await
        .unwrap(),
        MergeOutcome::Merged(_)
    ));
}

/// The attack an unbound approval allowed: get the required approval on
/// harmless code, force-push something else over the branch, merge. The
/// approval is of the old head, so it must stop counting; a new approval of
/// the new head counts again.
#[tokio::test]
async fn an_approval_stops_counting_once_the_source_is_force_pushed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    reviewer(&ctx, &target, "carol").await;
    let (main_sha, _feature_sha) = init_target_mirror(&ctx, &target, false).await;

    let (mut config, etag) = target.remote.get_repo_config().await.unwrap();
    config.required_reviewers.insert("carol".to_string());
    let _ = gitquarry_core::storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        target.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::En).await.unwrap();
    review_current_head(&ctx, &target, 1, "carol", ReviewVerdict::Approved, "")
        .await
        .unwrap();

    // Not a descendant of the approved commit: a rewrite, not a follow-up.
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let rewritten = commit_file(
        &git_dir,
        "hello\nsomething else\n",
        "",
        Some(&main_sha),
        "rewrite",
        TEST,
    )
    .await;
    git(&git_dir, &["update-ref", "refs/heads/feature", &rewritten]).await;
    put_branch(&target, "feature", &rewritten).await;

    match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await
    {
        Err(e) => assert!(e.to_string().contains("carol"), "{e}"),
        Ok(_) => panic!("an approval of the old head let the rewritten branch merge"),
    }

    review_current_head(&ctx, &target, 1, "carol", ReviewVerdict::Approved, "")
        .await
        .unwrap();
    match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Merged(sha) => {
            assert!(
                gitquarry_core::git::is_ancestor(&git_dir, &rewritten, &sha)
                    .await
                    .unwrap()
            );
        }
        MergeOutcome::Conflict(paths) => panic!("unexpected conflict: {paths:?}"),
    }
}

#[tokio::test]
async fn merge_never_requires_the_prs_own_author_to_approve_themselves() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;

    let (mut config, etag) = target.remote.get_repo_config().await.unwrap();
    // The MR's own author -- structurally can never self-approve
    // (`add_review` blocks it), so this must never block the merge.
    config.required_reviewers.insert("alice".to_string());
    let _ = gitquarry_core::storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        target.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::En).await.unwrap();

    assert!(matches!(
        merge(
            &ctx,
            &target,
            1,
            "bob",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::En
        )
        .await
        .unwrap(),
        MergeOutcome::Merged(_)
    ));
}

#[tokio::test]
async fn merge_rejects_until_the_codeowner_of_a_touched_path_approves() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    reviewer(&ctx, &target, "dave").await;
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let (main_sha, feature_sha) = init_mirror_with_branches_and_codeowners(&git_dir).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/main".to_string(), main_sha);
    manifest.refs.insert("refs/heads/feature".to_string(), feature_sha);
    let _ = target.remote.put_manifest(&manifest, None).await.unwrap();

    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::En).await.unwrap();

    // No `RepoConfig::required_reviewers` at all -- purely CODEOWNERS
    // (`f.txt @dave`) naming a required approver for the one path this MR
    // touches.
    match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await
    {
        Err(e) => assert!(e.to_string().contains("dave"), "{e}"),
        Ok(_) => panic!("expected the merge to be rejected for missing dave's approval"),
    }

    review_current_head(&ctx, &target, 1, "dave", ReviewVerdict::Approved, "")
        .await
        .unwrap();

    assert!(matches!(
        merge(
            &ctx,
            &target,
            1,
            "bob",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::En
        )
        .await
        .unwrap(),
        MergeOutcome::Merged(_)
    ));
}

/// `feature` into `main`, whose `CODEOWNERS` requires dave, on a public repo:
/// anyone with an account can review it.
async fn open_mr_requiring_dave(ctx: &AppContext, target: &ResolvedRepo) {
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let (main_sha, feature_sha) = init_mirror_with_branches_and_codeowners(&git_dir).await;
    put_branch(target, "main", &main_sha).await;
    put_branch(target, "feature", &feature_sha).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(ctx, target, new, gitquarry_i18n::Locale::En).await.unwrap();
}

/// Why merge request 1 can't be merged now.
async fn merge_refusal(ctx: &AppContext, target: &ResolvedRepo) -> String {
    let merged = merge(ctx, target, 1, "bob", MergeStrategy::Merge, gitquarry_i18n::Locale::En).await;
    let error = merged.err().expect("the merge is refused");
    assert_eq!(Rejection::of(&error).map(Rejection::kind), Some(RejectionKind::Blocked));
    assert_eq!(get(ctx, target, 1).await.unwrap().unwrap().status, MrStatus::Open);
    error.to_string()
}

#[tokio::test]
async fn a_codeowners_approval_counts_only_while_its_author_holds_a_grant() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    gitquarry_test_support::account(&ctx, "dave", None).await;
    open_mr_requiring_dave(&ctx, &target).await;
    review_current_head(&ctx, &target, 1, "dave", ReviewVerdict::Approved, "")
        .await
        .unwrap();

    let refusal = merge_refusal(&ctx, &target).await;
    assert!(refusal.contains("missing approval from: dave"), "{refusal}");
    assert!(refusal.contains("don't count: dave"), "{refusal}");

    set_grant(&ctx, &target, "dave", Some(Permission::Reporter)).await;
    set_grant(&ctx, &target, "dave", None).await;
    merge_refusal(&ctx, &target).await;

    set_grant(&ctx, &target, "dave", Some(Permission::Reporter)).await;
    let merged = merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(matches!(merged.unwrap(), MergeOutcome::Merged(_)));
}

/// Neither one asked for in the repo's settings nor one `CODEOWNERS` names.
#[tokio::test]
async fn a_guests_approval_satisfies_no_required_review() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    reviewer(&ctx, &target, "carol").await;
    let _ = repo::set_required_reviewers(&ctx, &target, "carol", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    set_grant(&ctx, &target, "carol", Some(Permission::Guest)).await;
    gitquarry_test_support::account(&ctx, "dave", None).await;
    set_grant(&ctx, &target, "dave", Some(Permission::Guest)).await;
    open_mr_requiring_dave(&ctx, &target).await;

    let refusal = merge_refusal(&ctx, &target).await;
    assert!(refusal.contains("on this repo: carol ("), "{refusal}");
    assert!(refusal.contains("on this repo: dave ("), "{refusal}");
    for name in ["carol", "dave"] {
        review_current_head(&ctx, &target, 1, name, ReviewVerdict::Approved, "")
            .await
            .unwrap();
    }

    let refusal = merge_refusal(&ctx, &target).await;
    assert!(refusal.contains("missing approval from: carol, dave"), "{refusal}");
    assert!(refusal.contains("don't count: dave"), "{refusal}");

    for name in ["carol", "dave"] {
        set_grant(&ctx, &target, name, Some(Permission::Reporter)).await;
    }
    let merged = merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(matches!(merged.unwrap(), MergeOutcome::Merged(_)));
}

#[tokio::test]
async fn a_configured_reviewer_who_lost_the_grant_no_longer_satisfies_the_requirement() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    reviewer(&ctx, &target, "carol").await;
    let _ = repo::set_required_reviewers(&ctx, &target, "carol", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::En).await.unwrap();
    review_current_head(&ctx, &target, 1, "carol", ReviewVerdict::Approved, "")
        .await
        .unwrap();
    set_grant(&ctx, &target, "carol", None).await;

    let refusal = merge_refusal(&ctx, &target).await;
    assert!(
        refusal.contains("without access granted on this repo: carol"),
        "{refusal}"
    );
    assert!(!refusal.contains("don't count"), "carol is named twice: {refusal}");
}

/// Nobody can wait those approvals out, so the refusal says which they are,
/// and that the way out is the file, not the repo's settings.
#[tokio::test]
async fn a_code_owner_without_a_grant_is_pointed_out_until_granted() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    reviewer(&ctx, &target, "carol").await;
    gitquarry_test_support::account(&ctx, "dave", None).await;
    let content = "100644 @carol @dave @nobody @acme/team @alice\n";
    open_mr_against_codeowners(&ctx, &target, "100644 blob", content).await;

    let refusal = merge_refusal(&ctx, &target).await;
    assert!(
        refusal.contains("missing approval from: acme/team, carol, dave, nobody"),
        "{refusal}"
    );
    // The same for an account without a grant and for no account at all.
    assert!(
        refusal.contains("CODEOWNERS on 'main'") && refusal.contains("on this repo: acme/team, dave, nobody ("),
        "{refusal}"
    );
    assert!(!refusal.contains("repo's settings"), "{refusal}");

    set_grant(&ctx, &target, "dave", Some(Permission::Reporter)).await;
    let refusal = merge_refusal(&ctx, &target).await;
    assert!(refusal.contains("on this repo: acme/team, nobody ("), "{refusal}");
}

/// The review only stores a username, and a freed one can be taken again.
#[tokio::test]
async fn an_approval_does_not_count_for_a_new_account_under_a_deleted_ones_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    reviewer(&ctx, &target, "dave").await;
    open_mr_requiring_dave(&ctx, &target).await;
    review_current_head(&ctx, &target, 1, "dave", ReviewVerdict::Approved, "")
        .await
        .unwrap();

    user::delete(&ctx, "dave").await.unwrap();
    merge_refusal(&ctx, &target).await;
    reviewer(&ctx, &target, "dave").await;
    let refusal = merge_refusal(&ctx, &target).await;
    assert!(refusal.contains("missing approval from: dave"), "{refusal}");

    review_current_head(&ctx, &target, 1, "dave", ReviewVerdict::Approved, "")
        .await
        .unwrap();
    let merged = merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(matches!(merged.unwrap(), MergeOutcome::Merged(_)));
}

/// Reviews stored before they recorded the account are only known by name.
#[tokio::test]
async fn an_approval_that_names_no_account_counts_for_whoever_has_the_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    reviewer(&ctx, &target, "dave").await;
    open_mr_requiring_dave(&ctx, &target).await;
    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    let head = source_head(&ctx, &target, &mr).await.unwrap();
    let old = review_on("dave", ReviewVerdict::Approved, head.as_deref());
    gitquarry_core::storage::merge_requests::add_mr_review(ctx.backend().as_ref(), &ctx.cipher, &target.uid, 1, &old)
        .await
        .unwrap();

    let merged = merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(matches!(merged.unwrap(), MergeOutcome::Merged(_)));
}

/// The read-only probe the merge-request page renders its conflict notice
/// from: same verdict `merge` reaches, without writing anything or needing
/// merge permission — the reader seeing "this won't merge" is usually not
/// the person who can merge it.
#[tokio::test]
async fn conflicts_reports_the_same_paths_a_merge_attempt_would() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, true).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    let mirror = ctx.open_mirror(&target).await.unwrap();

    let paths = conflicts(&ctx, &target, &mirror.path, &mr).await.unwrap();
    assert_eq!(paths, Some(vec!["f.txt".to_string()]));
}

/// A merge request that merges cleanly reports no conflicts at all, so the
/// notice never shows on a healthy MR.
#[tokio::test]
async fn conflicts_is_none_when_the_branches_merge_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    let mirror = ctx.open_mirror(&target).await.unwrap();

    assert_eq!(conflicts(&ctx, &target, &mirror.path, &mr).await.unwrap(), None);
}

#[tokio::test]
async fn merge_reports_conflicts_without_mutating_anything() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let (main_sha, _feature_sha) = init_target_mirror(&ctx, &target, true).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Conflict(paths) => assert_eq!(paths, vec!["f.txt".to_string()]),
        MergeOutcome::Merged(sha) => panic!("expected a conflict, got a clean merge: {sha}"),
    }

    // Nothing was written: the target branch still points at its
    // pre-merge sha, and the MR is still Open.
    let (manifest, _etag) = target.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&main_sha));
    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    assert_eq!(mr.status, MrStatus::Open);
}

#[tokio::test]
async fn merge_with_squash_strategy_makes_a_single_parent_commit_with_a_combined_message() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let (main_sha, _f1_sha, f2_sha) = init_mirror_with_multi_commit_feature(&git_dir).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/main".to_string(), main_sha.clone());
    manifest.refs.insert("refs/heads/feature".to_string(), f2_sha.clone());
    let _ = target.remote.put_manifest(&manifest, None).await.unwrap();

    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    let squash_sha = match merge(
        &ctx,
        &target,
        1,
        "carol",
        MergeStrategy::Squash,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Merged(sha) => sha,
        MergeOutcome::Conflict(paths) => panic!("expected a clean merge, got conflicts: {paths:?}"),
    };

    // Single parent — the source branch's own commits never became
    // ancestors of the target, only their combined diff did.
    let parents = git(&git_dir, &["log", "-1", "--format=%P", &squash_sha]).await;
    assert_eq!(parents, main_sha);

    let message = git(&git_dir, &["log", "-1", "--format=%B", &squash_sha]).await;
    assert!(message.starts_with("Add widget (!1)\n"), "{message}");
    assert!(message.contains("alice's commit"), "{message}");
    assert!(message.contains("bob's commit"), "{message}");

    let (manifest, _etag) = target.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&squash_sha));
    assert_eq!(get(&ctx, &target, 1).await.unwrap().unwrap().status, MrStatus::Merged);
}

#[tokio::test]
async fn merge_with_rebase_strategy_replays_each_commit_linearly_and_keeps_its_author() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let (main_sha, _f1_sha, f2_sha) = init_mirror_with_multi_commit_feature(&git_dir).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/main".to_string(), main_sha.clone());
    manifest.refs.insert("refs/heads/feature".to_string(), f2_sha.clone());
    let _ = target.remote.put_manifest(&manifest, None).await.unwrap();

    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    let new_tip = match merge(
        &ctx,
        &target,
        1,
        "carol",
        MergeStrategy::Rebase,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Merged(sha) => sha,
        MergeOutcome::Conflict(paths) => panic!("expected a clean merge, got conflicts: {paths:?}"),
    };

    // Two replayed commits, still linear (one parent each), still on top
    // of the target's own pre-merge tip.
    let log = git(&git_dir, &["log", "--format=%an\x1f%ae\x1f%P\x1f%s", &new_tip]).await;
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 3, "{lines:?}"); // bob's replayed commit, alice's replayed commit, the original main commit

    assert!(lines[0].starts_with("Bob\x1fbob@example.com\x1f"), "{}", lines[0]);
    assert!(lines[0].ends_with("bob's commit"), "{}", lines[0]);
    assert!(lines[1].starts_with("Alice\x1falice@example.com\x1f"), "{}", lines[1]);
    assert!(lines[1].ends_with("alice's commit"), "{}", lines[1]);
    // alice's replayed parent is exactly the target's own pre-merge tip.
    let alice_parent = lines[1].split('\x1f').nth(2).unwrap();
    assert_eq!(alice_parent, main_sha);

    let (manifest, _etag) = target.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&new_tip));
    assert_eq!(get(&ctx, &target, 1).await.unwrap().unwrap().status, MrStatus::Merged);
}

#[tokio::test]
async fn mark_merged_externally_records_status_without_touching_git() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();

    mark_merged_externally(&ctx, &target, 1, "deadbeef", Some("carol"))
        .await
        .unwrap();

    let mr = get(&ctx, &target, 1).await.unwrap().unwrap();
    assert_eq!(mr.status, MrStatus::Merged);
    assert_eq!(mr.merge_commit_sha.as_deref(), Some("deadbeef"));
    assert_eq!(mr.merged_by.as_deref(), Some("carol"));
}

#[tokio::test]
async fn mark_merged_externally_is_idempotent_once_already_merged() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::Es).await.unwrap();
    mark_merged_externally(&ctx, &target, 1, "deadbeef", None)
        .await
        .unwrap();

    // Re-observing the same upstream merge on a later sync tick must
    // not error just because it already landed.
    assert!(mark_merged_externally(&ctx, &target, 1, "deadbeef", None).await.is_ok());
}

#[tokio::test]
async fn mark_merged_externally_rejects_a_nonexistent_number() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let refused = mark_merged_externally(&ctx, &target, 999, "deadbeef", None)
        .await
        .unwrap_err();
    assert_eq!(refused.to_string(), "no such merge request: !999");
}

/// Assumes `main`/`feature` already exist on `target` — either via
/// [`put_branch`] (a metadata-only MR, no real mirror) or
/// [`init_target_mirror`] (a real mirror, needed for anything that
/// actually merges).
async fn create_test_mr(ctx: &AppContext, target: &ResolvedRepo) -> MergeRequestMeta {
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(ctx, target, new, gitquarry_i18n::Locale::En).await.unwrap()
}

#[tokio::test]
async fn edit_metadata_rejects_an_unknown_label() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let mr = create_test_mr(&ctx, &target).await;

    let result = edit_metadata(
        &ctx,
        &target,
        mr.number,
        MrMetadataEdit {
            title: "t",
            description: "d",
            labels_csv: "nonexistent",
            assignees_csv: "",
            reviewers_csv: "",
            milestone: None,
        },
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(result.is_err());
}

/// The error `edit_metadata` gives for `assignees`/`reviewers` on a fresh MR.
async fn edit_people_error(ctx: &AppContext, target: &ResolvedRepo, assignees: &str, reviewers: &str) -> String {
    let result = edit_metadata(
        ctx,
        target,
        1,
        MrMetadataEdit {
            title: "t",
            description: "d",
            labels_csv: "",
            assignees_csv: assignees,
            reviewers_csv: reviewers,
            milestone: None,
        },
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await;
    format!("{:#}", result.unwrap_err())
}

async fn mr_with_ungranted_dave() -> (tempfile::TempDir, AppContext, ResolvedRepo) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    gitquarry_test_support::account(&ctx, "dave", None).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let mr = create_test_mr(&ctx, &target).await;
    assert_eq!(mr.number, 1);
    (dir, ctx, target)
}

#[tokio::test]
async fn edit_metadata_answers_alike_for_an_unknown_and_an_ungranted_assignee() {
    let (_dir, ctx, target) = mr_with_ungranted_dave().await;

    let unknown = edit_people_error(&ctx, &target, "nobody", "").await;
    let ungranted = edit_people_error(&ctx, &target, "dave", "").await;
    assert_eq!(unknown.replace("nobody", "X"), ungranted.replace("dave", "X"));
    assert!(!unknown.contains("no such user"), "{unknown}");
}

#[tokio::test]
async fn edit_metadata_answers_alike_for_an_unknown_and_an_ungranted_reviewer() {
    let (_dir, ctx, target) = mr_with_ungranted_dave().await;

    let unknown = edit_people_error(&ctx, &target, "", "nobody").await;
    let ungranted = edit_people_error(&ctx, &target, "", "dave").await;
    assert_eq!(unknown.replace("nobody", "X"), ungranted.replace("dave", "X"));
    assert!(!unknown.contains("no such user"), "{unknown}");
}

#[tokio::test]
async fn edit_metadata_updates_labels_assignees_and_reviewers() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    seed_label(&ctx, &target, "bug", "#d73a4a").await;
    gitquarry_test_support::account(&ctx, "bob", None).await;
    gitquarry_test_support::account(&ctx, "carol", None).await;
    for user in ["bob", "carol"] {
        let _ = gitquarry_core::domain::repo::set_permission(
            &ctx,
            &target.uid,
            user,
            Some(gitquarry_core::auth::entities::Permission::Reporter),
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap();
    }
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let mr = create_test_mr(&ctx, &target).await;

    let cas = edit_metadata(
        &ctx,
        &target,
        mr.number,
        MrMetadataEdit {
            title: "t",
            description: "d",
            labels_csv: "bug",
            assignees_csv: "bob",
            reviewers_csv: "carol",
            milestone: None,
        },
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(cas, Cas::Ok);

    let updated = get(&ctx, &target, mr.number).await.unwrap().unwrap();
    assert_eq!(updated.labels, vec!["bug".to_string()]);
    assert_eq!(updated.assignees, vec!["bob".to_string()]);
    assert_eq!(updated.requested_reviewers, vec!["carol".to_string()]);
}

#[tokio::test]
async fn mark_draft_then_mark_ready_roundtrips_and_rejects_wrong_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let mr = create_test_mr(&ctx, &target).await;
    assert!(!mr.is_draft);

    // Can't mark ready an MR that's already not a draft.
    assert!(
        mark_ready(&ctx, &target, mr.number, gitquarry_i18n::Locale::En)
            .await
            .is_err()
    );

    assert_eq!(
        mark_draft(&ctx, &target, mr.number, gitquarry_i18n::Locale::En)
            .await
            .unwrap(),
        Cas::Ok
    );
    assert!(get(&ctx, &target, mr.number).await.unwrap().unwrap().is_draft);

    // Can't mark draft an MR that's already a draft.
    assert!(
        mark_draft(&ctx, &target, mr.number, gitquarry_i18n::Locale::En)
            .await
            .is_err()
    );

    assert_eq!(
        mark_ready(&ctx, &target, mr.number, gitquarry_i18n::Locale::En)
            .await
            .unwrap(),
        Cas::Ok
    );
    assert!(!get(&ctx, &target, mr.number).await.unwrap().unwrap().is_draft);
}

#[tokio::test]
async fn merge_rejects_a_draft_mr() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    let mr = create_test_mr(&ctx, &target).await;
    let _ = mark_draft(&ctx, &target, mr.number, gitquarry_i18n::Locale::En)
        .await
        .unwrap();

    assert!(
        merge(
            &ctx,
            &target,
            mr.number,
            "bob",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::En
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn merge_rejects_a_mr_with_pending_changes_requested() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    reviewer(&ctx, &target, "bob").await;
    let mr = create_test_mr(&ctx, &target).await;
    review_current_head(
        &ctx,
        &target,
        mr.number,
        "bob",
        ReviewVerdict::ChangesRequested,
        "please fix this",
    )
    .await
    .unwrap();

    assert!(
        merge(
            &ctx,
            &target,
            mr.number,
            "carol",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::En
        )
        .await
        .is_err()
    );

    // A later approval from the same reviewer supersedes their own
    // rejection (only the latest verdict per reviewer counts), unblocking
    // the merge.
    review_current_head(
        &ctx,
        &target,
        mr.number,
        "bob",
        ReviewVerdict::Approved,
        "actually fine",
    )
    .await
    .unwrap();
    assert!(
        merge(
            &ctx,
            &target,
            mr.number,
            "carol",
            MergeStrategy::Merge,
            gitquarry_i18n::Locale::En
        )
        .await
        .is_ok()
    );
}

/// Anyone can review a public repo, so a stranger could otherwise keep a merge
/// request from ever landing, as could a reviewer whose access was revoked.
#[tokio::test]
async fn a_change_request_blocks_only_while_its_author_has_access() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    init_target_mirror(&ctx, &target, false).await;
    reviewer(&ctx, &target, "carol").await;
    gitquarry_test_support::account(&ctx, "mallory", None).await;
    let mr = create_test_mr(&ctx, &target).await;
    gitquarry_test_support::user(&ctx, "root", true).await;
    for author in ["carol", "mallory"] {
        review_current_head(&ctx, &target, mr.number, author, ReviewVerdict::ChangesRequested, "no")
            .await
            .unwrap();
    }

    let refusal = merge_refusal(&ctx, &target).await;
    assert!(refusal.contains("unresolved requested changes"), "{refusal}");

    set_grant(&ctx, &target, "carol", None).await;
    let default = async |permission| {
        let _ = user::set_repo_perm(&ctx, "carol", "*", permission, gitquarry_i18n::Locale::En)
            .await
            .unwrap();
    };
    default(Some(Permission::Reporter)).await;
    merge_refusal(&ctx, &target).await;

    default(None).await;
    review_current_head(&ctx, &target, mr.number, "root", ReviewVerdict::ChangesRequested, "no")
        .await
        .unwrap();
    merge_refusal(&ctx, &target).await;

    review_current_head(&ctx, &target, mr.number, "root", ReviewVerdict::Commented, "")
        .await
        .unwrap();
    let merged = merge(
        &ctx,
        &target,
        mr.number,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(matches!(merged.unwrap(), MergeOutcome::Merged(_)));
}

#[tokio::test]
async fn edit_comment_updates_the_body_but_rejects_a_non_author() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await;
    let bob = gitquarry_test_support::account(&ctx, "bob", None).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let mr = create_test_mr(&ctx, &target).await;
    add_comment(&ctx, &target, mr.number, "alice", "first", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let (comment_id, _) = &list_comments(&ctx, &target, mr.number).await.unwrap()[0];

    assert!(
        edit_comment(
            &ctx,
            &target,
            mr.number,
            comment_id,
            &bob,
            "hijacked",
            gitquarry_i18n::Locale::En,
        )
        .await
        .is_err()
    );

    assert_eq!(
        edit_comment(
            &ctx,
            &target,
            mr.number,
            comment_id,
            &alice,
            "edited",
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap(),
        Cas::Ok
    );
    let comments = list_comments(&ctx, &target, mr.number).await.unwrap();
    assert_eq!(comments[0].1.body, "edited");

    let locale = gitquarry_i18n::Locale::En;
    let missing = edit_comment(&ctx, &target, mr.number, "gone", &alice, "x", locale)
        .await
        .unwrap_err();
    assert_eq!(
        missing.to_string(),
        format!("comment gone not found on MR !{}", mr.number)
    );
}

#[tokio::test]
async fn delete_comment_removes_it_but_rejects_a_non_author() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await;
    let bob = gitquarry_test_support::account(&ctx, "bob", None).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let mr = create_test_mr(&ctx, &target).await;
    add_comment(&ctx, &target, mr.number, "alice", "first", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let (comment_id, _) = &list_comments(&ctx, &target, mr.number).await.unwrap()[0];

    assert!(
        delete_comment(
            &ctx,
            &target,
            mr.number,
            comment_id,
            &bob,
            false,
            gitquarry_i18n::Locale::En,
        )
        .await
        .is_err()
    );

    delete_comment(
        &ctx,
        &target,
        mr.number,
        comment_id,
        &alice,
        false,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert!(list_comments(&ctx, &target, mr.number).await.unwrap().is_empty());
}

#[tokio::test]
async fn delete_comment_allows_a_moderator_to_remove_someone_elses() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let bob = gitquarry_test_support::account(&ctx, "bob", None).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let mr = create_test_mr(&ctx, &target).await;
    add_comment(&ctx, &target, mr.number, "alice", "first", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let (comment_id, _) = &list_comments(&ctx, &target, mr.number).await.unwrap()[0];

    // Not the author, but the caller vouches `bob` is Developer+ on the repo.
    delete_comment(
        &ctx,
        &target,
        mr.number,
        comment_id,
        &bob,
        true,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert!(list_comments(&ctx, &target, mr.number).await.unwrap().is_empty());
}

/// `feature`'s tip carries a subject and a body, so a submit that leaves
/// both fields blank has something to fall back to.
async fn init_target_mirror_with_a_message(git_dir: &Path, subject: &str, body: &str) -> String {
    let (main_sha, _feature_sha) = init_mirror_with_branches(git_dir).await;
    let message = if body.is_empty() {
        subject.to_string()
    } else {
        format!("{subject}\n\n{body}")
    };
    let tip = commit_file(git_dir, "tip\n", "", Some(&main_sha), &message, TEST).await;
    git(git_dir, &["update-ref", "refs/heads/feature", &tip]).await;
    tip
}

async fn target_with_message(ctx: &AppContext, target: &ResolvedRepo, subject: &str, body: &str) {
    let git_dir = ctx.mirrors_root.join(target.uid.as_str());
    let tip = init_target_mirror_with_a_message(&git_dir, subject, body).await;
    let mut manifest = Manifest::default();
    let main_sha = git(&git_dir, &["rev-parse", "refs/heads/main"]).await;
    manifest.refs.insert("refs/heads/main".to_string(), main_sha);
    manifest.refs.insert("refs/heads/feature".to_string(), tip);
    let _ = target.remote.put_manifest(&manifest, None).await.unwrap();
}

#[tokio::test]
async fn create_falls_back_to_the_tip_commits_subject_and_body() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    target_with_message(
        &ctx,
        &target,
        "add the widget",
        "Because the old one broke.\nSecond line.",
    )
    .await;

    let mr = create(
        &ctx,
        &target,
        NewMergeRequest {
            source_repo: &target.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "",
            description: "",
            author: "alice",
        },
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    assert_eq!(mr.title, "add the widget");
    assert_eq!(mr.description, "Because the old one broke.\nSecond line.");
}

/// Only the blank field is filled in — a submitted title still wins.
#[tokio::test]
async fn create_keeps_whatever_the_submitter_actually_typed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    target_with_message(&ctx, &target, "add the widget", "commit body").await;

    let mr = create(
        &ctx,
        &target,
        NewMergeRequest {
            source_repo: &target.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "my own title",
            description: "",
            author: "alice",
        },
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    assert_eq!(mr.title, "my own title");
    assert_eq!(mr.description, "commit body");
}

/// A tip commit with no body leaves the description empty — an empty
/// description is an ordinary MR, unlike an empty title.
#[tokio::test]
async fn create_leaves_the_description_empty_when_the_commit_has_no_body() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    target_with_message(&ctx, &target, "just a subject", "").await;

    let mr = create(
        &ctx,
        &target,
        NewMergeRequest {
            source_repo: &target.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "",
            description: "",
            author: "alice",
        },
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    assert_eq!(mr.title, "just a subject");
    assert_eq!(mr.description, "");
}

/// Every bus event `ctx` emits from now on, in order.
fn record_events(ctx: &AppContext) -> std::sync::Arc<std::sync::Mutex<Vec<RepoEvent>>> {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = std::sync::Arc::clone(&seen);
    ctx.events
        .register(std::sync::Arc::new(move |event| sink.lock().unwrap().push(event)));
    seen
}

#[tokio::test]
async fn closing_and_reopening_emit_their_events_and_draft_toggles_emit_none() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;
    let seen = record_events(&ctx);

    let _ = close(&ctx, &target, 1, None, gitquarry_i18n::Locale::En).await.unwrap();
    let _ = reopen(&ctx, &target, 1, None, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let _ = mark_draft(&ctx, &target, 1, gitquarry_i18n::Locale::En).await.unwrap();
    let _ = mark_ready(&ctx, &target, 1, gitquarry_i18n::Locale::En).await.unwrap();

    let actions: Vec<MergeRequestAction> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|event| match event {
            RepoEvent::MergeRequest { number: 1, action, .. } => action.clone(),
            other => panic!("unexpected event {other:?}"),
        })
        .collect();
    assert!(
        matches!(
            actions.as_slice(),
            [MergeRequestAction::Closed, MergeRequestAction::Reopened]
        ),
        "{actions:?}"
    );
}

#[tokio::test]
async fn opening_a_merge_request_names_its_author_as_the_actor() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let seen = record_events(&ctx);
    create_mr_authored_by_alice(&ctx, &target).await;

    let seen = seen.lock().unwrap();
    assert!(
        matches!(
            seen.as_slice(),
            [RepoEvent::MergeRequest { number: 1, action: MergeRequestAction::Opened, actor: Some(actor), .. }]
                if actor == "alice"
        ),
        "{seen:?}"
    );
}

#[tokio::test]
async fn comments_and_reviews_emit_events_naming_their_author() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;
    let seen = record_events(&ctx);

    add_comment(&ctx, &target, 1, "bob", "hi", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let anchor = CommentAnchor {
        path: "src/lib.rs".to_string(),
        line: 3,
        side: DiffSide::New,
    };
    add_line_comment(&ctx, &target, 1, "carol", "here", anchor, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    review_current_head(&ctx, &target, 1, "bob", ReviewVerdict::ChangesRequested, "no")
        .await
        .unwrap();
    assert!(
        add_comment(&ctx, &target, 9, "bob", "lost", gitquarry_i18n::Locale::En)
            .await
            .is_err()
    );

    let seen = seen.lock().unwrap();
    assert!(
        matches!(
            seen.as_slice(),
            [
                RepoEvent::MergeRequestComment { number: 1, author: a, .. },
                RepoEvent::MergeRequestComment { number: 1, author: b, .. },
                RepoEvent::MergeRequestReview { number: 1, author: c, verdict: ReviewVerdict::ChangesRequested, .. },
            ] if a == "bob" && b == "carol" && c == "bob"
        ),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_merge_recorded_from_upstream_emits_merged_once_without_an_actor() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;
    let seen = record_events(&ctx);

    let sha = "c".repeat(40);
    mark_merged_externally(&ctx, &target, 1, &sha, Some("octocat"))
        .await
        .unwrap();
    mark_merged_externally(&ctx, &target, 1, &sha, Some("octocat"))
        .await
        .unwrap();

    let seen = seen.lock().unwrap();
    assert!(
        matches!(
            seen.as_slice(),
            [RepoEvent::MergeRequest {
                number: 1,
                action: MergeRequestAction::Merged,
                actor: None,
                ..
            }]
        ),
        "{seen:?}"
    );
}

#[tokio::test]
async fn closing_reopening_and_editing_name_who_acted_not_the_author() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    create_mr_authored_by_alice(&ctx, &target).await;
    let seen = record_events(&ctx);

    let _ = close(&ctx, &target, 1, Some("bob"), gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let _ = reopen(&ctx, &target, 1, Some("carol"), gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let edit = MrMetadataEdit {
        title: "t2",
        description: "d",
        labels_csv: "",
        assignees_csv: "",
        reviewers_csv: "",
        milestone: None,
    };
    let _ = edit_metadata(&ctx, &target, 1, edit, "dave", gitquarry_i18n::Locale::En)
        .await
        .unwrap();

    let head = "b".repeat(40);
    let seen = seen.lock().unwrap();
    let actors: Vec<(&MergeRequestAction, Option<&str>)> = seen
        .iter()
        .map(|event| match event {
            RepoEvent::MergeRequest {
                number: 1,
                action,
                actor,
                head_sha,
                merge_commit_sha: None,
                ..
            } if head_sha.as_deref() == Some(head.as_str()) => (action, actor.as_deref()),
            other => panic!("unexpected event {other:?}"),
        })
        .collect();
    assert!(
        matches!(
            actors.as_slice(),
            [
                (MergeRequestAction::Closed, Some("bob")),
                (MergeRequestAction::Reopened, Some("carol")),
                (MergeRequestAction::Updated, Some("dave")),
            ]
        ),
        "{actors:?}"
    );
}

#[tokio::test]
async fn opening_carries_the_source_head_and_merging_the_merge_commit() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    let (main_sha, feature_sha) = init_target_mirror(&ctx, &target, false).await;
    let seen = record_events(&ctx);
    let new = NewMergeRequest {
        source_repo: &target.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    create(&ctx, &target, new, gitquarry_i18n::Locale::En).await.unwrap();
    let merge_sha = match merge(
        &ctx,
        &target,
        1,
        "bob",
        MergeStrategy::Merge,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap()
    {
        MergeOutcome::Merged(sha) => sha,
        MergeOutcome::Conflict(paths) => panic!("expected a clean merge, got {paths:?}"),
    };

    let seen = seen.lock().unwrap();
    let [
        RepoEvent::MergeRequest {
            action: MergeRequestAction::Opened,
            head_sha: opened_head,
            merge_commit_sha: None,
            ..
        },
        RepoEvent::Push {
            refs: pushed,
            pusher: Some(pusher),
            ..
        },
        RepoEvent::MergeRequest {
            action: MergeRequestAction::Merged,
            actor: Some(merger),
            head_sha: merged_head,
            merge_commit_sha: Some(merged_as),
            ..
        },
    ] = seen.as_slice()
    else {
        panic!("{seen:?}");
    };
    assert_eq!(opened_head.as_deref(), Some(feature_sha.as_str()));
    assert_eq!(merged_head.as_deref(), Some(feature_sha.as_str()));
    assert_eq!(merger, "bob");
    assert_eq!(merged_as, &merge_sha);
    assert_eq!(pusher, "bob");
    assert!(
        matches!(pushed.as_slice(), [update] if update.refname == "refs/heads/main"
            && update.old.as_deref() == Some(main_sha.as_str())
            && update.new.as_deref() == Some(merge_sha.as_str())),
        "{pushed:?}"
    );
}

/// `is_synced` compares only the manifest's etag against the marker; a
/// manifest whose *contents* changed but whose etag stayed equal can't
/// happen (every write goes through `put_cas`), so the marker test is
/// the whole contract: synced when the marker matches, stale when it
/// doesn't, unsynced when the repo isn't in the bucket yet.
#[tokio::test]
async fn is_synced_compares_the_manifest_etag_alone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let remote = Remote::new(ctx.backend(), "repos/team/proj".to_string(), ctx.cipher.clone());
    let mirror_dir = dir.path().join("mirror");
    std::fs::create_dir_all(&mirror_dir).unwrap();

    // No manifest yet: can't prove anything is current.
    assert!(!mirror::is_synced(&remote, &mirror_dir).await.unwrap());

    let manifest = Manifest {
        refs: [("refs/heads/main".to_string(), "aaa".to_string())].into(),
        head: None,
    };
    let _ = remote.put_manifest(&manifest, None).await.unwrap();
    assert!(!mirror::is_synced(&remote, &mirror_dir).await.unwrap(), "no marker yet");

    let (_, etag) = remote.get_manifest().await.unwrap();
    std::fs::write(mirror_dir.join(".gitquarry-synced-etag"), etag.clone().unwrap()).unwrap();
    assert!(mirror::is_synced(&remote, &mirror_dir).await.unwrap());

    // A push moves the manifest (new etag); the stale marker says nothing.
    let (mut newer, etag) = remote.get_manifest().await.unwrap();
    newer.refs.insert("refs/heads/feature".to_string(), "bbb".to_string());
    let _ = remote.put_manifest(&newer, etag.as_deref()).await.unwrap();
    assert!(!mirror::is_synced(&remote, &mirror_dir).await.unwrap(), "stale marker");
}

#[tokio::test]
async fn edit_metadata_keeps_stored_people_who_lost_their_grant() {
    let (_dir, ctx, target) = mr_with_ungranted_dave().await;
    let grant = async |permission| {
        let _ = gitquarry_core::domain::repo::set_permission(
            &ctx,
            &target.uid,
            "dave",
            permission,
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap();
    };
    let edit = |title, assignees_csv, reviewers_csv| {
        edit_metadata(
            &ctx,
            &target,
            1,
            MrMetadataEdit {
                title,
                description: "d",
                labels_csv: "",
                assignees_csv,
                reviewers_csv,
                milestone: None,
            },
            "alice",
            gitquarry_i18n::Locale::En,
        )
    };
    grant(Some(gitquarry_core::auth::entities::Permission::Reporter)).await;
    let _ = edit("t", "dave", "dave").await.unwrap();
    grant(None).await;

    assert_eq!(edit("renamed", "dave", "dave").await.unwrap(), Cas::Ok);
    assert!(edit("renamed", "dave, nobody", "dave").await.is_err());

    // Holding one role is not holding the other: adding it is a new name.
    let _ = edit("renamed", "dave", "").await.unwrap();
    assert!(edit("renamed", "dave", "dave").await.is_err());
}

/// A comment the bucket keeps is still shown, so its author must not be told
/// it is gone (#861).
#[tokio::test]
async fn a_comment_the_bucket_keeps_is_not_reported_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::undeletable::refusing_deletes(ctx(dir.path()), "repos/");
    let target = test_target(&ctx).await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await;
    put_branch(&target, "main", &"a".repeat(40)).await;
    put_branch(&target, "feature", &"b".repeat(40)).await;
    let mr = create_test_mr(&ctx, &target).await;
    add_comment(&ctx, &target, mr.number, "alice", "first", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let (comment_id, _) = &list_comments(&ctx, &target, mr.number).await.unwrap()[0];

    let deleted = delete_comment(
        &ctx,
        &target,
        mr.number,
        comment_id,
        &alice,
        false,
        gitquarry_i18n::Locale::En,
    )
    .await;

    assert!(deleted.is_err());
    assert_eq!(list_comments(&ctx, &target, mr.number).await.unwrap().len(), 1);
}

/// With a role of their own on the repo, so nothing but the account tells them
/// apart from who was asked to review.
#[tokio::test]
async fn whoever_takes_the_name_of_a_required_reviewer_can_t_approve_in_their_place() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let target = test_target(&ctx).await;
    for name in ["carol", "dave"] {
        reviewer(&ctx, &target, name).await;
    }
    let require = async |names: &str| {
        let (cas, _names) = repo::set_required_reviewers(&ctx, &target, names, Locale::En)
            .await
            .unwrap();
        assert_eq!(cas, Cas::Ok);
    };
    require("carol").await;
    open_mr_requiring_dave(&ctx, &target).await;
    user::delete(&ctx, "carol").await.unwrap();
    reviewer(&ctx, &target, "carol").await;
    for name in ["carol", "dave"] {
        review_current_head(&ctx, &target, 1, name, ReviewVerdict::Approved, "")
            .await
            .unwrap();
    }

    let refusal = merge_refusal(&ctx, &target).await;
    assert!(refusal.contains("missing approval from: carol"), "{refusal}");
    let (config, _etag) = target.remote.get_repo_config().await.unwrap();
    let without = repo::required_reviewers_without_grant(&ctx, &target.uid, &config).await;
    assert_eq!(Vec::from_iter(without.unwrap()), ["carol"]);
    // Changing the rest of the list doesn't accept whoever has the name now.
    require("carol, dave").await;
    merge_refusal(&ctx, &target).await;

    require("dave").await;
    require("carol, dave").await;
    let merged = merge(&ctx, &target, 1, "bob", MergeStrategy::Merge, Locale::En).await;
    assert!(matches!(merged.unwrap(), MergeOutcome::Merged(_)));
}

/// An account that may be the author's can't approve, and one that provably isn't
/// can, and is then asked to like anybody else.
#[tokio::test]
async fn only_an_account_that_is_provably_not_the_author_s_approves() {
    for (created_at, may) in [
        (Some("2020-01-01T00:00:00Z"), false),
        (None, false),
        (Some("2999-01-01T00:00:00Z"), true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let target = test_target(&ctx).await;
        reviewer(&ctx, &target, "dave").await;
        open_mr_requiring_dave(&ctx, &target).await;
        reviewer(&ctx, &target, "alice").await;
        gitquarry_test_support::created_on(&ctx, "alice", created_at).await;
        let _ = repo::set_required_reviewers(&ctx, &target, "alice", Locale::En)
            .await
            .unwrap();
        review_current_head(&ctx, &target, 1, "dave", ReviewVerdict::Approved, "")
            .await
            .unwrap();
        if may {
            let refusal = merge_refusal(&ctx, &target).await;
            assert!(refusal.contains("missing approval from: alice"), "{refusal}");
        }
        let approved = review_current_head(&ctx, &target, 1, "alice", ReviewVerdict::Approved, "").await;
        assert_eq!(approved.is_ok(), may, "{created_at:?}");
        let merged = merge(&ctx, &target, 1, "bob", MergeStrategy::Merge, Locale::En).await;
        assert!(matches!(merged.unwrap(), MergeOutcome::Merged(_)), "{created_at:?}");
    }
}
