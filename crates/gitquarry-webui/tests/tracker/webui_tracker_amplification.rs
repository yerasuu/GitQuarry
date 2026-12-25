#![cfg(feature = "tracker")]
//! What one request to the tracker's pages makes the server do: git
//! processes for the new-issue form, tracker work for the `#` completion.

use axum::http::{StatusCode, header};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue;
use std::path::Path;
use std::sync::Arc;

const BUG: &str = "---\nname: Bug report\n---\n## Steps\n";

async fn set_visibility(f: &TrackerFixture, visibility: Visibility) {
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.visibility = visibility;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
}

fn router(f: &TrackerFixture) -> axum::Router {
    gitquarry_webui::webui::router(Arc::clone(&f.ctx))
}

async fn new_issue(f: &TrackerFixture) -> String {
    let page = Session::get_as(&router(f), "/team/proj?view=new_issue&template=bug", None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

/// Every git the server starts is found through `PATH`, so the test binary
/// runs itself again with a `git` in front that logs each call; setting
/// `PATH` in this process would need `unsafe` and reach the other tests.
#[tokio::test]
async fn the_new_issue_form_reads_its_templates_from_git_once_per_commit() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .unwrap();
    let log = dir.path().join("git.log");
    let shim = dir.path().join("git");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
        log.display(),
        real.display()
    );
    std::fs::write(&shim, script).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&path)));

    let out = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "webui_tracker_amplification::new_issue_form_under_a_logging_git",
        ])
        .env("PATH", path.unwrap())
        .env("GIT_CALL_LOG", &log)
        .output()
        .await
        .unwrap();
    let report = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{report}{}", String::from_utf8_lossy(&out.stderr));
    assert!(report.contains("1 passed"), "the child test didn't run: {report}");
}

#[tokio::test]
#[ignore = "run by the_new_issue_form_reads_its_templates_from_git_once_per_commit, in the environment it sets"]
async fn new_issue_form_under_a_logging_git() {
    let log = std::env::var_os("GIT_CALL_LOG").unwrap();
    let calls = || std::fs::read_to_string(Path::new(&log)).unwrap().lines().count();
    let names: Vec<String> = (0..19)
        .map(|i| format!(".gitquarry/ISSUE_TEMPLATE/t{i:02}.md"))
        .collect();
    let mut files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "text")).collect();
    files.push((".gitquarry/ISSUE_TEMPLATE/bug.md", BUG));
    let f = tracker_fixture(&files).await;

    let mut cost = Vec::new();
    for _ in 0..3 {
        let before = calls();
        let html = new_issue(&f).await;
        assert!(html.contains("## Steps"), "{html}");
        cost.push(calls() - before);
    }
    println!("git processes per view: {cost:?}");
    assert!(
        cost[1..].iter().all(|n| *n <= 6),
        "git processes per view of the form: {cost:?}"
    );
}

#[tokio::test]
async fn a_push_changes_the_templates_the_next_view_offers() {
    let f = tracker_fixture(&[(".gitquarry/ISSUE_TEMPLATE/bug.md", BUG)]).await;
    assert!(new_issue(&f).await.contains("## Steps"));

    f.work
        .commit(
            &[
                (".gitquarry/ISSUE_TEMPLATE/bug.md", "## Rewritten"),
                ("ISSUE_TEMPLATE.md", "legacy text"),
            ],
            "new templates",
        )
        .await;
    f.work.push(&f.repo, "refs/heads/main").await;

    let html = new_issue(&f).await;
    assert!(html.contains("## Rewritten") && !html.contains("## Steps"), "{html}");
    let plain = Session::get_as(&router(&f), "/team/proj?view=new_issue", None).await;
    assert!(plain.body.contains("legacy text"), "{}", plain.body);
}

#[tokio::test]
async fn an_oversize_root_template_is_skipped_like_a_listed_one() {
    let big = format!("OVERSIZE{}", "x".repeat(64 * 1024));
    let f = tracker_fixture(&[("ISSUE_TEMPLATE.md", big.as_str())]).await;
    let html = new_issue(&f).await;
    assert!(!html.contains("OVERSIZE"), "{} bytes of page", html.len());
}

#[tokio::test]
async fn losing_access_hides_warm_templates_and_suggestions_at_once() {
    let f = tracker_fixture(&[(".gitquarry/ISSUE_TEMPLATE/bug.md", BUG)]).await;
    issue::create(&f.tracker, &f.target, "Secret roadmap", "b", "alice")
        .await
        .unwrap();
    gitquarry_test_support::user(&f.ctx, "mallory", false).await;
    let app = router(&f);
    let mallory = Session::login(&app, "mallory").await;
    let routes = [
        ("/team/proj?view=new_issue&template=bug", "## Steps"),
        ("/_issues/suggest?repo=team/proj&q=", "Secret roadmap"),
    ];
    for (route, text) in routes {
        let page = mallory.get(&app, route).await;
        assert!(page.body.contains(text), "{route}: {}", page.body);
    }

    set_visibility(&f, Visibility::Private).await;
    for (route, text) in routes {
        let page = mallory.get(&app, route).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{route}: {}", page.body);
        assert!(!page.body.contains(text), "{route}: {}", page.body);
    }
}

#[tokio::test]
async fn suggestions_are_rate_limited_per_account_before_the_tracker_is_asked() {
    let f = tracker_fixture(&[]).await;
    for name in ["alice", "bob"] {
        gitquarry_test_support::user(&f.ctx, name, false).await;
    }
    let app = router(&f);
    let alice = Session::login(&app, "alice").await;
    let bob = Session::login(&app, "bob").await;
    let routes = [
        "/_issues/suggest?repo=team/proj&q=a",
        "/_users/suggest?repo=team/proj&q=a",
    ];

    let mut allowed = 0;
    let refused = loop {
        let page = alice.get(&app, routes[allowed % 2]).await;
        if page.status != StatusCode::OK {
            break page;
        }
        allowed += 1;
        assert!(allowed <= 200, "{allowed} suggestions in a row and no limit");
    };
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS, "{}", refused.body);
    assert_eq!(refused.headers[header::RETRY_AFTER], "60");
    assert!(allowed >= 60, "{allowed} suggestions is less than typing needs");

    let asked = f.tracker_calls.load(std::sync::atomic::Ordering::SeqCst);
    for route in routes {
        assert_eq!(alice.get(&app, route).await.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(bob.get(&app, route).await.status, StatusCode::OK, "{route}");
    }
    let asked = f.tracker_calls.load(std::sync::atomic::Ordering::SeqCst) - asked;
    assert_eq!(asked, 1, "only bob's issue suggestion reaches the tracker");
}
