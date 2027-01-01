#![cfg(feature = "tracker")]
//! Pages around a stored record that still decrypts but can't be parsed:
//! they show the rest and say that something is missing.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest, NewReview};
use gitquarry_core::storage::commit_sig::{bump_signing_epoch, signing_epoch};
use gitquarry_core::storage::merge_requests::ReviewVerdict;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, blank_board, git, tracker_fixture};
use gitquarry_tracker::domain::{board, issue, milestone};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_tracker::storage::issues;
use gitquarry_wire::tracker::Viewer;
use s3db::{Collection, Singleton};
use serde_json::{Value, json};
use std::sync::Arc;

const EPOCH_KEY: &str = ".conf/index/signing-epoch.json";

async fn view(f: &TrackerFixture, query: &str, cookie: Option<&str>) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?{query}"), cookie).await;
    assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
    page.body
}

/// Under the repo's prefix, `issues` or `issues/1/comments`.
fn records(f: &TrackerFixture, kind: &str) -> Collection {
    Collection::new_owned(format!("repos/{}/{kind}", f.repo.uid))
}

/// Sets `field` of a stored record to `value`.
async fn rewrite(f: &TrackerFixture, collection: &Collection, name: &str, field: &str, value: Value) {
    let backend = f.ctx.backend();
    let (record, etag) = collection
        .get::<Value>(backend.as_ref(), &f.ctx.cipher, name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record[field] = value;
    let _ = collection
        .put(backend.as_ref(), &f.ctx.cipher, name, &record, etag.as_deref())
        .await
        .unwrap();
}

async fn file(f: &TrackerFixture, title: &str, body: &str) -> u64 {
    issue::create(&f.tracker, &f.target, title, body, "alice")
        .await
        .unwrap()
        .number
}

/// The issue page showed the thread without the damaged comment and said
/// nothing, or that there were no comments (#929).
#[tokio::test]
async fn an_issue_page_warns_of_a_damaged_comment() {
    let f = tracker_fixture(&[]).await;
    let number = file(&f, "Bug", "b").await;
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "alice",
        "only one",
        Locale::En,
    )
    .await
    .unwrap();
    let comments = records(&f, &format!("issues/{number}/comments"));
    let name = comments.list_names(f.ctx.backend().as_ref()).await.unwrap().remove(0);
    let query = format!("view=issue&number={number}");
    let whole = view(&f, &query, None).await;
    assert!(
        !whole.contains("changes of this task are missing") && !whole.contains("change of this task is missing"),
        "{whole}"
    );
    rewrite(&f, &comments, &name, "created_at", json!(5)).await;

    for (cookie, warning) in [
        (
            "locale=en",
            "a comment or change of this task is missing: 1 can't be read",
        ),
        (
            "locale=es",
            "falta un comentario o un cambio de esta tarea: 1 no se puede leer",
        ),
    ] {
        let html = view(&f, &query, Some(cookie)).await;
        assert!(html.contains(warning), "{cookie}: {html}");
        assert!(!html.contains("(no comments yet)"), "{html}");
    }
}

async fn login_developer(f: &TrackerFixture) -> Session {
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    Session::login(&app, "carol").await
}

/// Merge request 1, of a branch of its own.
async fn open_mr(f: &TrackerFixture) -> u64 {
    git(f.work.path(), &["checkout", "-b", "feature"]).await;
    f.work.commit(&[("b.txt", "b\n")], "feature").await;
    f.work.push(&f.repo, "refs/heads/feature").await;
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add b",
        description: "d",
        author: "alice",
    };
    merge_request::create(&f.ctx, &f.repo, new, Locale::En)
        .await
        .unwrap()
        .number
}

const LINKS_MISSING: [(&str, &str); 2] = [
    (
        "locale=en",
        "related tasks may be missing from this page: 1 can't be read",
    ),
    (
        "locale=es",
        "puede faltar una tarea relacionada en esta página: 1 no se puede leer",
    ),
];

/// One damaged issue answered an error on all of them (#930). It may be a
/// confidential one, so only who sees those is told of it.
#[tokio::test]
async fn issue_and_merge_request_pages_warn_of_a_damaged_issue() {
    // One repo each: views build an index in the background, and one built
    // before the damage knows that the damaged issue links to nothing here.
    for damaged in [false, true] {
        let f = tracker_fixture(&[("a.txt", "a\n")]).await;
        let mr = open_mr(&f).await;
        let shown = file(&f, "Shown", &format!("see !{mr}")).await;
        let other = file(&f, "Other", "").await;
        if damaged {
            rewrite(
                &f,
                &records(&f, "issues"),
                &other.to_string(),
                "status",
                json!("Archived"),
            )
            .await;
        }
        let carol = login_developer(&f).await;
        for query in [format!("view=issue&number={shown}"), format!("view=merge&number={mr}")] {
            for (cookie, warning) in LINKS_MISSING {
                let html = view(&f, &query, Some(&format!("{}; {cookie}", carol.cookie))).await;
                assert!(html.contains("Shown"), "{query}: {html}");
                assert_eq!(html.contains(warning), damaged, "{query} {cookie}: {html}");
                let html = view(&f, &query, Some(cookie)).await;
                assert!(html.contains("Shown"), "{query}: {html}");
                assert!(!html.contains(warning), "{query} {cookie}: {html}");
            }
        }
    }
}

/// The tracker takes whole lists, so an edit built without the damaged issue
/// would unlink it (#930). Only asking for that very link to go does (#1477).
#[tokio::test]
async fn a_link_to_a_damaged_issue_keeps_its_row_until_it_is_the_one_removed() {
    let f = tracker_fixture(&[]).await;
    let (one, two, three) = (
        file(&f, "One", "").await,
        file(&f, "Two", "").await,
        file(&f, "Three", "").await,
    );
    let edit = issue::RelationsEdit {
        actor: "alice",
        is_moderator: true,
        parent: None,
        blocks: &[],
        blocked_by: &[two, three],
        estimate: None,
    };
    let _ = issue::edit_relations(&f.tracker, &f.target, &Viewer::public(), one, edit, Locale::En)
        .await
        .unwrap();
    rewrite(
        &f,
        &records(&f, "issues"),
        &two.to_string(),
        "status",
        json!("Archived"),
    )
    .await;
    let session = login_developer(&f).await;

    let html = view(&f, &format!("view=issue&number={one}"), Some(&session.cookie)).await;
    let row =
        |number: u64| format!(r#"name="kind" value="blocked_by"><input type="hidden" name="other" value="{number}">"#);
    assert!(html.contains(&row(two)) && html.contains(&row(three)), "{html}");

    let (number, other) = (one.to_string(), three.to_string());
    let fields = [
        ("repo", "team/proj"),
        ("number", &number),
        ("kind", "blocked_by"),
        ("other", &other),
    ];
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = session.post(&app, "/_issues/relations/remove", &fields).await;
    // The tracker writes no dependency around an issue it can't read, and the
    // page it sends the user back to says why.
    assert!(page.location().contains(&format!("number={one}")), "{:?}", page.headers);
    let flash = page.cookie("gq_flash");
    assert!(flash.contains("is+damaged"), "{flash}");
    let stored = issue::get_unfiltered(&f.tracker, &f.target, one)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.blocked_by, [two, three]);

    let damaged = two.to_string();
    let fields = [
        ("repo", "team/proj"),
        ("number", &number),
        ("kind", "blocked_by"),
        ("other", &damaged),
    ];
    let page = session.post(&app, "/_issues/relations/remove", &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let stored = issue::get_unfiltered(&f.tracker, &f.target, one)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.blocked_by, [three]);
}

/// One damaged issue behind a card took the whole board down (#931).
#[tokio::test]
async fn the_board_shows_the_other_cards_beside_a_damaged_issue() {
    let f = tracker_fixture(&[]).await;
    let (whole, damaged) = (file(&f, "Whole", "").await, file(&f, "Damaged", "").await);
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "Doing").await.unwrap();
    for number in [whole, damaged] {
        let card = CardRef::Issue(number);
        board::add_card(&f.tracker, &f.target, &Viewer::public(), 0, card, "alice", Locale::En)
            .await
            .unwrap();
    }
    let html = view(&f, "view=board", None).await;
    assert!(html.contains(">Damaged</a>"), "{html}");
    assert!(
        !html.contains("tasks are missing") && !html.contains("a task is missing"),
        "{html}"
    );
    let (issues, name) = (records(&f, "issues"), damaged.to_string());
    rewrite(&f, &issues, &name, "status", json!("Archived")).await;

    // It may be confidential, so only who sees every issue is told.
    let html = view(&f, "view=board", None).await;
    assert!(html.contains(">Whole</a>"), "{html}");
    assert!(!html.contains("can't be read"), "{html}");

    let developer = login_developer(&f).await;
    for (locale, card, warning) in [
        (
            "locale=en",
            "#2 (can't be read)",
            "a task is missing from this page: 1 can't be read",
        ),
        (
            "locale=es",
            "#2 (no se puede leer)",
            "falta una tarea en esta página: 1 no se puede leer",
        ),
    ] {
        let html = view(&f, "view=board", Some(&format!("{}; {locale}", developer.cookie))).await;
        assert!(html.contains(">Whole</a>"), "{html}");
        assert!(html.contains(card), "{locale}: {html}");
        assert!(html.contains(warning), "{locale}: {html}");
    }

    let backend = f.ctx.backend();
    let key = issues.key(&name).unwrap();
    let (_sealed, etag) = backend.get(&key).await.unwrap();
    let _ = backend
        .put_cas(&key, b"not sealed".to_vec(), etag.as_deref())
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, "/team/proj?view=board", None).await;
    assert!(page.status.is_server_error(), "{} {}", page.status, page.body);
}

/// Any failed read of a card's merge request showed as a reference to
/// nothing (#936).
#[tokio::test]
async fn the_board_tells_a_damaged_merge_request_from_a_missing_one() {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    let mr = open_mr(&f).await;
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "Doing").await.unwrap();
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::MergeRequest(mr),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let merges = records(&f, "merges");
    rewrite(&f, &merges, &mr.to_string(), "status", json!("Archived")).await;

    let html = view(&f, "view=board", None).await;
    assert!(html.contains("!1 (can't be read)"), "{html}");
    assert!(!html.contains("(broken reference)"), "{html}");

    merges
        .delete(f.ctx.backend().as_ref(), &f.ctx.cipher, &mr.to_string())
        .await
        .unwrap();
    let html = view(&f, "view=board", None).await;
    assert!(html.contains("(broken reference)"), "{html}");
}

/// One damaged comment or review failed the whole merge request page (#940).
#[tokio::test]
async fn a_merge_request_page_warns_of_a_damaged_comment_or_review() {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    let mr = open_mr(&f).await;
    for body in ["first remark", "second remark"] {
        merge_request::add_comment(&f.ctx, &f.repo, mr, "alice", body, Locale::En)
            .await
            .unwrap();
    }
    let review = NewReview {
        author: "carol",
        verdict: ReviewVerdict::Commented,
        body: "a review",
        seen_head: None,
    };
    let head = merge_request::get(&f.ctx, &f.repo, mr).await.unwrap().unwrap();
    let head = merge_request::source_head(&f.ctx, &f.repo, &head).await.unwrap();
    let review = NewReview {
        seen_head: head.as_deref(),
        ..review
    };
    merge_request::add_review(&f.ctx, &f.repo, mr, review, Locale::En)
        .await
        .unwrap();
    let query = format!("view=merge&number={mr}");
    let whole = view(&f, &query, None).await;
    assert!(
        !whole.contains("of this merge request are missing") && !whole.contains("of this merge request is missing"),
        "{whole}"
    );

    for kind in ["comments", "reviews"] {
        let thread = records(&f, &format!("merges/{mr}/{kind}"));
        let name = thread.list_names(f.ctx.backend().as_ref()).await.unwrap().remove(0);
        rewrite(&f, &thread, &name, "created_at", json!(5)).await;
    }
    for (cookie, warning) in [
        (
            "locale=en",
            "some comments or reviews of this merge request are missing: 2 can't be read",
        ),
        (
            "locale=es",
            "faltan comentarios o revisiones de este merge request: 2 no se pueden leer",
        ),
    ] {
        let html = view(&f, &query, Some(cookie)).await;
        assert!(html.contains(warning), "{cookie}: {html}");
        assert!(html.contains("second remark"), "{html}");
        assert!(!html.contains("first remark"), "{html}");
        assert!(!html.contains("(no reviews yet)"), "{html}");
    }
}

async fn put_on_milestone(f: &TrackerFixture, mr: u64, number: Option<u64>) {
    let edit = merge_request::MrMetadataEdit {
        title: "Add b",
        description: "d",
        labels_csv: "",
        assignees_csv: "",
        reviewers_csv: "",
        milestone: number,
    };
    let _ = merge_request::edit_metadata(&f.ctx, &f.repo, mr, edit, "alice", Locale::En)
        .await
        .unwrap();
}

async fn save_mr(f: &TrackerFixture, session: &Session, mr: u64, title: &str, milestone: u64) -> Page {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let (mr, uid, milestone) = (mr.to_string(), f.repo.uid.to_string(), milestone.to_string());
    let fields = [
        ("repo_uid", uid.as_str()),
        ("number", mr.as_str()),
        ("title", title),
        ("milestone", milestone.as_str()),
    ];
    session.post(&app, "/_merges/edit_metadata/team/proj", &fields).await
}

async fn stored_mr(f: &TrackerFixture, mr: u64) -> (String, Option<u64>) {
    let stored = merge_request::get(&f.ctx, &f.repo, mr).await.unwrap().unwrap();
    (stored.title, stored.milestone)
}

async fn new_milestone(f: &TrackerFixture, title: &str) -> u64 {
    milestone::create(&f.tracker, &f.target, title, "", "", "")
        .await
        .unwrap()
        .number
}

/// A milestone that couldn't be read answered "not found" and blocked every
/// edit of a merge request on it (#937).
#[tokio::test]
async fn a_damaged_milestone_does_not_block_saving_a_merge_request() {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    let mr = open_mr(&f).await;
    let (held, other) = (new_milestone(&f, "Held").await, new_milestone(&f, "Other").await);
    put_on_milestone(&f, mr, Some(held)).await;
    for number in [held, other] {
        let records = records(&f, "milestones");
        rewrite(&f, &records, &number.to_string(), "status", json!("Archived")).await;
    }
    let session = login_developer(&f).await;

    let page = save_mr(&f, &session, mr, "Renamed", held).await;
    assert!(page.status.is_redirection(), "{}: {}", page.status, page.body);
    assert_eq!(stored_mr(&f, mr).await, ("Renamed".to_string(), Some(held)));

    let page = save_mr(&f, &session, mr, "Moved", other).await;
    assert!(page.status.is_server_error(), "{}: {}", page.status, page.body);
    assert!(!page.body.contains("does not exist"), "{}", page.body);
    assert_eq!(stored_mr(&f, mr).await, ("Renamed".to_string(), Some(held)));
}

/// The select leaves closed milestones out, but a hand-made request put a
/// merge request on one (#938).
#[tokio::test]
async fn a_merge_request_cannot_be_moved_onto_a_closed_milestone() {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    let mr = open_mr(&f).await;
    let closed = new_milestone(&f, "Shipped").await;
    let _ = milestone::close(&f.tracker, &f.target, closed, Locale::En)
        .await
        .unwrap();
    let session = login_developer(&f).await;

    let page = save_mr(&f, &session, mr, "Moved", closed).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert!(page.body.contains("is closed"), "{}", page.body);
    assert_eq!(stored_mr(&f, mr).await, ("Add b".to_string(), None));

    // One already on it keeps it through an unrelated edit.
    put_on_milestone(&f, mr, Some(closed)).await;
    let page = save_mr(&f, &session, mr, "Renamed", closed).await;
    assert!(page.status.is_redirection(), "{}: {}", page.status, page.body);
    assert_eq!(stored_mr(&f, mr).await, ("Renamed".to_string(), Some(closed)));
}

/// An account a page draws an avatar for, whose record couldn't be decrypted,
/// passed for one with no account or no picture (#1061).
#[tokio::test]
async fn pages_with_avatars_fail_on_an_author_that_cannot_be_decrypted() {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    // The address the fixture's commits carry.
    gitquarry_test_support::account(&f.ctx, "alice", Some("test@example.com")).await;
    let number = file(&f, "Bug", "b").await;
    // The issue list draws its assignees' avatars rather than the author's.
    let (backend, cipher) = (f.tracker.backend.as_ref(), &f.tracker.cipher);
    let (issue, etag) = issues::get_issue_unfiltered(backend, cipher, &f.repo.uid, number)
        .await
        .unwrap();
    let mut issue = issue.unwrap();
    issue.assignees = vec!["alice".to_string()];
    let _ = issues::put_issue(backend, cipher, &f.repo.uid, &issue, etag.as_deref())
        .await
        .unwrap();
    let mr = open_mr(&f).await;
    let pages = [
        "view=issues".to_string(),
        "view=merges".to_string(),
        format!("view=merge&number={mr}"),
        "view=summary".to_string(),
        "view=log".to_string(),
        "view=tree".to_string(),
        "view=activity".to_string(),
        "view=compare&base=main&head=feature".to_string(),
    ];

    rewrite(&f, &Collection::new(".conf/users"), "alice", "pubkeys", json!("x")).await;
    for query in &pages {
        view(&f, query, None).await;
    }

    let backend = f.ctx.backend();
    let key = ".conf/users/alice.json";
    let (_sealed, etag) = backend.get(key).await.unwrap();
    let _ = backend
        .put_cas(key, b"not sealed".to_vec(), etag.as_deref())
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let mut shown = Vec::new();
    for query in &pages {
        let page = Session::get_as(&app, &format!("/team/proj?{query}"), None).await;
        if page.status != StatusCode::INTERNAL_SERVER_ERROR {
            shown.push((query, page.status));
        }
    }
    assert!(shown.is_empty(), "{shown:?}");
}

/// Makes the tip of `main` a commit that carries a signature, which is all a
/// listing looks at before asking who signed it, and returns its sha.
async fn sign_tip(f: &TrackerFixture) -> String {
    let dir = f.work.path();
    let raw = git(dir, &["cat-file", "commit", "main"]).await;
    let (headers, message) = raw.split_once("\n\n").unwrap();
    let signed = format!(
        "{headers}\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n AAAA\n -----END PGP SIGNATURE-----\n\n{message}\n"
    );
    std::fs::write(dir.join(".git/signed"), signed).unwrap();
    let sha = git(dir, &["hash-object", "-t", "commit", "-w", ".git/signed"]).await;
    git(dir, &["update-ref", "refs/heads/main", &sha]).await;
    f.work.push(&f.repo, "refs/heads/main").await;
    sha
}

const SIGNED_PAGES: [&str; 3] = ["view=summary", "view=log", "view=tree"];

async fn statuses(f: &TrackerFixture) -> Vec<StatusCode> {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let mut statuses = Vec::new();
    for query in SIGNED_PAGES {
        statuses.push(Session::get_as(&app, &format!("/team/proj?{query}"), None).await.status);
    }
    statuses
}

/// A signature verdict, or the account it names, that couldn't be decrypted
/// passed for a commit nobody had signed (#1072).
#[tokio::test]
async fn pages_with_avatars_fail_on_a_signature_verdict_or_signer_that_cannot_be_decrypted() {
    for damaged in ["signer", "verdict", "epoch"] {
        let f = tracker_fixture(&[("a.txt", "a\n")]).await;
        // No address of the commit's, so only the verdict leads to it.
        gitquarry_test_support::account(&f.ctx, "alice", None).await;
        let sha = sign_tip(&f).await;
        let backend = f.ctx.backend();
        let epoch = signing_epoch(backend.as_ref(), &f.ctx.cipher).await.unwrap();
        let verdicts = Collection::new(".conf/commit-sig");
        let verdict = json!({"sha": sha, "verified_username": "alice", "epoch": epoch, "instance": false});
        let _ = verdicts
            .put(backend.as_ref(), &f.ctx.cipher, &sha, &verdict, None)
            .await
            .unwrap();
        let ok = [StatusCode::OK; SIGNED_PAGES.len()];
        assert_eq!(statuses(&f).await, ok, "{damaged}");

        // Decrypts and doesn't parse: the page goes on without it.
        match damaged {
            "signer" => rewrite(&f, &Collection::new(".conf/users"), "alice", "pubkeys", json!("x")).await,
            "verdict" => rewrite(&f, &verdicts, &sha, "epoch", json!("x")).await,
            _ => {
                bump_signing_epoch(backend.as_ref(), &f.ctx.cipher).await;
                let (_sealed, etag) = backend.get(EPOCH_KEY).await.unwrap();
                Singleton::new(EPOCH_KEY)
                    .put(backend.as_ref(), &f.ctx.cipher, &json!({"epoch": "x"}), etag.as_deref())
                    .await
                    .map(drop)
                    .unwrap();
            }
        }
        assert_eq!(statuses(&f).await, ok, "{damaged}");

        let key = match damaged {
            "signer" => ".conf/users/alice.json".to_string(),
            "verdict" => verdicts.key(&sha).unwrap(),
            _ => EPOCH_KEY.to_string(),
        };
        let (_sealed, etag) = backend.get(&key).await.unwrap();
        let _ = backend
            .put_cas(&key, b"not sealed".to_vec(), etag.as_deref())
            .await
            .unwrap();
        assert_eq!(
            statuses(&f).await,
            [StatusCode::INTERNAL_SERVER_ERROR; SIGNED_PAGES.len()],
            "{damaged}"
        );
    }
}
