//! The `/_raw/...` links pages hand out: each one a browser can follow
//! straight to the bytes it names, so the link builder and the route table
//! are checked against each other rather than against a hardcoded string.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::remote::{AssetMeta, ReleaseMeta};
use gitquarry_test_support::{Page, Session, Work, ctx, git};
use std::sync::Arc;

/// `team/proj` with `src/lib.rs` on `main`, tag `v1.0`, and a release on
/// it carrying one uploaded asset, `proj.zip`.
async fn seeded() -> (tempfile::TempDir, Work, Router, String) {
    let root = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(root.path()));
    let resolved = gitquarry_core::domain::repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    let sha = work
        .commit(&[("src/lib.rs", "pub fn answer() -> u32 { 42 }\n")], "initial commit")
        .await;
    git(work.path(), &["tag", "v1.0"]).await;
    work.push(&resolved, "refs/heads/main").await;

    let asset = work.path().join("proj.zip");
    std::fs::write(&asset, b"asset bytes").unwrap();
    resolved.remote.upload_asset("v1.0", "proj.zip", &asset).await.unwrap();
    let release = ReleaseMeta {
        tag: "v1.0".to_string(),
        title: "First release".to_string(),
        notes: String::new(),
        assets: vec![AssetMeta {
            filename: "proj.zip".to_string(),
            size: 11,
            sha256: "a".repeat(64),
            uploaded_at: "2024-01-01T00:00:00Z".to_string(),
            uploaded_by: "alice".to_string(),
            signature: None,
            signature_verified: false,
            object: None,
        }],
        created_at: "2024-01-01T00:00:00Z".to_string(),
        created_by: "alice".to_string(),
        is_prerelease: false,
        is_draft: false,
        updated_at: None,
    };
    let _ = resolved.remote.put_release(&release, None).await.unwrap();

    (root, work, gitquarry_webui::webui::router(ctx), sha)
}

/// The first `href` in `html` starting with `prefix`, unescaped the way a
/// browser reads the attribute before following it.
fn href(html: &str, prefix: &str) -> String {
    let needle = format!(r#"href="{prefix}"#);
    let start = html
        .find(&needle)
        .unwrap_or_else(|| panic!("no href starting {prefix}: {html}"))
        + 6;
    let len = html[start..].find('"').unwrap();
    html[start..start + len].replace("&amp;", "&")
}

#[tokio::test]
async fn the_blob_page_links_its_github_style_raw_url() {
    let (_root, _work, app, _) = seeded().await;
    let Page { body: html, .. } = Session::get_as(&app, "/team/proj?view=blob&path=src/lib.rs", None).await;
    let link = href(&html, "/_raw/plain/");
    assert_eq!(link, "/_raw/plain/team/proj/refs/heads/main/src/lib.rs");

    let Page { status, headers, body } = Session::get_as(&app, &link, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
    assert_eq!(
        body,
        "pub fn answer() -> u32 { 42 }
"
    );
}

#[tokio::test]
async fn the_atom_link_carries_no_empty_query_fields() {
    let (_root, _work, app, _) = seeded().await;
    let Page { body: html, .. } = Session::get_as(&app, "/team/proj", None).await;
    let link = href(&html, "/_raw/atom/");
    assert_eq!(link, "/_raw/atom/team/proj");

    let Page { status, headers, body } = Session::get_as(&app, &link, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/atom+xml; charset=utf-8");
    assert!(body.contains("initial commit"), "{body}");
}

#[tokio::test]
async fn the_commit_page_links_its_patch() {
    let (_root, _work, app, sha) = seeded().await;
    let Page { body: html, .. } = Session::get_as(&app, &format!("/team/proj?view=commit&sha={sha}"), None).await;
    let link = href(&html, "/_raw/patch/");
    assert_eq!(link, format!("/_raw/patch/team/proj?sha={sha}"));

    let Page { status, body, .. } = Session::get_as(&app, &link, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("initial commit"), "{body}");
}

#[tokio::test]
async fn the_release_page_links_each_asset_download() {
    let (_root, _work, app, _) = seeded().await;
    let Page { body: html, .. } = Session::get_as(&app, "/team/proj?view=release&tag=v1.0", None).await;
    let link = href(&html, "/_raw/release_asset/");
    assert_eq!(link, "/_raw/release_asset/team/proj?tag=v1.0&filename=proj.zip");

    let Page { status, headers, body } = Session::get_as(&app, &link, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment"),
        "{headers:?}"
    );
    assert_eq!(body, "asset bytes");
}

/// A link to a file since deleted, or a mistyped path or ref, is the reader's
/// 404 and not a failure of the server.
#[tokio::test]
async fn a_path_that_names_no_file_is_a_404_on_every_view_of_one() {
    let (_root, _work, app, _) = seeded().await;
    for url in [
        "/team/proj?view=blob&path=src/gone.rs",
        "/team/proj?view=blob&path=src/lib.rs&ref=gone",
        "/team/proj?view=blame&path=src/gone.rs",
        "/team/proj?view=tree&path=gone",
        "/_raw/plain/team/proj?path=src/gone.rs",
        "/_raw/plain/team/proj/refs/heads/main/src/gone.rs",
    ] {
        let Page { status, body, .. } = Session::get_as(&app, url, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{url}: {body}");
        assert!(!body.contains("fatal:"), "{url}: {body}");
    }
}

/// Every view that starts from a ref or a commit the reader names, given one
/// the repo doesn't have.
#[tokio::test]
async fn an_unknown_ref_or_commit_is_a_404_on_every_view() {
    let (_root, _work, app, _) = seeded().await;
    let sha = "1234567890".repeat(4);
    for url in [
        "/team/proj?ref=gone".to_string(),
        "/team/proj?view=summary&ref=gone".to_string(),
        "/team/proj?view=activity&ref=gone".to_string(),
        "/team/proj?view=tree&ref=gone".to_string(),
        "/team/proj?view=tree&path=src&ref=gone".to_string(),
        "/team/proj?view=log&ref=gone".to_string(),
        "/team/proj?view=log&q=initial&ref=gone".to_string(),
        // A deleted branch with slashes, as a bot's stale links name it.
        "/team/proj?view=log&path=src&ref=dependabot/docker/gone".to_string(),
        "/team/proj?view=log&path=src&skip=50&ref=dependabot/docker/gone".to_string(),
        "/team/proj?view=tree&path=src&ref=dependabot/docker/gone".to_string(),
        "/team/proj?view=blob&path=src/lib.rs&ref=dependabot/docker/gone".to_string(),
        "/team/proj/blob/dependabot/docker/gone/src/lib.rs".to_string(),
        "/team/proj?view=stats&ref=gone".to_string(),
        "/team/proj?view=compare&base=gone&head=main".to_string(),
        "/team/proj?view=compare&base=main&head=gone".to_string(),
        "/_raw/snapshot/team/proj?ref=gone".to_string(),
        format!("/team/proj?ref={sha}"),
        format!("/team/proj?view=log&ref={sha}"),
        format!("/team/proj?view=commit&sha={sha}"),
        format!("/_raw/patch/team/proj?sha={sha}"),
        format!("/_raw/rawdiff/team/proj?sha={sha}"),
    ] {
        let Page { status, body, .. } = Session::get_as(&app, &url, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{url}: {body}");
        assert!(!body.contains("fatal:"), "{url}: {body}");
    }
}

/// A submodule's commit lives in another repo, so its entry has neither
/// content nor a listing here, and a folder and a file are not each other.
#[tokio::test]
async fn an_entry_of_another_kind_is_a_404_that_says_what_it_is() {
    let root = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(root.path()));
    let resolved = gitquarry_core::domain::repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("src/lib.rs", "")], "initial commit").await;
    let gitlink = format!("160000,{},vendor/lib", "1234567890".repeat(4));
    git(work.path(), &["update-index", "--add", "--cacheinfo", &gitlink]).await;
    git(work.path(), &["commit", "-q", "-m", "add a submodule"]).await;
    work.push(&resolved, "refs/heads/main").await;
    let app = gitquarry_webui::webui::router(ctx);

    for (url, what) in [
        ("/team/proj?view=blob&path=vendor/lib", "submodule"),
        ("/team/proj/blob/main/vendor/lib", "submodule"),
        ("/team/proj?view=blame&path=vendor/lib", "submodule"),
        ("/team/proj?view=tree&path=vendor/lib", "submodule"),
        ("/_raw/plain/team/proj?path=vendor/lib", "submodule"),
        ("/team/proj?view=tree&path=src/lib.rs", "file"),
        ("/team/proj?view=blame&path=src", "folder"),
    ] {
        let Page { status, body, .. } = Session::get_as(&app, url, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{url}: {body}");
        assert!(body.contains(&format!("is a {what}")), "{url}: {body}");
    }
    let Page { status, body, .. } = Session::get_as(&app, "/team/proj?view=tree&path=vendor", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// git answers for a folder's size and content with its raw listing, so the
/// views of one file have to tell a folder apart themselves. A folder named
/// like an image would otherwise be drawn as one.
#[tokio::test]
async fn a_folder_read_as_a_file_is_a_404() {
    let root = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(root.path()));
    let resolved = gitquarry_core::domain::repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("src/lib.rs", ""), ("shots.png/a.txt", "")], "initial commit")
        .await;
    work.push(&resolved, "refs/heads/main").await;
    let app = gitquarry_webui::webui::router(ctx);

    for url in [
        "/team/proj?view=blob&path=src",
        "/team/proj?view=blob&path=shots.png",
        "/team/proj?view=blob",
        "/team/proj/blob/main/src",
        "/_raw/plain/team/proj?path=src",
        "/_raw/plain/team/proj?path=shots.png",
        "/_raw/plain/team/proj",
        "/_raw/plain/team/proj/refs/heads/main/src",
    ] {
        let Page { status, body, .. } = Session::get_as(&app, url, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{url}: {body}");
        assert!(body.contains("is a folder"), "{url}: {body}");
    }
    let Page { status, body, .. } = Session::get_as(&app, "/team/proj?view=blob&ref=gone", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.contains("is not a branch"), "{body}");
}

#[tokio::test]
async fn a_folder_named_like_the_merge_request_template_prefills_nothing() {
    let root = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(root.path()));
    let resolved = gitquarry_core::domain::repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("MERGE_REQUEST_TEMPLATE.md/inside.txt", "")], "initial commit")
        .await;
    work.push(&resolved, "refs/heads/main").await;
    let app = gitquarry_webui::webui::router(ctx);

    let Page { status, body, .. } = Session::get_as(&app, "/team/proj?view=new_merge", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("inside.txt"), "{body}");
}

/// The tree page names the last commit of each row, whatever its name.
#[tokio::test]
async fn the_tree_page_shows_the_last_commit_of_a_name_git_quotes() {
    let root = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(root.path()));
    let resolved = gitquarry_core::domain::repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("docs/caf\u{e9}.md", "one\n")], "write the menu").await;
    // Newer commits push it out of the page's own list of recent ones.
    for n in 0..12 {
        let content = format!("{n}\n");
        work.commit(&[("docs/log.md", content.as_str())], "later").await;
    }
    work.push(&resolved, "refs/heads/main").await;
    let app = gitquarry_webui::webui::router(ctx);

    let Page { body, .. } = Session::get_as(&app, "/team/proj?view=tree&path=docs", None).await;
    assert!(body.contains("caf\u{e9}.md"), "{body}");
    assert!(body.contains("write the menu"), "{body}");
}
