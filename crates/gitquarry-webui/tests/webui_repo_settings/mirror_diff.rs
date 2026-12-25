//! "View difference" on the mirrors tab (#295): a diverged ref against its
//! counterpart on a remote served over git's dumb HTTP transport from a local
//! bare repo. Owner-only and CSRF-bound like every mirror action, read-only on
//! both sides, and the token never in the page.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_mirror_external::access::{self, ExternalMirror, RefSyncStatus};
use gitquarry_test_support::{Work, git};
use std::path::{Path, PathBuf};

const SENTINEL: &str = "ghp_SENTINEL_DIFF_TOKEN_123";
const MAIN: &str = "refs/heads/main";

/// Serves `root` read-only over plain HTTP, enough for git's dumb transport:
/// every request is a file under `root`.
async fn serve_dir(root: PathBuf) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let root = root.clone();
        async move {
            let rel = uri.path().trim_start_matches('/');
            if rel.split('/').any(|seg| seg == "..") {
                return Err(StatusCode::NOT_FOUND);
            }
            std::fs::read(root.join(rel)).map_err(|_| StatusCode::NOT_FOUND)
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

struct Diverged {
    gq: Instance,
    mirror: ExternalMirror,
    _dir: tempfile::TempDir,
    target: PathBuf,
    base: String,
    local: String,
    remote: String,
}

async fn commit_and_push(work: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (path, content) in files {
        std::fs::write(work.join(path), content).unwrap();
    }
    git(work, &["add", "-A"]).await;
    git(work, &["commit", "-q", "-m", message]).await;
    git(work, &["push", "-q", "origin", "HEAD:refs/heads/main"]).await;
    git(work, &["rev-parse", "HEAD"]).await
}

/// `alice/proj`'s `main` is `base` plus a local commit; the mirror's remote
/// has `base` plus a commit of its own, touching an oddly named file.
async fn diverged() -> Diverged {
    let gq = Instance::new().await;
    let resolved = gq.resolved().await;
    let work = Work::new().await;
    let base = work.commit(&[("f.txt", "base\n")], "base").await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.git");
    git(
        dir.path(),
        &["clone", "-q", "--bare", &work.path().to_string_lossy(), "target.git"],
    )
    .await;
    let local = work.commit(&[("f.txt", "local\n")], "local change").await;
    work.push(&resolved, MAIN).await;

    let remote_work = dir.path().join("remote-work");
    git(dir.path(), &["clone", "-q", &target.to_string_lossy(), "remote-work"]).await;
    let remote = commit_and_push(
        &remote_work,
        &[("f.txt", "remote\n"), ("-dash name.txt", "odd\n")],
        "remote <b>change</b>",
    )
    .await;
    git(&target, &["update-server-info"]).await;
    let port = serve_dir(dir.path().to_path_buf()).await;

    let (mut settings, etag) =
        gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
            .await
            .unwrap();
    settings.mirror_extra_hosts = vec!["http://127.0.0.1".to_string()];
    let _ = gitquarry_core::storage::settings::put_settings(
        gq.ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &gq.ctx.cipher,
    )
    .await
    .unwrap();
    let mirror = gitquarry_mirror_external::domain::create(
        &gq.ctx,
        &resolved.uid,
        ExternalMirror {
            remote_url: format!("http://127.0.0.1:{port}/target.git"),
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            enabled: true,
            label: "backup".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    access::set_ref_status_with_reason(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &resolved.uid,
        &mirror.id,
        MAIN,
        RefSyncStatus::Diverged,
        None,
    )
    .await
    .unwrap();
    Diverged {
        gq,
        mirror,
        _dir: dir,
        target,
        base,
        local,
        remote,
    }
}

impl Diverged {
    fn view<'a>(&'a self, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut fields = vec![
            ("conf_action", "view_mirror_diff"),
            ("mirror_id", self.mirror.id.as_str()),
            ("diff_ref", MAIN),
        ];
        fields.extend_from_slice(extra);
        fields
    }

    fn pinned<'a>(&'a self, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut fields = self.view(&[
            ("diff_local_sha", self.local.as_str()),
            ("diff_remote_sha", self.remote.as_str()),
        ]);
        fields.extend_from_slice(extra);
        fields
    }
}

#[tokio::test]
async fn a_diverged_ref_offers_the_view_and_shows_base_commits_and_files() {
    let d = diverged().await;
    let root = d.gq.login("root").await;
    let tab = d.gq.get(&settings_url("settings_mirrors"), Some(&root)).await;
    assert!(tab.body.contains(r#"value="view_mirror_diff""#), "{}", tab.body);
    assert!(tab.body.contains("view difference"), "{}", tab.body);
    let manifest_before = d.gq.resolved().await.remote.get_manifest().await.unwrap().0;

    let alice = d.gq.login("alice").await;
    let page = d.gq.save(&alice, &d.view(&[])).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;
    assert!(body.contains("difference computed"), "{body}");
    assert!(body.contains(&format!("common base: {}", &d.base[..12])), "{body}");
    assert!(body.contains("local change"), "{body}");
    // The remote's subject is text: escaped, never markup, never a link.
    assert!(body.contains("remote &lt;b&gt;change&lt;/b&gt;"), "{body}");
    assert!(!body.contains("remote <b>change</b>"), "{body}");
    assert!(body.contains(&format!("view=commit&amp;sha={}", d.local)), "{body}");
    assert!(!body.contains(&format!("sha={}", d.remote)), "{body}");
    assert!(body.contains("-dash name.txt"), "{body}");
    assert!(body.contains(&d.remote), "{body}");
    assert!(!body.contains(SENTINEL), "{body}");

    // Nothing reached the repo or the remote.
    let resolved = d.gq.resolved().await;
    assert_eq!(
        resolved.remote.get_manifest().await.unwrap().0.refs,
        manifest_before.refs
    );
    let served = d.gq.ctx.open_mirror(&resolved).await.unwrap().path.clone();
    let served_refs = git(&served, &["for-each-ref", "--format=%(refname)"]).await;
    assert!(!served_refs.contains("gitquarry-mirror"), "{served_refs}");
    let branches = d.gq.get(&format!("/{REPO}?view=branches"), Some(&root)).await;
    assert!(!branches.body.contains("gitquarry-mirror"));
    let target_refs = git(&d.target, &["for-each-ref", "--format=%(refname) %(objectname)"]).await;
    assert_eq!(target_refs, format!("refs/heads/main {}", d.remote));
}

#[tokio::test]
async fn one_file_diff_is_shown_on_request_even_for_an_odd_name() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    let page =
        d.gq.save(
            &alice,
            &d.pinned(&[("diff_side", "remote"), ("diff_path", "-dash name.txt")]),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("+odd"), "{}", page.body);
    let page =
        d.gq.save(&alice, &d.pinned(&[("diff_side", "local"), ("diff_path", "f.txt")]))
            .await;
    assert!(page.body.contains("-base\n+local"), "{}", page.body);

    // Asking for a file without the shas the panel showed is refused.
    let page =
        d.gq.save(&alice, &d.view(&[("diff_side", "remote"), ("diff_path", "f.txt")]))
            .await;
    assert!(page.body.contains("invalid difference request"), "{}", page.body);
}

#[tokio::test]
async fn a_side_that_moved_since_it_was_shown_is_refused() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    let stale = d.base.clone();
    let page =
        d.gq.save(
            &alice,
            &d.view(&[
                ("diff_local_sha", d.local.as_str()),
                ("diff_remote_sha", stale.as_str()),
            ]),
        )
        .await;
    assert!(page.body.contains("the remote side changed"), "{}", page.body);
}

#[tokio::test]
async fn only_the_owner_tier_may_view_and_only_with_csrf() {
    let d = diverged().await;
    d.gq.user_with_perm("maint", Permission::Maintainer).await;
    let maint = d.gq.login("maint").await;
    assert_eq!(d.gq.save(&maint, &d.view(&[])).await.status, StatusCode::FORBIDDEN);
    let alice = d.gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(d.gq.save(&forged, &d.view(&[])).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_failing_remote_reports_an_error_without_the_token() {
    let mut d = diverged().await;
    let resolved = d.gq.resolved().await;
    let (mut stored, etag) = gitquarry_mirror_external::domain::get(&d.gq.ctx, &resolved.uid, &d.mirror.id)
        .await
        .unwrap()
        .unwrap();
    // Same host and port, so the stored token stays: a repo the forge
    // doesn't have.
    stored.remote_url = stored.remote_url.replace("target.git", "missing.git");
    let _ = gitquarry_mirror_external::domain::update(&d.gq.ctx, &resolved.uid, &stored, &etag)
        .await
        .unwrap();
    d.mirror = stored;
    let alice = d.gq.login("alice").await;
    let page = d.gq.save(&alice, &d.view(&[])).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("flash-err"), "{}", page.body);
    assert!(!page.body.contains(SENTINEL), "{}", page.body);
}

#[tokio::test]
async fn an_invalid_ref_never_reaches_the_remote() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    for bad in [
        "main",
        "refs/heads/a:refs/heads/b",
        "refs/heads/-x",
        "refs/remotes/origin/main",
    ] {
        let page =
            d.gq.save(
                &alice,
                &[
                    ("conf_action", "view_mirror_diff"),
                    ("mirror_id", d.mirror.id.as_str()),
                    ("diff_ref", bad),
                ],
            )
            .await;
        assert!(page.body.contains("invalid difference request"), "{bad}: {}", page.body);
    }
}
