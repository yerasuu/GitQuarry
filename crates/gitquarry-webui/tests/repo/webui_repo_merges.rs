//! The merge-request list and detail pages, and the `/_merges/*` mutation
//! targets, driven through `webui::router` the way a browser reaches them.

use axum::Router;
use axum::http::StatusCode;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest, NewReview};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::merge_requests::{CommentAnchor, DiffSide, MergeStrategy, ReviewVerdict};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, Work, git};
use std::sync::Arc;
#[cfg(feature = "tracker")]
use std::sync::atomic::Ordering;
use std::time::Duration;

/// A public `team/proj` whose `feature` branch is one commit ahead of
/// `main`, pushed into the bucket as a real pack so the server's own mirror
/// (and the `git diff`/`git log` the MR page shells) sees real history.
struct Fixture {
    _dir: tempfile::TempDir,
    work: Work,
    ctx: Arc<AppContext>,
    app: Router,
    repo: ResolvedRepo,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    fixture_on(dir, ctx).await
}

async fn fixture_on(dir: tempfile::TempDir, ctx: AppContext) -> Fixture {
    let ctx = Arc::new(AppContext {
        mirror_max_age: Duration::from_secs(1),
        ..ctx
    });
    let repo = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();

    let work = Work::new().await;
    work.commit(&[("f.txt", "hello\n")], "initial").await;
    git(work.path(), &["checkout", "--quiet", "-b", "feature"]).await;
    work.commit(&[("f.txt", "hello\nworld\n")], "add world").await;
    work.push(&repo, "refs/heads/main").await;

    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    Fixture {
        _dir: dir,
        work,
        ctx,
        app,
        repo,
    }
}

async fn open_mr(f: &Fixture) {
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
}

async fn add_user(ctx: &AppContext, username: &str, perm: Option<Permission>) {
    gitquarry_test_support::user(ctx, username, false).await;
    if perm.is_some() {
        let _ = user::set_repo_perm(ctx, username, "team/proj", perm, Locale::En)
            .await
            .unwrap();
    }
}

async fn login(app: &Router, username: &str) -> Session {
    Session::login(app, username).await
}

async fn feature_head(f: &Fixture) -> String {
    git(f.work.path(), &["rev-parse", "refs/heads/feature"]).await
}

async fn detail(f: &Fixture, cookie: Option<&str>) -> String {
    let Page { status, body: html, .. } = Session::get_as(&f.app, "/team/proj?view=merge&number=1", cookie).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    html
}

#[tokio::test]
async fn merges_list_shows_hint_when_empty() {
    let f = fixture().await;
    let Page { status, body: html, .. } = Session::get_as(&f.app, "/team/proj?view=merges", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("no merge requests yet"), "{html}");
}

#[tokio::test]
async fn merges_list_shows_each_mr_linked_by_number() {
    let f = fixture().await;
    open_mr(&f).await;
    let html = Session::get_as(&f.app, "/team/proj?view=merges", None).await.body;
    assert!(html.contains("Add widget"), "{html}");
    assert!(html.contains("view=merge&amp;number=1"), "{html}");
}

#[tokio::test]
async fn a_merge_request_page_writes_its_number_with_a_bang() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "dev", Some(Permission::Developer)).await;
    let dev = login(&f.app, "dev").await;
    let html = dev.get(&f.app, "/team/proj?view=merge&number=1").await.body;
    assert!(html.contains("<h3>!1 Add widget</h3>"), "{html}");
    assert!(html.contains("close merge request !1 "), "{html}");
    assert!(
        html.contains("merge request !1 'Add widget'? this cannot be undone."),
        "{html}"
    );
}

#[tokio::test]
async fn merge_detail_404s_for_a_nonexistent_number() {
    let f = fixture().await;
    let status = Session::get_as(&f.app, "/team/proj?view=merge&number=1", None)
        .await
        .status;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// Needs `gitquarry_tracker::domain::issue` to create the issue `#1` in the
// MR description resolves to — only exercised when `tracker` is on, same as
// `resolve_number_mentions`'s issue-lookup half itself.
#[cfg(feature = "tracker")]
#[tokio::test]
async fn merge_detail_links_hash_to_the_issue_and_bang_to_the_merge_request_of_one_number() {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
    let (tracker_state, link, core_port) = gitquarry_test_support::spawn_tracker(&base).await;
    let f = fixture_on(
        dir,
        AppContext {
            tracker: Some(link),
            ..base
        },
    )
    .await;
    gitquarry_test_support::serve_core_tracker_api(Arc::clone(&f.ctx), core_port).await;
    let ttarget = gitquarry_tracker::state::TrackerTarget {
        uid: f.repo.uid.clone(),
    };
    gitquarry_tracker::domain::issue::create(&tracker_state, &ttarget, "The bug", "b", "alice")
        .await
        .unwrap();
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "fixes #1, follows up !1",
        author: "alice",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();

    let html = detail(&f, None).await;
    assert!(
        html.contains(r#"<a href="/team/proj?view=issue&amp;number=1">#1</a>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<a href="/team/proj?view=merge&amp;number=1">!1</a>"#),
        "{html}"
    );
}

#[cfg(feature = "tracker")]
#[tokio::test]
async fn the_merge_request_forms_show_on_the_issues_they_mention() {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
    let (tracker, link, core_port) = gitquarry_test_support::spawn_tracker(&base).await;
    let f = fixture_on(
        dir,
        AppContext {
            tracker: Some(link),
            ..base
        },
    )
    .await;
    gitquarry_test_support::serve_core_tracker_api(Arc::clone(&f.ctx), core_port).await;
    let target = gitquarry_tracker::state::TrackerTarget {
        uid: f.repo.uid.clone(),
    };
    for title in ["one", "two"] {
        gitquarry_tracker::domain::issue::create(&tracker, &target, title, "b", "alice")
            .await
            .unwrap();
    }
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    add_user(&f.ctx, "bob", Some(Permission::Developer)).await;
    let uid = f.repo.uid.as_str();
    let (alice, bob) = (login(&f.app, "alice").await, login(&f.app, "bob").await);
    let settle = async || {
        let idle = async {
            while f.ctx.shutdown.in_flight().tasks > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), idle).await.unwrap();
    };

    let create = [
        ("repo_uid", uid),
        ("source_branch", "feature"),
        ("target_branch", "main"),
        ("title", "Add widget"),
        ("description", "for #1"),
    ];
    let page = alice.post(&f.app, "/_merges/create/team/proj", &create).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    settle().await;
    let edit = [
        ("repo_uid", uid),
        ("number", "1"),
        ("title", "Add widget for #2"),
        ("description", "for #1"),
    ];
    let page = bob.post(&f.app, "/_merges/edit_metadata/team/proj", &edit).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    settle().await;

    for (issue, actor) in [(1, "alice"), (2, "bob")] {
        for (locale, text) in [
            ("en", "mentioned the task in merge request"),
            ("es", "mencionó la tarea en el merge request"),
        ] {
            let uri = format!("/team/proj?view=issue&number={issue}");
            let html = Session::get_as(&f.app, &uri, Some(&format!("locale={locale}")))
                .await
                .body;
            let row = format!(
                r#"<a href="/_profile/{actor}">{actor}</a></strong> {text} <a href="/team/proj?view=merge&amp;number=1">!1</a>"#
            );
            assert_eq!(html.matches(&row).count(), 1, "{row}: {html}");
            assert_eq!(html.matches(text).count(), 1, "{html}");
        }
    }
}

/// Anyone who can read the repo opens this page, so what it asks the tracker
/// must not grow with the thread or the reviews.
#[cfg(feature = "tracker")]
#[tokio::test]
async fn a_merge_request_page_looks_every_mention_up_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
    let (tracker_state, link, core_port, tracker_calls) = gitquarry_test_support::spawn_counted_tracker(&base).await;
    let f = fixture_on(
        dir,
        AppContext {
            tracker: Some(link),
            ..base
        },
    )
    .await;
    gitquarry_test_support::serve_core_tracker_api(Arc::clone(&f.ctx), core_port).await;
    let target = gitquarry_tracker::state::TrackerTarget {
        uid: f.repo.uid.clone(),
    };
    gitquarry_tracker::domain::issue::create(&tracker_state, &target, "The bug", "b", "alice")
        .await
        .unwrap();
    open_mr(&f).await;
    let comment = async |body: &str| {
        merge_request::add_comment(&f.ctx, &f.repo, 1, "bob", body, Locale::En)
            .await
            .unwrap();
    };
    let calls = async || {
        let before = tracker_calls.load(Ordering::SeqCst);
        let html = detail(&f, None).await;
        (html, tracker_calls.load(Ordering::SeqCst) - before)
    };
    comment("after #1, not #100").await;
    let (_, calls_for_one) = calls().await;

    for n in 1..6 {
        comment(&format!("after #1, not #{}", 100 + n)).await;
        let head = feature_head(&f).await;
        let body = format!("see #1, not #{}", 200 + n);
        let review = NewReview {
            author: "bob",
            verdict: ReviewVerdict::Commented,
            body: &body,
            seen_head: Some(&head),
        };
        merge_request::add_review(&f.ctx, &f.repo, 1, review, Locale::En)
            .await
            .unwrap();
    }
    let (html, calls_for_all) = calls().await;

    assert_eq!(calls_for_all, calls_for_one);
    assert_eq!(html.matches(">#1</a>").count(), 11, "{html}");
    assert!(!html.contains(">#100</a>"), "{html}");
}

#[tokio::test]
async fn merge_detail_shows_close_form_only_for_the_author_or_a_developer() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "alice", None).await;
    add_user(&f.ctx, "bob", None).await;
    add_user(&f.ctx, "carol", Some(Permission::Developer)).await;

    let html = detail(&f, None).await;
    assert!(!html.contains(r#"action="/_merges/close/team/proj""#), "{html}");
    assert!(html.contains("add world"), "{html}");
    assert!(html.contains("no comments yet"), "{html}");
    // Anonymous viewer: no comment form either.
    assert!(!html.contains(r#"action="/_merges/comment/team/proj""#), "{html}");

    let stranger = detail(&f, Some(&login(&f.app, "bob").await.cookie)).await;
    assert!(!stranger.contains(r#"action="/_merges/close/team/proj""#), "{stranger}");
    assert!(
        stranger.contains(r#"action="/_merges/comment/team/proj""#),
        "{stranger}"
    );

    for who in ["alice", "carol"] {
        let html = detail(&f, Some(&login(&f.app, who).await.cookie)).await;
        assert!(html.contains(r#"action="/_merges/close/team/proj""#), "{who}: {html}");
    }
}

#[tokio::test]
async fn merge_detail_shows_existing_comments() {
    let f = fixture().await;
    open_mr(&f).await;
    merge_request::add_comment(&f.ctx, &f.repo, 1, "bob", "looks good to me", Locale::En)
        .await
        .unwrap();

    let html = detail(&f, None).await;
    assert!(html.contains("looks good to me"), "{html}");
    assert!(html.contains("<strong>bob</strong>"), "{html}");
    assert!(!html.contains("no comments yet"), "{html}");
}

#[tokio::test]
async fn a_line_comment_renders_in_the_diff_and_leaves_the_thread_alone() {
    let f = fixture().await;
    open_mr(&f).await;
    // The feature commit adds "world" as f.txt's second line.
    merge_request::add_line_comment(
        &f.ctx,
        &f.repo,
        1,
        "bob",
        "why world?",
        CommentAnchor {
            path: "f.txt".to_string(),
            side: DiffSide::New,
            line: 2,
        },
        Locale::En,
    )
    .await
    .unwrap();

    let html = detail(&f, None).await;
    assert!(html.contains("why world?"), "{html}");
    assert!(html.contains(r#"<tr class="diff-comment">"#), "{html}");
    assert!(html.contains("no comments yet"), "{html}");
}

#[tokio::test]
async fn an_unplaceable_line_comment_falls_back_to_the_thread() {
    let f = fixture().await;
    open_mr(&f).await;
    merge_request::add_line_comment(
        &f.ctx,
        &f.repo,
        1,
        "bob",
        "on a line that moved",
        CommentAnchor {
            path: "gone.txt".to_string(),
            side: DiffSide::New,
            line: 99,
        },
        Locale::En,
    )
    .await
    .unwrap();

    let html = detail(&f, None).await;
    assert!(html.contains("on a line that moved"), "{html}");
    assert!(!html.contains(r#"<tr class="diff-comment">"#), "{html}");
    // The thread entry says where it was meant to hang.
    assert!(html.contains("gone.txt:99"), "{html}");
    assert!(!html.contains("no comments yet"), "{html}");
}

#[tokio::test]
async fn merge_detail_shows_reviews_and_their_collapsed_state() {
    let f = fixture().await;
    open_mr(&f).await;

    let html = detail(&f, None).await;
    assert!(html.contains("no reviews yet"), "{html}");
    // Anonymous viewer: no review form.
    assert!(!html.contains(r#"action="/_merges/review/team/proj""#), "{html}");

    let head = feature_head(&f).await;
    let new = NewReview {
        author: "bob",
        verdict: ReviewVerdict::Approved,
        body: "lgtm",
        seen_head: Some(&head),
    };
    merge_request::add_review(&f.ctx, &f.repo, 1, new, Locale::En)
        .await
        .unwrap();
    let html = detail(&f, None).await;
    assert!(!html.contains("approved by: bob"), "{html}");
    assert!(html.contains("no access granted on this repo"), "{html}");

    add_user(&f.ctx, "bob", Some(Permission::Guest)).await;
    let html = detail(&f, None).await;
    assert!(!html.contains("approved by: bob"), "{html}");
    assert!(html.contains("or only as guest"), "{html}");

    let _ = user::set_repo_perm(&f.ctx, "bob", "team/proj", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    let html = detail(&f, None).await;
    assert!(html.contains("approved by: bob"), "{html}");
    assert!(html.contains("lgtm"), "{html}");
    assert!(!html.contains("no reviews yet"), "{html}");
    assert!(!html.contains("no access granted on this repo"), "{html}");
}

/// The review form sends back the head its page showed, so a review
/// submitted after the branch moved is refused rather than approving code
/// the reviewer never saw.
#[tokio::test]
async fn the_review_form_carries_the_head_it_showed_and_a_stale_one_is_refused() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "bob", None).await;
    let bob = login(&f.app, "bob").await;
    let uid = f.repo.uid.to_string();
    let head = feature_head(&f).await;

    let html = detail(&f, Some(&bob.cookie)).await;
    assert!(html.contains(&format!(r#"name="head_sha" value="{head}""#)), "{html}");

    f.work.commit(&[("f.txt", "hello\nmoved\n")], "move on").await;
    f.work.push(&f.repo, "refs/heads/main").await;
    let page = bob
        .post(
            &f.app,
            "/_merges/review/team/proj",
            &[
                ("repo_uid", &uid),
                ("number", "1"),
                ("verdict", "approved"),
                ("head_sha", &head),
            ],
        )
        .await;
    let flash = page.cookie("gq_flash");
    assert!(flash.contains("changed+since+you+loaded"), "{flash}");
    assert!(detail(&f, None).await.contains("no reviews yet"));
}

/// An approval of a head the branch has since moved on from stays in the
/// thread as history, marked outdated, and drops out of "approved by".
#[tokio::test]
async fn an_approval_of_an_earlier_head_is_shown_as_outdated() {
    let f = fixture().await;
    open_mr(&f).await;
    let head = feature_head(&f).await;
    let new = NewReview {
        author: "bob",
        verdict: ReviewVerdict::Approved,
        body: "lgtm",
        seen_head: Some(&head),
    };
    merge_request::add_review(&f.ctx, &f.repo, 1, new, Locale::En)
        .await
        .unwrap();
    add_user(&f.ctx, "bob", Some(Permission::Reporter)).await;
    let html = detail(&f, None).await;
    assert!(
        html.contains("approved by: bob") && !html.contains("outdated"),
        "{html}"
    );

    f.work.commit(&[("f.txt", "hello\nmoved\n")], "move on").await;
    f.work.push(&f.repo, "refs/heads/main").await;
    let html = detail(&f, None).await;
    assert!(!html.contains("approved by: bob"), "{html}");
    assert!(html.contains("<strong>bob</strong> approved"), "{html}");
    assert!(html.contains("outdated: on an earlier commit of the branch"), "{html}");
    assert!(html.contains(&head[..12]), "{html}");
}

/// A hand-rolled POST can put anything in `verdict`; the worst it may get
/// is a review that says less than intended, never an approval.
#[tokio::test]
async fn an_unrecognized_verdict_falls_back_to_the_neutral_one() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "bob", Some(Permission::Reporter)).await;
    let bob = login(&f.app, "bob").await;
    let uid = f.repo.uid.to_string();
    let head = feature_head(&f).await;

    let page = bob
        .post(
            &f.app,
            "/_merges/review/team/proj",
            &[
                ("repo_uid", &uid),
                ("number", "1"),
                ("verdict", "APPROVED"),
                ("body", "shouting"),
                ("head_sha", &head),
            ],
        )
        .await;
    let status = page.status;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let html = detail(&f, None).await;
    assert!(html.contains("<strong>bob</strong> commented"), "{html}");
    assert!(!html.contains("approved by: bob"), "{html}");

    bob.post(
        &f.app,
        "/_merges/review/team/proj",
        &[
            ("repo_uid", &uid),
            ("number", "1"),
            ("verdict", "approved"),
            ("head_sha", &head),
        ],
    )
    .await;
    assert!(detail(&f, None).await.contains("approved by: bob"));
}

#[tokio::test]
async fn a_review_without_the_sessions_csrf_token_is_rejected() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "bob", None).await;
    let bob = login(&f.app, "bob").await;
    let uid = f.repo.uid.to_string();

    for csrf in ["", "not-the-token"] {
        let forged = Session {
            cookie: bob.cookie.clone(),
            csrf: csrf.to_string(),
        };
        let status = forged
            .post(
                &f.app,
                "/_merges/review/team/proj",
                &[("repo_uid", &uid), ("number", "1"), ("verdict", "approved")],
            )
            .await
            .status;
        assert_eq!(status, StatusCode::BAD_REQUEST, "csrf={csrf:?}");
    }
    assert!(detail(&f, None).await.contains("no reviews yet"));
}

#[tokio::test]
async fn merge_detail_shows_the_merge_button_only_to_a_developer() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "alice", None).await;
    add_user(&f.ctx, "carol", Some(Permission::Developer)).await;

    assert!(!detail(&f, None).await.contains(r#"action="/_merges/merge/team/proj""#));
    // Authoring the MR lets alice close it, not merge it.
    let author = detail(&f, Some(&login(&f.app, "alice").await.cookie)).await;
    assert!(!author.contains(r#"action="/_merges/merge/team/proj""#), "{author}");
    let developer = detail(&f, Some(&login(&f.app, "carol").await.cookie)).await;
    assert!(
        developer.contains(r#"action="/_merges/merge/team/proj""#),
        "{developer}"
    );
}

#[tokio::test]
async fn merge_detail_shows_merge_info_once_merged() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "carol", Some(Permission::Developer)).await;
    merge_request::merge(&f.ctx, &f.repo, 1, "carol", MergeStrategy::Merge, Locale::En)
        .await
        .unwrap();

    let html = detail(&f, Some(&login(&f.app, "carol").await.cookie)).await;
    assert!(html.contains("merged by carol"), "{html}");
    assert!(!html.contains(r#"action="/_merges/merge/team/proj""#), "{html}");
}

#[tokio::test]
async fn merge_detail_shows_labels_assignees_and_requested_reviewers() {
    let f = fixture().await;
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.labels.push(gitquarry_core::storage::entities::Label {
        name: "bug".to_string(),
        color: "#d73a4a".to_string(),
    });
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    add_user(&f.ctx, "bob", Some(Permission::Reporter)).await;
    add_user(&f.ctx, "carol", Some(Permission::Reporter)).await;
    open_mr(&f).await;
    let _ = merge_request::edit_metadata(
        &f.ctx,
        &f.repo,
        1,
        merge_request::MrMetadataEdit {
            title: "Add widget",
            description: "d",
            labels_csv: "bug",
            assignees_csv: "bob",
            reviewers_csv: "carol",
            milestone: None,
        },
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    let html = detail(&f, None).await;
    // The label's per-repo color is inlined on the pill itself.
    assert!(
        html.contains(r##"<span class="decoration" data-label-color="#d73a4a">bug</span>"##),
        "{html}"
    );
    assert!(html.contains("assignees: bob"), "{html}");
    assert!(html.contains("requested reviewers: carol"), "{html}");
}

#[tokio::test]
async fn merge_detail_shows_draft_badge_and_hides_it_once_ready() {
    let f = fixture().await;
    open_mr(&f).await;
    let badge = r#"<span class="badge warn">draft</span>"#;
    let _ = merge_request::mark_draft(&f.ctx, &f.repo, 1, Locale::En).await.unwrap();
    let html = detail(&f, None).await;
    assert!(html.contains(badge), "{html}");

    let _ = merge_request::mark_ready(&f.ctx, &f.repo, 1, Locale::En).await.unwrap();
    let html = detail(&f, None).await;
    assert!(!html.contains(badge), "{html}");
}

/// The bug this guards: an MR page left open across a rename must not have
/// its close/merge/comment/etc. forms resolve to whatever repo now squats
/// the name it last saw — `domain::repo::rename` frees the old name the
/// moment it lands, so it's immediately claimable by an unrelated repo.
#[tokio::test]
async fn a_form_carrying_a_stale_repo_uid_is_refused_once_the_name_is_reclaimed() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "bob", None).await;
    let bob = login(&f.app, "bob").await;
    // What the open page's comment form will resubmit.
    let page = detail(&f, Some(&bob.cookie)).await;
    let stale_uid = page
        .split(r#"name="repo_uid" value=""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap()
        .to_string();
    assert_eq!(stale_uid, f.repo.uid.as_str());

    repo::rename(
        &f.ctx,
        &f.repo,
        "team/proj",
        "team/proj-renamed",
        OwnerRef::User(Uid::from("nobody".to_string())),
        None,
        Locale::En,
    )
    .await
    .unwrap();
    // An unrelated repo claims the name "team/proj" just gave up, with an
    // MR #1 of its own for the stale form to land on.
    let impostor = repo::create(&f.ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(stale_uid, impostor.uid.as_str());
    f.work.push(&impostor, "refs/heads/main").await;
    let new = NewMergeRequest {
        source_repo: &impostor.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Impostor's own",
        description: "",
        author: "mallory",
    };
    merge_request::create(&f.ctx, &impostor, new, Locale::En).await.unwrap();

    let comment = async |uid: &str| {
        bob.post(
            &f.app,
            "/_merges/comment/team/proj",
            &[("repo_uid", uid), ("number", "1"), ("body", "hello")],
        )
        .await
        .status
    };
    assert_eq!(comment(&stale_uid).await, StatusCode::NOT_FOUND);
    assert!(
        merge_request::list_comments(&f.ctx, &impostor, 1)
            .await
            .unwrap()
            .is_empty()
    );

    // The impostor's own current uid still resolves fine -- this isn't a
    // blanket "team/proj" outage, only a rejection of the stale reference.
    assert_eq!(comment(impostor.uid.as_str()).await, StatusCode::SEE_OTHER);
    assert_eq!(
        merge_request::list_comments(&f.ctx, &impostor, 1).await.unwrap().len(),
        1
    );
}

/// An async merge swaps `#mr-actions` with the response body, so a conflict
/// has to come back as an error the toast reads, not as a redirect whose
/// full page would land inside that box.
#[tokio::test]
async fn an_async_merge_that_conflicts_is_an_error_not_a_page() {
    let f = fixture().await;
    git(f.work.path(), &["checkout", "--quiet", "main"]).await;
    f.work.commit(&[("f.txt", "hello\nmars\n")], "add mars").await;
    f.work.push(&f.repo, "refs/heads/main").await;
    open_mr(&f).await;
    add_user(&f.ctx, "carol", Some(Permission::Developer)).await;
    let carol = login(&f.app, "carol").await;

    let fields = [
        ("csrf", carol.csrf.as_str()),
        ("repo_uid", f.repo.uid.as_str()),
        ("number", "1"),
    ];
    let request = axum::http::Request::post("/_merges/merge/team/proj")
        .header(axum::http::header::COOKIE, &carol.cookie)
        .header(axum::http::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(axum::body::Body::from(
            form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields)
                .finish(),
        ))
        .unwrap();
    let response = gitquarry_test_support::send(&f.app, request).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST, "{}", response.body);
    assert!(
        response.body.contains("conflicts with the target branch"),
        "{}",
        response.body
    );
    assert!(response.body.contains("f.txt"), "{}", response.body);
}

#[tokio::test]
async fn the_new_merge_request_form_says_which_branch_is_wrong() {
    let f = fixture().await;
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    let alice = login(&f.app, "alice").await;
    for (source, target, message) in [
        ("feature", "", "the target branch is missing"),
        (" ", "main", "the source branch is missing"),
        ("feature", "a b", "the target branch isn't a valid branch name"),
    ] {
        let fields = [
            ("repo_uid", f.repo.uid.as_str()),
            ("source_branch", source),
            ("target_branch", target),
        ];
        let page = alice.post(&f.app, "/_merges/create/team/proj", &fields).await;
        assert!(page.body.contains(message), "{message}: {}", page.body);
    }
    assert!(merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().is_none());
}

/// The forms take the same texts as `/_api/v1`, so the same limit applies.
#[tokio::test]
async fn every_merge_request_form_refuses_a_text_over_the_limit() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    add_user(&f.ctx, "bob", None).await;
    let alice = login(&f.app, "alice").await;
    let bob = login(&f.app, "bob").await;
    let long = "x".repeat(64 * 1024 + 1);
    let uid = f.repo.uid.as_str();

    let page = alice
        .post(
            &f.app,
            "/_merges/create/team/proj",
            &[
                ("repo_uid", uid),
                ("source_branch", "feature"),
                ("target_branch", "main"),
                ("title", "Too long"),
                ("description", &long),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("text too long"), "no form error");
    assert!(merge_request::get(&f.ctx, &f.repo, 2).await.unwrap().is_none());

    let comment = bob
        .post(
            &f.app,
            "/_merges/comment/team/proj",
            &[("repo_uid", uid), ("number", "1"), ("body", "short")],
        )
        .await;
    assert_eq!(comment.status, StatusCode::SEE_OTHER);
    let comments = merge_request::list_comments(&f.ctx, &f.repo, 1).await.unwrap();
    let comment_id = comments[0].0.clone();

    let refused = [
        (&bob, "/_merges/comment/team/proj", vec![("body", long.as_str())]),
        (
            &bob,
            "/_merges/comment/team/proj",
            vec![("body", long.as_str()), ("anchor_path", "f.txt"), ("anchor_line", "2")],
        ),
        (
            &bob,
            "/_merges/comment_edit/team/proj",
            vec![("body", long.as_str()), ("comment_id", comment_id.as_str())],
        ),
        (&bob, "/_merges/review/team/proj", vec![("body", long.as_str())]),
        (
            &alice,
            "/_merges/edit_metadata/team/proj",
            vec![("title", "Add widget"), ("description", long.as_str())],
        ),
    ];
    for (session, path, mut fields) in refused {
        fields.extend([("repo_uid", uid), ("number", "1")]);
        let response = session.post(&f.app, path, &fields).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{path}");
        assert!(
            response.cookie("gq_flash").contains("too+long"),
            "{path}: {:?}",
            response.headers
        );
    }

    let comments = merge_request::list_comments(&f.ctx, &f.repo, 1).await.unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].1.body, "short");
    assert!(
        merge_request::list_reviews(&f.ctx, &f.repo, 1)
            .await
            .unwrap()
            .is_empty()
    );
    let mr = merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().unwrap();
    assert_eq!(mr.description, "d");
}

/// The list's checkboxes all share `name="numbers"`, so a selection arrives
/// as that key repeated once per row.
#[tokio::test]
async fn bulk_close_applies_to_every_checked_row() {
    use gitquarry_core::storage::merge_requests::MrStatus;
    let f = fixture().await;
    open_mr(&f).await;
    open_mr(&f).await;
    add_user(&f.ctx, "carol", Some(Permission::Developer)).await;
    let carol = login(&f.app, "carol").await;

    let fields = [
        ("repo_uid", f.repo.uid.as_str()),
        ("numbers", "1"),
        ("numbers", "2"),
        ("action", "close"),
    ];
    let response = carol.post(&f.app, "/_merges/bulk/team/proj", &fields).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
    for number in [1, 2] {
        let mr = merge_request::get(&f.ctx, &f.repo, number).await.unwrap().unwrap();
        assert_eq!(mr.status, MrStatus::Closed, "#{number}");
    }
}

#[tokio::test]
async fn the_audit_log_names_a_merge_request_with_a_bang() {
    let f = fixture().await;
    add_user(&f.ctx, "carol", Some(Permission::Developer)).await;
    let carol = login(&f.app, "carol").await;
    let uid = f.repo.uid.as_str();

    let create = [
        ("repo_uid", uid),
        ("source_branch", "feature"),
        ("target_branch", "main"),
        ("title", "Add widget"),
        ("description", "d"),
    ];
    let response = carol.post(&f.app, "/_merges/create/team/proj", &create).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
    for (route, extra) in [
        ("comment", Some(("body", "hello"))),
        ("close", None),
        ("reopen", None),
        ("merge", None),
    ] {
        let fields: Vec<_> = [("repo_uid", uid), ("number", "1")].into_iter().chain(extra).collect();
        let response = carol
            .post(&f.app, &format!("/_merges/{route}/team/proj"), &fields)
            .await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{route}: {}", response.body);
    }

    let entries: Vec<(String, String)> = gitquarry_core::storage::audit::list_recent(&f.ctx.backend(), &f.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action.starts_with("merge_request."))
        .map(|e| (e.action, e.target))
        .collect();
    for action in ["create", "comment", "close", "reopen", "merge"] {
        let entry = (format!("merge_request.{action}"), "team/proj!1".to_string());
        assert!(entries.contains(&entry), "{action}: {entries:?}");
    }
}

/// The form is open to anonymous visitors of a public repo, so whoever pushes
/// the template would otherwise choose how much each of them costs.
#[tokio::test]
async fn an_oversize_merge_request_template_is_left_out_of_the_form() {
    let f = fixture().await;
    let limit = 64 * 1024;
    git(f.work.path(), &["checkout", "--quiet", "main"]).await;
    for (size, offered) in [(limit, true), (limit + 1, false)] {
        let template = format!("TEMPLATE{}", "x".repeat(size - "TEMPLATE".len()));
        f.work
            .commit(&[("MERGE_REQUEST_TEMPLATE.md", &template)], "template")
            .await;
        f.work.push(&f.repo, "refs/heads/main").await;

        let page = Session::get_as(&f.app, "/team/proj?view=new_merge", None).await;
        assert_eq!(page.status, StatusCode::OK);
        assert_eq!(page.body.contains("TEMPLATE"), offered, "{size} bytes of template");
    }
}

/// A branch deleted on the fork leaves its merge request open, and reading it
/// must not depend on fetching that branch.
#[tokio::test]
async fn an_open_merge_request_whose_fork_branch_is_gone_still_renders() {
    let f = fixture().await;
    let fork = repo::create(&f.ctx, "bob/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let (mut config, etag) = fork.remote.get_repo_config().await.unwrap();
    config.forked_from = Some(f.repo.uid.clone());
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        fork.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    f.work.push(&fork, "refs/heads/main").await;
    let new = NewMergeRequest {
        source_repo: &fork.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "d",
        author: "alice",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
    let _ = repo::delete_branch(&fork, "feature", Locale::En).await.unwrap();

    let html = detail(&f, None).await;

    assert!(html.contains("Add widget"), "{html}");
}

/// The merge stands even when the branch can't be deleted, so the page has to
/// say the branch is still there.
#[tokio::test]
async fn merging_says_when_the_source_branch_it_was_asked_to_delete_was_kept() {
    for is_async in [false, true] {
        let f = fixture().await;
        open_mr(&f).await;
        add_user(&f.ctx, "carol", Some(Permission::Developer)).await;
        let carol = login(&f.app, "carol").await;
        // Protected after the page offering the checkbox was rendered.
        let _ = repo::set_protected_branches(&f.ctx, &f.repo, "feature", Locale::En)
            .await
            .unwrap();

        let fields = [
            ("csrf", carol.csrf.as_str()),
            ("repo_uid", f.repo.uid.as_str()),
            ("number", "1"),
            ("delete_branch", "1"),
        ];
        let mut request = axum::http::Request::post("/_merges/merge/team/proj")
            .header(axum::http::header::COOKIE, &carol.cookie)
            .header(axum::http::header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if is_async {
            request = request.header("x-gq-async", "1");
        }
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        let response = gitquarry_test_support::send(&f.app, request.body(axum::body::Body::from(body)).unwrap()).await;

        let shown = if is_async {
            assert_eq!(response.status, StatusCode::OK, "{}", response.body);
            response.body
        } else {
            assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
            let cookie = format!("{}; {}", carol.cookie, response.cookie("gq_flash"));
            detail(&f, Some(&cookie)).await
        };
        assert!(shown.contains("source branch 'feature' was not deleted"), "{shown}");
    }
}

/// One damaged merge request took the whole page down with it (#918).
#[tokio::test]
async fn the_list_warns_of_a_damaged_merge_request_in_the_viewers_language() {
    let f = fixture().await;
    open_mr(&f).await;
    let html = Session::get_as(&f.app, "/team/proj?view=merges", None).await.body;
    assert!(
        !html.contains("merge requests are missing") && !html.contains("a merge request is missing"),
        "{html}"
    );
    let _ = gitquarry_core::storage::merge_requests::merges_collection(&f.repo.uid)
        .put(
            f.ctx.backend().as_ref(),
            &f.ctx.cipher,
            "2",
            &serde_json::json!({ "number": 2, "status": "Archived" }),
            None,
        )
        .await
        .unwrap();

    for (cookie, warning) in [
        (
            "locale=en",
            "a merge request is missing from this page: 1 can't be read",
        ),
        ("locale=es", "falta un merge request en esta página: 1 no se puede leer"),
    ] {
        let page = Session::get_as(&f.app, "/team/proj?view=merges", Some(cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(page.body.contains("Add widget"), "{}", page.body);
        assert!(page.body.contains(warning), "{cookie}: {}", page.body);
    }
}

/// Sets the milestone MR 1 holds, then saves the metadata form as `alice`, its
/// author, sends it when the page has no milestone field.
#[cfg(feature = "tracker")]
#[tokio::test]
async fn saving_metadata_without_a_tracker_keeps_the_milestone() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    let edit = merge_request::MrMetadataEdit {
        title: "Add widget",
        description: "d",
        labels_csv: "",
        assignees_csv: "",
        reviewers_csv: "",
        milestone: Some(3),
    };
    let _ = merge_request::edit_metadata(&f.ctx, &f.repo, 1, edit, "alice", Locale::En)
        .await
        .unwrap();

    let session = login(&f.app, "alice").await;
    let uid = f.repo.uid.to_string();
    let fields = [("number", "1"), ("repo_uid", uid.as_str()), ("title", "Renamed")];
    let page = session.post(&f.app, "/_merges/edit_metadata/team/proj", &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);

    let mr = merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().unwrap();
    assert_eq!((mr.title.as_str(), mr.milestone), ("Renamed", Some(3)));
}

/// The page asks the tracker for milestones and mentions; with it down, the
/// merge request and its edit form must still load, and saving it must keep
/// the milestone.
#[cfg(feature = "tracker")]
#[tokio::test]
async fn a_merge_request_page_loads_with_the_tracker_down() {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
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
        ..base
    };
    let f = fixture_on(dir, ctx).await;
    open_mr(&f).await;
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    let edit = merge_request::MrMetadataEdit {
        title: "Add widget",
        description: "d",
        labels_csv: "",
        assignees_csv: "",
        reviewers_csv: "",
        milestone: Some(3),
    };
    let _ = merge_request::edit_metadata(&f.ctx, &f.repo, 1, edit, "alice", Locale::En)
        .await
        .unwrap();

    let session = login(&f.app, "alice").await;
    let html = detail(&f, Some(&format!("{}; locale=en", session.cookie))).await;
    assert!(html.contains("tracker data is unavailable"), "{html}");
    assert!(html.contains("merging closes no task"), "{html}");
    assert!(html.contains("/_merges/edit_metadata/team/proj"), "{html}");
    assert!(
        html.contains(r#"<input type="hidden" name="milestone" value="3">"#),
        "{html}"
    );
}

/// Browsers submit a textarea's line breaks as CRLF, which counted double
/// against the limit and was stored as sent (#1070).
#[tokio::test]
async fn merge_request_forms_store_line_breaks_as_lf() {
    let f = fixture().await;
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    add_user(&f.ctx, "bob", None).await;
    let alice = login(&f.app, "alice").await;
    let bob = login(&f.app, "bob").await;
    let uid = f.repo.uid.as_str();
    // Exactly the limit with LF, over it with CRLF.
    let typed = "x\r\n".repeat(32 * 1024);
    let stored = "x\n".repeat(32 * 1024);

    let page = alice
        .post(
            &f.app,
            "/_merges/create/team/proj",
            &[
                ("repo_uid", uid),
                ("source_branch", "feature"),
                ("target_branch", "main"),
                ("title", "Lines"),
                ("description", &typed),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let mr = merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().unwrap();
    assert_eq!(mr.description, stored);

    let post = async |session: &Session, path: &str, fields: &[(&str, &str)]| {
        let mut fields = fields.to_vec();
        fields.extend([("repo_uid", uid), ("number", "1")]);
        let response = session.post(&f.app, path, &fields).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{path}: {}", response.body);
    };
    post(
        &alice,
        "/_merges/edit_metadata/team/proj",
        &[("title", "Lines"), ("description", "a\r\nb")],
    )
    .await;
    post(&bob, "/_merges/comment/team/proj", &[("body", "c\r\nd")]).await;
    let comment_id = merge_request::list_comments(&f.ctx, &f.repo, 1).await.unwrap()[0]
        .0
        .clone();

    let mr = merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().unwrap();
    assert_eq!(mr.description, "a\nb");
    let comments = merge_request::list_comments(&f.ctx, &f.repo, 1).await.unwrap();
    assert_eq!(comments[0].1.body, "c\nd");

    post(
        &bob,
        "/_merges/comment_edit/team/proj",
        &[("body", "e\r\nf"), ("comment_id", &comment_id)],
    )
    .await;
    let head = feature_head(&f).await;
    post(
        &bob,
        "/_merges/review/team/proj",
        &[("body", "g\r\nh"), ("head_sha", &head)],
    )
    .await;
    let comments = merge_request::list_comments(&f.ctx, &f.repo, 1).await.unwrap();
    assert_eq!(comments[0].1.body, "e\nf");
    let reviews = merge_request::list_reviews(&f.ctx, &f.repo, 1).await.unwrap();
    assert_eq!(reviews[0].body, "g\nh");
}

/// The edit form sends the description back with every save, so one already
/// over the limit blocked changing anything else (#1070).
#[tokio::test]
async fn saving_metadata_keeps_an_oversize_description_that_was_not_edited() {
    let f = fixture().await;
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    let long = "x\n".repeat(40 * 1024);
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Long",
        description: &long,
        author: "alice",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
    let session = login(&f.app, "alice").await;
    let typed = long.replace('\n', "\r\n");
    let fields = [
        ("number", "1"),
        ("repo_uid", f.repo.uid.as_str()),
        ("title", "Renamed"),
        ("description", typed.as_str()),
    ];

    let page = session.post(&f.app, "/_merges/edit_metadata/team/proj", &fields).await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let mr = merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().unwrap();
    assert_eq!((mr.title.as_str(), mr.description), ("Renamed", long));
}

/// The HTML parser drops a newline right after `<textarea>`, so a description
/// that starts with one lost it on the next save (#1076).
#[tokio::test]
async fn the_edit_form_keeps_a_leading_newline_of_the_description() {
    let f = fixture().await;
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Lead",
        description: "\nfirst",
        author: "alice",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
    let alice = login(&f.app, "alice").await;

    let page = alice.get(&f.app, "/team/proj?view=merge&number=1").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(">\n\nfirst</textarea>"), "{}", page.body);
}

/// The HTML parser drops a newline right after `<textarea>`, so the field
/// showed a comment that starts with one without it (#1077).
#[tokio::test]
async fn the_comment_edit_form_keeps_a_leading_newline_of_the_body() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "bob", None).await;
    merge_request::add_comment(&f.ctx, &f.repo, 1, "bob", "\nfirst", Locale::En)
        .await
        .unwrap();
    let bob = login(&f.app, "bob").await;

    let html = detail(&f, Some(&bob.cookie)).await;

    assert!(html.contains(">\n\nfirst</textarea>"), "{html}");
}

/// The indentation of the first line makes a Markdown code block (#1081).
#[tokio::test]
async fn a_merge_request_comment_keeps_the_indentation_it_starts_with() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "bob", None).await;
    let bob = login(&f.app, "bob").await;
    let post = async |route: &str, fields: &[(&str, &str)]| {
        let to = [("repo_uid", f.repo.uid.as_str()), ("number", "1")];
        let path = format!("/_merges/{route}/team/proj");
        let page = bob.post(&f.app, &path, &[&to[..], fields].concat()).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{route}: {}", page.body);
    };
    let stored = async || merge_request::list_comments(&f.ctx, &f.repo, 1).await.unwrap();
    let typed = ("body", "\r\n    let a;\r\n    let b;\r\n");
    let kept = "    let a;\n    let b;";

    post("comment", &[typed]).await;
    post("comment", &[typed, ("anchor_path", "f.txt"), ("anchor_line", "2")]).await;
    let comments = stored().await;
    assert_eq!(comments.len(), 2);
    assert!(comments.iter().all(|(_, c)| c.body == kept), "{comments:?}");

    let mr = merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().unwrap();
    let head = merge_request::source_head(&f.ctx, &f.repo, &mr).await.unwrap().unwrap();
    post("review", &[typed, ("head_sha", &head)]).await;
    let reviews = merge_request::list_reviews(&f.ctx, &f.repo, 1).await.unwrap();
    assert_eq!(reviews[0].body, kept);

    let id = comments[0].0.as_str();
    post("comment_edit", &[("comment_id", id), ("body", "\tcode\r\n")]).await;
    let comments = stored().await;
    let (_, edited) = comments.iter().find(|(key, _)| key == id).unwrap();
    assert_eq!(edited.body, "\tcode");
}

/// `/_api/v1` refuses one too, and takes a review that is only a verdict.
#[tokio::test]
async fn an_empty_comment_is_refused_but_not_a_review_without_text() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "bob", None).await;
    let bob = login(&f.app, "bob").await;
    let post = async |route: &str, fields: &[(&str, &str)]| {
        let to = [("repo_uid", f.repo.uid.as_str()), ("number", "1")];
        let path = format!("/_merges/{route}/team/proj");
        bob.post(&f.app, &path, &[&to[..], fields].concat()).await
    };
    let stored = async || merge_request::list_comments(&f.ctx, &f.repo, 1).await.unwrap();
    assert_eq!(post("comment", &[("body", "mine")]).await.status, StatusCode::SEE_OTHER);
    let id = stored().await.remove(0).0;

    let empty = ("body", " \r\n\t ");
    for (route, fields) in [
        ("comment", &[empty][..]),
        ("comment", &[empty, ("anchor_path", "f.txt"), ("anchor_line", "2")]),
        ("comment_edit", &[empty, ("comment_id", id.as_str())]),
    ] {
        let page = post(route, fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{route}: {}", page.body);
        let flash = page.cookie("gq_flash");
        assert!(flash.contains("the+comment+is+empty"), "{route}: {flash}");
    }
    let comments = stored().await;
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].1.body, "mine");

    let mr = merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().unwrap();
    let head = merge_request::source_head(&f.ctx, &f.repo, &mr).await.unwrap().unwrap();
    let review = [("verdict", "approved"), ("body", ""), ("head_sha", head.as_str())];
    assert_eq!(post("review", &review).await.status, StatusCode::SEE_OTHER);
    assert_eq!(merge_request::list_reviews(&f.ctx, &f.repo, 1).await.unwrap().len(), 1);
}

/// A row of a table is completed to the width of its header, so a few KiB of
/// Markdown make megabytes of HTML, and anyone who can read the repo may
/// comment as often as they like.
#[tokio::test]
async fn a_thread_of_wide_tables_cannot_grow_the_page_without_bound() {
    let f = fixture().await;
    let bomb = format!("{}\n{}\n{}", "|a".repeat(500), "|-".repeat(500), "|b\n".repeat(500));
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "the **description**",
        author: "alice",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
    let comment = async |body: &str| {
        merge_request::add_comment(&f.ctx, &f.repo, 1, "bob", body, Locale::En)
            .await
            .unwrap();
    };
    comment("the **first** comment").await;
    for _ in 0..12 {
        comment(&bomb).await;
    }
    let head = feature_head(&f).await;
    let review = NewReview {
        author: "bob",
        verdict: ReviewVerdict::Commented,
        body: "the **review**\n<b>",
        seen_head: Some(&head),
    };
    merge_request::add_review(&f.ctx, &f.repo, 1, review, Locale::En)
        .await
        .unwrap();

    let html = detail(&f, None).await;
    assert!(html.len() < 16 * 1024 * 1024, "{} bytes", html.len());
    assert!(html.contains("<td>b</td>"), "no table at all");
    assert!(html.contains("the <strong>description</strong>"));
    assert!(html.contains("the <strong>first</strong> comment"));
    // What isn't rendered keeps its lines, escaped.
    assert!(html.contains("<pre>|a|a"));
    assert!(html.contains("<pre>the **review**\n&lt;b&gt;</pre>"));
}

/// An archived repo is read-only for its merge requests as it is for a push
/// (#1167): every form answers `403`, and the pages offer none of them.
#[tokio::test]
async fn an_archived_repo_takes_no_merge_request_change_and_shows_no_form() {
    use gitquarry_core::storage::merge_requests::MrStatus;
    let f = fixture().await;
    open_mr(&f).await;
    let (comment, _) = merge_request::add_comment(&f.ctx, &f.repo, 1, "carol", "said before", Locale::En)
        .await
        .unwrap();
    add_user(&f.ctx, "carol", Some(Permission::Developer)).await;
    let carol = login(&f.app, "carol").await;
    let head = feature_head(&f).await;
    gitquarry_test_support::set_archived(&f.ctx, &f.repo, true).await;

    let requests: [(&str, Vec<(&str, &str)>); 13] = [
        (
            "create",
            vec![
                ("source_branch", "feature"),
                ("target_branch", "main"),
                ("title", "New"),
            ],
        ),
        ("bulk", vec![("numbers", "1"), ("action", "close")]),
        ("bulk", vec![("numbers", "1"), ("action", "reopen")]),
        ("comment", vec![("number", "1"), ("body", "hi")]),
        (
            "comment_edit",
            vec![("number", "1"), ("comment_id", &comment), ("body", "changed")],
        ),
        ("comment_delete", vec![("number", "1"), ("comment_id", &comment)]),
        (
            "review",
            vec![("number", "1"), ("verdict", "approved"), ("head_sha", &head)],
        ),
        ("edit_metadata", vec![("number", "1"), ("title", "Renamed")]),
        ("mark_draft", vec![("number", "1")]),
        ("mark_ready", vec![("number", "1")]),
        ("close", vec![("number", "1")]),
        ("reopen", vec![("number", "1")]),
        ("merge", vec![("number", "1"), ("strategy", "Merge")]),
    ];
    let mut accepted = Vec::new();
    for (action, mut fields) in requests {
        fields.push(("repo_uid", f.repo.uid.as_str()));
        let page = carol
            .post(&f.app, &format!("/_merges/{action}/team/proj"), &fields)
            .await;
        if page.status != StatusCode::FORBIDDEN {
            accepted.push(format!("{action}: {}", page.status));
            continue;
        }
        assert!(page.body.contains("archived"), "{action}: {}", page.body);
    }
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
    let shown = async |path: &str| carol.get(&f.app, path).await.body;
    for (page, path) in [
        ("list", "/team/proj?view=merges&status=all"),
        ("detail", "/team/proj?view=merge&number=1"),
    ] {
        let html = shown(path).await;
        assert!(html.contains("Add widget"), "{html}");
        for control in [r#"action="/_merges/"#, "view=new_merge", "anchor_line="] {
            if html.contains(control) {
                accepted.push(format!("the {page} page still offers {control}"));
            }
        }
    }
    let form = carol.get(&f.app, "/team/proj?view=new_merge").await;
    if form.status != StatusCode::FORBIDDEN {
        accepted.push(format!("the new merge request page: {}", form.status));
    }
    assert!(accepted.is_empty(), "still offered: {accepted:?}");

    let mrs = merge_request::list(&f.ctx, &f.repo, None).await.unwrap().items;
    assert_eq!(mrs.len(), 1);
    assert_eq!((mrs[0].title.as_str(), mrs[0].status), ("Add widget", MrStatus::Open));
    let comments = merge_request::list_comments(&f.ctx, &f.repo, 1).await.unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].1.body, "said before");

    gitquarry_test_support::set_archived(&f.ctx, &f.repo, false).await;
    assert!(
        shown("/team/proj?view=merge&number=1")
            .await
            .contains(r#"action="/_merges/merge/"#)
    );
    let fields = [("repo_uid", f.repo.uid.as_str()), ("number", "1")];
    let closed = carol.post(&f.app, "/_merges/close/team/proj", &fields).await;
    assert_eq!(closed.status, StatusCode::SEE_OTHER, "{}", closed.body);
}

/// Only the target takes the merge request: a contribution from a fork its
/// owner archived is still welcome.
#[tokio::test]
async fn an_archived_fork_can_still_be_the_source_of_a_merge_request() {
    let f = fixture().await;
    add_user(&f.ctx, "carol", None).await;
    let fork = gitquarry_test_support::repo(&f.ctx, "carol/proj").await;
    let (mut config, etag) = fork.remote.get_repo_config().await.unwrap();
    config.forked_from = Some(f.repo.uid.clone());
    config.archived = true;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        fork.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    f.work.push(&fork, "refs/heads/main").await;
    let carol = login(&f.app, "carol").await;
    let fields = [
        ("repo_uid", f.repo.uid.as_str()),
        ("source_repo", "carol/proj"),
        ("source_branch", "feature"),
        ("target_branch", "main"),
        ("title", "From the fork"),
    ];
    let page = carol.post(&f.app, "/_merges/create/team/proj", &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
}

#[cfg(feature = "tracker")]
#[tokio::test]
async fn the_merge_request_texts_use_the_markdown_editor() {
    let f = fixture().await;
    open_mr(&f).await;
    add_user(&f.ctx, "alice", Some(Permission::Developer)).await;
    merge_request::add_comment(&f.ctx, &f.repo, 1, "alice", "note", Locale::En)
        .await
        .unwrap();
    let alice = login(&f.app, "alice").await;

    let html = detail(&f, Some(&alice.cookie)).await;

    for id in [
        "mr-edit-description",
        "mr-comment-body",
        "mr-review-body",
        "mr-comment-edit-",
    ] {
        assert!(html.contains(&format!(r#"id="{id}"#)), "{id}: {html}");
    }
    assert!(html.contains("/_assets/composer.js"), "{html}");
}
