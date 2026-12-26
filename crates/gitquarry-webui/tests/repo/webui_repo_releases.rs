//! The `releases` tab and a release's own page: who sees drafts and the
//! write forms, what the tag field suggests, and how assets are labelled.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access::get_user;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::release::hold_asset_room;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::remote::{AssetMeta, ReleaseMeta};
use gitquarry_core::storage::settings;
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{Page, Session, Work, ctx, git, post_form};
use std::sync::Arc;

async fn get(app: &Router, uri: &str, cookie: &str) -> Page {
    Session::get_as(app, uri, Some(cookie)).await
}

struct Repo {
    _dirs: (tempfile::TempDir, Work),
    ctx: Arc<AppContext>,
    resolved: ResolvedRepo,
    app: Router,
}

/// Public `team/proj` with one commit on `main`, tagged with each of `tags`.
/// Nothing is requested yet, so releases put on `resolved` afterwards are
/// what the first page load sees.
async fn repo(tags: &[&str]) -> Repo {
    let root = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(root.path()));
    let resolved = gitquarry_core::domain::repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "hi\n")], "init").await;
    for tag in tags {
        git(work.path(), &["tag", tag]).await;
    }
    work.push(&resolved, "refs/heads/main").await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    Repo {
        _dirs: (root, work),
        ctx,
        resolved,
        app,
    }
}

/// `signature`: `None` unsigned, `Some(verified)` signed.
fn asset(filename: &str, sha_char: &str, signature: Option<bool>) -> AssetMeta {
    AssetMeta {
        filename: filename.to_string(),
        size: 100,
        sha256: sha_char.repeat(64),
        uploaded_at: "2024-01-01T00:00:00Z".to_string(),
        uploaded_by: "alice".to_string(),
        signature: signature.map(|_| "-----BEGIN PGP SIGNATURE-----...".to_string()),
        signature_verified: signature.unwrap_or(false),
        object: None,
    }
}

async fn put_release(r: &Repo, tag: &str, title: &str, is_draft: bool, assets: Vec<AssetMeta>) {
    let release = ReleaseMeta {
        tag: tag.to_string(),
        title: title.to_string(),
        notes: "**bold** notes".to_string(),
        assets,
        created_at: "2024-01-01T00:00:00Z".to_string(),
        created_by: "alice".to_string(),
        is_prerelease: false,
        is_draft,
        updated_at: None,
    };
    let _ = r.resolved.remote.put_release(&release, None).await.unwrap();
}

/// A logged-in `username` holding `perm` on `team/proj`.
async fn session_with(r: &Repo, username: &str, perm: Permission) -> String {
    gitquarry_test_support::user(&r.ctx, username, false).await;
    let _ = user::set_repo_perm(&r.ctx, username, "team/proj", Some(perm), Locale::En)
        .await
        .unwrap();
    Session::login(&r.app, username).await.cookie
}

#[tokio::test]
async fn releases_list_shows_hint_when_empty() {
    let r = repo(&[]).await;
    let Page { status, body: html, .. } = get(&r.app, "/team/proj?view=releases", "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("no releases yet"), "{html}");
}

#[tokio::test]
async fn releases_list_shows_each_release_and_no_form_to_an_anonymous_viewer() {
    let r = repo(&["v1.0"]).await;
    put_release(&r, "v1.0", "First release", false, Vec::new()).await;
    let Page { body: html, .. } = get(&r.app, "/team/proj?view=releases", "").await;
    assert!(html.contains("First release"), "{html}");
    assert!(!html.contains(r#"action="/_releases/create/"#), "{html}");
    assert!(!html.contains("generate notes from commits"), "{html}");
}

#[tokio::test]
async fn drafts_stay_hidden_from_an_anonymous_viewer() {
    let r = repo(&["v1.0"]).await;
    put_release(&r, "v1.0", "Unpublished", true, Vec::new()).await;

    let Page { body: html, .. } = get(&r.app, "/team/proj?view=releases", "").await;
    assert!(!html.contains("Unpublished"), "{html}");
    assert!(html.contains("no releases yet"), "{html}");

    // Same answer as a tag with no release at all: it doesn't even leak that
    // one is pending.
    let Page { status, body: html, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!html.contains("Unpublished"), "{html}");
}

#[tokio::test]
async fn a_reader_without_write_sees_no_draft_and_no_form() {
    let r = repo(&["v1.0"]).await;
    put_release(&r, "v1.0", "Unpublished", true, Vec::new()).await;
    let bob = session_with(&r, "bob", Permission::Reporter).await;

    let Page { body: html, .. } = get(&r.app, "/team/proj?view=releases", &bob).await;
    assert!(!html.contains("Unpublished"), "{html}");
    assert!(!html.contains(r#"action="/_releases/create/"#), "{html}");
    let Page { status, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", &bob).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_writer_sees_drafts_and_the_write_forms() {
    let r = repo(&["v1.0"]).await;
    put_release(&r, "v1.0", "Unpublished", true, Vec::new()).await;
    let alice = session_with(&r, "alice", Permission::Developer).await;

    let Page { body: html, .. } = get(&r.app, "/team/proj?view=releases", &alice).await;
    assert!(html.contains("Unpublished"), "{html}");
    assert!(html.contains(r#"action="/_releases/create/team/proj""#), "{html}");
    assert!(html.contains("generate notes from commits"), "{html}");
    let Page { status, body: html, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", &alice).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains(r#"action="/_releases/edit/team/proj""#), "{html}");
}

/// The generated-notes round trip re-renders the create form with whatever
/// was typed filled back in, so it must never render for someone who
/// couldn't have submitted that form.
#[tokio::test]
async fn generate_notes_never_echoes_a_prefill_to_someone_without_write() {
    let r = repo(&["v1.0"]).await;
    let leaked = [
        ("tag", "v1.0"),
        ("title", "leaked title"),
        ("notes", "leaked notes text"),
    ];

    let Page {
        status,
        headers,
        body: html,
    } = post_form(&r.app, "/_releases/generate_notes/team/proj", None, &leaked).await;
    assert!(status.is_redirection(), "{status}");
    assert!(
        headers[header::LOCATION].to_str().unwrap().starts_with("/_login"),
        "{headers:?}"
    );
    assert!(!html.contains("leaked"), "{html}");

    let bob = session_with(&r, "bob", Permission::Reporter).await;
    let csrf = get(&r.app, "/team/proj?view=releases", &bob).await.csrf();
    let mut fields = leaked.to_vec();
    fields.push(("csrf", &csrf));
    let Page { status, body: html, .. } =
        post_form(&r.app, "/_releases/generate_notes/team/proj", Some(&bob), &fields).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!html.contains("leaked"), "{html}");
}

#[tokio::test]
async fn the_tag_field_suggests_only_tags_without_a_release_yet() {
    let r = repo(&["v0.2.0", "v0.1.0", "v0.3.0"]).await;
    put_release(&r, "v0.1.0", "Old", false, Vec::new()).await;
    let alice = session_with(&r, "alice", Permission::Developer).await;

    let Page { body: html, .. } = get(&r.app, "/team/proj?view=releases", &alice).await;
    let start = html.find(r#"<datalist id="release-tags">"#).unwrap();
    let datalist = &html[start..start + html[start..].find("</datalist>").unwrap()];
    // Branches aren't candidates, a tag that already has a release isn't
    // either (it would only earn the "already has a release" rejection),
    // and what's left comes back sorted rather than in manifest order.
    let suggested: Vec<&str> = datalist
        .split(r#"<option value=""#)
        .skip(1)
        .map(|rest| &rest[..rest.find('"').unwrap()])
        .collect();
    assert_eq!(suggested, ["v0.2.0", "v0.3.0"]);
}

#[tokio::test]
async fn the_tag_field_suggests_nothing_when_every_tag_is_released() {
    let r = repo(&["v1.0.0"]).await;
    put_release(&r, "v1.0.0", "Only", false, Vec::new()).await;
    let alice = session_with(&r, "alice", Permission::Developer).await;
    let Page { body: html, .. } = get(&r.app, "/team/proj?view=releases", &alice).await;
    assert!(html.contains(r#"<datalist id="release-tags"></datalist>"#), "{html}");
}

#[tokio::test]
async fn release_detail_404s_without_a_release() {
    let r = repo(&["v1.0"]).await;
    let Page { status, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn release_detail_labels_the_generated_source_assets_but_not_a_regular_one() {
    let r = repo(&["v1.0"]).await;
    // Release creation generates and uploads these two in the background;
    // pre-seeded here as ordinary assets to exercise the label matching.
    let tar_gz = gitquarry_core::git::browse::archive_filename("team/proj", "v1.0", "tar.gz");
    let zip = gitquarry_core::git::browse::archive_filename("team/proj", "v1.0", "zip");
    put_release(
        &r,
        "v1.0",
        "First release",
        false,
        vec![
            asset(&tar_gz, "a", None),
            asset(&zip, "b", None),
            asset("notes.pdf", "c", None),
        ],
    )
    .await;

    let Page { status, body: html, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(!html.contains("no longer exists on this repo"), "{html}");
    assert!(html.contains("Source code (tar.gz)"), "{html}");
    assert!(html.contains("Source code (zip)"), "{html}");
    // A regular asset keeps its own filename, not a generic label.
    assert!(html.contains("notes.pdf"), "{html}");
    // Real size/sha256 cells, like any other asset — not blank.
    assert!(html.contains("<td>100</td>"), "{html}");
    assert!(html.contains(&"a".repeat(6)), "{html}");
    // Downloads from stored bytes (the real asset route), not the on-demand
    // snapshot route.
    assert!(html.contains("/_raw/release_asset/"), "{html}");
    assert!(!html.contains("/_raw/snapshot/"), "{html}");
}

#[tokio::test]
async fn release_detail_badges_a_signed_asset_by_whether_it_verified() {
    let r = repo(&["v1.0"]).await;
    put_release(
        &r,
        "v1.0",
        "First release",
        false,
        vec![
            asset("asset-good.bin", "a", Some(true)),
            asset("asset-bad.bin", "b", Some(false)),
            asset("asset-plain.bin", "c", None),
        ],
    )
    .await;

    let Page { body: html, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", "").await;
    let row = |name: &str| html.split("<tr>").find(|r| r.contains(name)).unwrap().to_string();
    assert!(row("asset-good.bin").contains("signature verified"), "{html}");
    assert!(row("asset-bad.bin").contains("signature not verified"), "{html}");
    assert!(!row("asset-plain.bin").contains("signature"), "{html}");
}

/// The push stored the tag from a process of its own, and the server's cache still
/// has the refs from before.
#[tokio::test]
async fn a_release_of_a_tag_just_pushed_is_not_shown_without_it() {
    let r = repo(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(AppContext {
        backend: Arc::new(s3db::CachedBackend::new(r.ctx.backend(), s3db::CacheConfig::default())),
        ..ctx(dir.path())
    });
    server.remote_for_uid(&r.resolved.uid).get_manifest().await.unwrap();
    let work = &r._dirs.1;
    git(work.path(), &["tag", "v1.0"]).await;
    work.push(&r.resolved, "refs/heads/main").await;
    put_release(&r, "v1.0", "First release", false, Vec::new()).await;

    let app = gitquarry_webui::webui::router(server);
    let Page { status, body: html, .. } = get(&app, "/team/proj?view=release&tag=v1.0", "").await;

    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(!html.contains("no longer exists on this repo"), "{html}");
}

#[tokio::test]
async fn release_detail_notes_a_dangling_tag_without_hiding_the_release() {
    // No `v1.0` tag pushed at all — the "dangling" case.
    let r = repo(&[]).await;
    put_release(&r, "v1.0", "First release", false, vec![asset("a.bin", "a", None)]).await;

    let Page { status, body: html, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("no longer exists on this repo"), "{html}");
    assert!(html.contains("<strong>bold</strong>"), "{html}");
    assert!(html.contains("a.bin"), "{html}");
    // Anonymous viewer: no edit/delete/upload forms.
    assert!(!html.contains(r#"action="/_releases/edit/"#), "{html}");
    assert!(!html.contains(r#"action="/_releases/asset_upload/"#), "{html}");
    assert!(!html.contains(r#"action="/_releases/delete/"#), "{html}");
}

/// The detail page's upload form as a browser sends it: `csrf`, `tag`, then
/// `file` holding `content` as `filename`.
async fn upload_asset(r: &Repo, session: &gitquarry_test_support::Session, filename: &str, content: &[u8]) -> Page {
    upload_signed_asset(r, session, filename, content, "").await
}

/// [`upload_asset`] with `signature` typed into the form's textarea.
async fn upload_signed_asset(
    r: &Repo,
    session: &gitquarry_test_support::Session,
    filename: &str,
    content: &[u8],
    signature: &str,
) -> Page {
    let boundary = "gitquarry-test-boundary";
    let mut body = Vec::with_capacity(content.len() + 512);
    for (name, value) in [
        ("csrf", session.csrf.as_str()),
        ("tag", "v1.0"),
        ("signature", signature),
    ] {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(content);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = axum::http::Request::post("/_releases/asset_upload/team/proj")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .header(header::COOKIE, &session.cookie)
        .body(axum::body::Body::from(body))
        .unwrap();
    gitquarry_test_support::send(&r.app, request).await
}

#[tokio::test]
async fn an_asset_larger_than_axums_default_body_limit_uploads() {
    let r = repo(&["v1.0"]).await;
    put_release(&r, "v1.0", "First release", false, Vec::new()).await;
    gitquarry_test_support::user(&r.ctx, "alice", false).await;
    let _ = user::set_repo_perm(&r.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let alice = gitquarry_test_support::Session::login(&r.app, "alice").await;

    let Page { status, body, .. } = upload_asset(&r, &alice, "big.bin", &vec![7u8; 3 * 1024 * 1024]).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let Page { body: html, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", "").await;
    assert!(html.contains("big.bin"), "{html}");
}

/// The form counts what another upload to the same owner is still storing.
#[tokio::test]
async fn an_asset_does_not_take_the_quota_another_upload_holds() {
    let r = repo(&["v1.0"]).await;
    put_release(&r, "v1.0", "First release", false, Vec::new()).await;
    gitquarry_test_support::user(&r.ctx, "alice", false).await;
    let _ = user::set_repo_perm(&r.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let backend = r.ctx.backend();
    let (alice, _etag) = get_user(backend.as_ref(), &r.ctx.cipher, "alice").await.unwrap();
    let alice = OwnerRef::User(alice.unwrap().uid);
    let (mut config, etag) = r.resolved.remote.get_repo_config().await.unwrap();
    config.owner = Some(alice.clone());
    let _ = settings::put_repo_config(
        backend.as_ref(),
        r.resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &r.ctx.cipher,
    )
    .await
    .unwrap();
    settings::add_owner_index(backend.as_ref(), &r.ctx.cipher, &alice, &r.resolved.uid).await;
    let used = settings::sum_owner_repo_bytes(backend.as_ref(), &r.ctx.cipher, &alice)
        .await
        .unwrap();
    let _ = user::set_storage_quota(&r.ctx, "alice", Some(used + 7), Locale::En)
        .await
        .unwrap();
    let session = Session::login(&r.app, "alice").await;

    let other = hold_asset_room(&r.ctx, &r.resolved, 4, Locale::En).await.unwrap();
    upload_asset(&r, &session, "a.bin", b"four").await;
    let (release, _etag) = r.resolved.remote.get_release("v1.0").await.unwrap();
    assert!(release.assets.is_empty(), "stored past the quota");

    drop(other);
    let page = upload_asset(&r, &session, "a.bin", b"four").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let (release, _etag) = r.resolved.remote.get_release("v1.0").await.unwrap();
    assert_eq!(release.assets.len(), 1);
}

/// Decision #278: `/_tags/delete` refuses a tag while its release exists,
/// with a flash on the refs tab (a toast on the async path), and deletes it
/// once the release is gone.
#[tokio::test]
async fn a_tag_with_a_release_is_deleted_only_after_its_release() {
    let r = repo(&["v1.0"]).await;
    put_release(&r, "v1.0", "First release", false, Vec::new()).await;
    gitquarry_test_support::user(&r.ctx, "alice", false).await;
    let _ = user::set_repo_perm(&r.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let alice = Session::login(&r.app, "alice").await;
    let refused = |html: &str| {
        [Locale::Es, Locale::En]
            .into_iter()
            .any(|l| html.contains(&gitquarry_i18n::shared::repo::tag_has_release(l, "v1.0")))
    };
    let has_tag = || async {
        let (manifest, _etag) = r.resolved.remote.get_manifest().await.unwrap();
        manifest.refs.contains_key("refs/tags/v1.0")
    };

    let page = alice.post(&r.app, "/_tags/delete/team/proj", &[("tag", "v1.0")]).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location(), "/team/proj?view=refs");
    let landed = get(
        &r.app,
        page.location(),
        &format!("{}; {}", alice.cookie, page.cookie("gq_flash")),
    )
    .await;
    assert!(refused(&landed.body), "{}", landed.body);
    assert!(has_tag().await);

    let request = axum::http::Request::post("/_tags/delete/team/proj")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, &alice.cookie)
        .header("x-gq-async", "1")
        .body(axum::body::Body::from(format!("csrf={}&tag=v1.0", alice.csrf)))
        .unwrap();
    let toast = gitquarry_test_support::send(&r.app, request).await;
    assert_eq!(toast.status, StatusCode::BAD_REQUEST, "{}", toast.body);
    assert!(refused(&toast.body), "{}", toast.body);
    assert!(has_tag().await);

    let page = alice
        .post(&r.app, "/_releases/delete/team/proj", &[("tag", "v1.0")])
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let page = alice.post(&r.app, "/_tags/delete/team/proj", &[("tag", "v1.0")]).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(!refused(&page.body));
    assert!(!has_tag().await);
}

/// Regression for #398: a refused write used to answer 403 on a private
/// repo the caller can't see and 404 on one that doesn't exist, which told
/// an outsider which private repos exist.
#[tokio::test]
async fn ref_and_release_writes_404_for_an_outsider_on_a_private_repo() {
    let r = repo(&["v1.0"]).await;
    let (mut config, etag) = r.resolved.remote.get_repo_config().await.unwrap();
    config.visibility = Visibility::Private;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        r.ctx.backend().as_ref(),
        r.resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &r.ctx.cipher,
    )
    .await
    .unwrap();
    gitquarry_test_support::user(&r.ctx, "mallory", false).await;
    let mallory = Session::login(&r.app, "mallory").await;
    let refusal = gitquarry_i18n::shared::repo::write_permission_required(Locale::En);

    for (route, fields) in [
        ("/_releases/delete/team/proj", &[("tag", "v1.0")][..]),
        ("/_tags/create/team/proj", &[("tag", "v2.0"), ("source", "main")][..]),
        ("/_tags/delete/team/proj", &[("tag", "v1.0")][..]),
        ("/_branches/delete/team/proj", &[("branch", "main")][..]),
    ] {
        let page = mallory.post(&r.app, route, fields).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{route}: {}", page.body);
        assert!(!page.body.contains(&refusal), "{route}: {}", page.body);
    }

    // Anonymous, the settings view redirected to the login page only for a
    // private repo that exists.
    let page = get(&r.app, "/team/proj?view=settings", "").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    // A reader who can see the repo is still told why the write failed.
    let bob = session_with(&r, "bob", Permission::Reporter).await;
    let csrf = get(&r.app, "/team/proj?view=releases", &bob).await.csrf();
    let page = post_form(
        &r.app,
        "/_releases/delete/team/proj",
        Some(&bob),
        &[("tag", "v1.0"), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
}

/// The release pages 404 a draft for whoever couldn't publish it; the raw
/// asset route answers the same way for its files, so a guessed URL can't
/// fetch what the pages hide.
#[tokio::test]
async fn a_draft_asset_downloads_only_for_a_writer() {
    let r = repo(&["v1.0"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join("payload.bin");
    std::fs::write(&file, b"unpublished bytes").unwrap();
    r.resolved
        .remote
        .upload_asset("v1.0", "payload.bin", &file)
        .await
        .unwrap();
    put_release(&r, "v1.0", "Unpublished", true, vec![asset("payload.bin", "a", None)]).await;
    let uri = "/_raw/release_asset/team/proj?tag=v1.0&filename=payload.bin";

    let anonymous = get(&r.app, uri, "").await;
    assert_eq!(anonymous.status, StatusCode::NOT_FOUND);
    assert!(!anonymous.body.contains("unpublished bytes"));
    let bob = session_with(&r, "bob", Permission::Reporter).await;
    let reader = get(&r.app, uri, &bob).await;
    assert_eq!(reader.status, StatusCode::NOT_FOUND);
    assert!(!reader.body.contains("unpublished bytes"));

    let alice = session_with(&r, "alice", Permission::Developer).await;
    let writer = get(&r.app, uri, &alice).await;
    assert_eq!(writer.status, StatusCode::OK, "{}", writer.body);
    assert_eq!(writer.body, "unpublished bytes");

    let (mut release, etag) = r.resolved.remote.get_release("v1.0").await.unwrap();
    release.is_draft = false;
    let _ = r.resolved.remote.put_release(&release, etag.as_deref()).await.unwrap();
    let published = get(&r.app, uri, "").await;
    assert_eq!(published.status, StatusCode::OK);
    assert_eq!(published.body, "unpublished bytes");
}

/// A logged-in developer of `team/proj`.
async fn developer(r: &Repo) -> gitquarry_test_support::Session {
    gitquarry_test_support::user(&r.ctx, "alice", false).await;
    let _ = user::set_repo_perm(&r.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    gitquarry_test_support::Session::login(&r.app, "alice").await
}

async fn stored(r: &Repo) -> ReleaseMeta {
    r.resolved.remote.get_release("v1.0").await.unwrap().0
}

/// Browsers submit a textarea's line breaks as CRLF, which was stored as
/// sent (#1077).
#[tokio::test]
async fn release_forms_store_line_breaks_as_lf() {
    let r = repo(&["v1.0"]).await;
    let alice = developer(&r).await;
    let post = async |path: &str, notes: &str| {
        let page = alice.post(&r.app, path, &[("tag", "v1.0"), ("notes", notes)]).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{path}: {}", page.body);
    };

    post("/_releases/create/team/proj", "a\r\nb").await;
    assert_eq!(stored(&r).await.notes, "a\nb");

    post("/_releases/edit/team/proj", "c\r\nd").await;
    assert_eq!(stored(&r).await.notes, "c\nd");

    let signature = "-----BEGIN PGP SIGNATURE-----\r\n\r\nabc\r\n-----END PGP SIGNATURE-----";
    let Page { status, body, .. } = upload_signed_asset(&r, &alice, "a.bin", b"a", signature).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let release = stored(&r).await;
    let asset = release.assets.iter().find(|asset| asset.filename == "a.bin").unwrap();
    assert_eq!(asset.signature, Some(signature.replace("\r\n", "\n")));
}

/// The HTML parser drops a newline right after `<textarea>`, so notes that
/// start with one lost it on the next save (#1077).
#[tokio::test]
async fn the_release_forms_keep_a_leading_newline_of_the_notes() {
    let r = repo(&["v1.0"]).await;
    let alice = developer(&r).await;
    let fields = [("tag", "v1.0"), ("notes", "\nfirst")];
    let page = alice.post(&r.app, "/_releases/create/team/proj", &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);

    let Page { body: html, .. } = get(&r.app, "/team/proj?view=release&tag=v1.0", &alice.cookie).await;
    assert!(html.contains(">\n\nfirst</textarea>"), "{html}");

    // The refused second create hands the typed notes back.
    let page = alice.post(&r.app, "/_releases/create/team/proj", &fields).await;
    assert!(page.body.contains(">\n\nfirst</textarea>"), "{}", page.body);
}

/// The release lists it no more, so the audit trail says so, but its bytes stay.
#[tokio::test]
async fn a_deleted_asset_the_bucket_keeps_is_not_shown_as_done() {
    let r = repo(&["v1.0"]).await;
    let file = r._dirs.0.path().join("payload");
    std::fs::write(&file, b"payload").unwrap();
    r.resolved
        .remote
        .upload_asset("v1.0", "payload.bin", &file)
        .await
        .unwrap();
    put_release(&r, "v1.0", "First", false, vec![asset("payload.bin", "a", None)]).await;
    developer(&r).await;
    let dir = tempfile::tempdir().unwrap();
    let refusing = Arc::new(AppContext {
        backend: Undeletable::over(Arc::clone(&r.ctx.backend), "repos/"),
        ..ctx(dir.path())
    });
    let app = gitquarry_webui::webui::router(Arc::clone(&refusing));
    let session = Session::login(&app, "alice").await;

    let fields = [("tag", "v1.0"), ("filename", "payload.bin")];
    let page = session.post(&app, "/_releases/asset_delete/team/proj", &fields).await;

    let back = page.location().to_string();
    let cookies = format!("{}; {}", session.cookie, page.cookie("gq_flash"));
    let html = get(&app, &back, &cookies).await.body;
    assert!(
        html.contains("flash-err") && html.contains("still in the bucket") && html.contains("gitquarry fsck --apply"),
        "{html}"
    );
    assert!(stored(&r).await.assets.is_empty());
    let audited = gitquarry_core::storage::audit::list_recent(&refusing.backend(), &refusing.cipher)
        .await
        .unwrap();
    assert!(
        audited.iter().any(|entry| entry.action == "release.asset.remove"),
        "{audited:?}"
    );
}

/// An archived repo is read-only for its releases as it is for a push
/// (#1167): every form answers `403` and the pages offer none of them, but
/// whoever could publish a draft still sees it.
#[tokio::test]
async fn an_archived_repo_takes_no_release_change_and_shows_no_form() {
    let r = repo(&["v1.0", "v2.0"]).await;
    put_release(&r, "v1.0", "Unpublished", true, vec![asset("tool.bin", "a", None)]).await;
    gitquarry_test_support::user(&r.ctx, "alice", false).await;
    let _ = user::set_repo_perm(&r.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let alice = Session::login(&r.app, "alice").await;
    gitquarry_test_support::set_archived(&r.ctx, &r.resolved, true).await;

    // First, since before the fix the delete below would leave no release for it.
    let mut answers = vec![("asset_upload", upload_asset(&r, &alice, "x.bin", b"x").await)];
    for (action, fields) in [
        ("create", vec![("tag", "v2.0"), ("title", "Second")]),
        ("generate_notes", vec![("tag", "v2.0")]),
        ("edit", vec![("tag", "v1.0"), ("title", "Renamed")]),
        ("asset_delete", vec![("tag", "v1.0"), ("filename", "tool.bin")]),
        ("delete", vec![("tag", "v1.0")]),
    ] {
        let page = alice
            .post(&r.app, &format!("/_releases/{action}/team/proj"), &fields)
            .await;
        answers.push((action, page));
    }
    let mut accepted = Vec::new();
    for (action, page) in answers {
        if page.status != StatusCode::FORBIDDEN {
            accepted.push(format!("{action}: {}", page.status));
            continue;
        }
        assert!(page.body.contains("archived"), "{action}: {}", page.body);
    }
    for path in ["/team/proj?view=releases", "/team/proj?view=release&tag=v1.0"] {
        let html = get(&r.app, path, &alice.cookie).await.body;
        if !html.contains("Unpublished") {
            accepted.push(format!("{path} doesn't show the draft"));
        }
        if html.contains(r#"action="/_releases/"#) {
            accepted.push(format!("{path} still offers a form"));
        }
    }
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
    let (stored, _) = r.resolved.remote.get_release("v1.0").await.unwrap();
    assert_eq!((stored.title.as_str(), stored.assets.len()), ("Unpublished", 1));
    assert_eq!(r.resolved.remote.list_release_tags().await.unwrap(), ["v1.0"]);

    gitquarry_test_support::set_archived(&r.ctx, &r.resolved, false).await;
    let html = get(&r.app, "/team/proj?view=releases", &alice.cookie).await.body;
    assert!(html.contains(r#"action="/_releases/create/"#), "{html}");
    let fields = [("tag", "v1.0"), ("title", "Renamed")];
    let edited = alice.post(&r.app, "/_releases/edit/team/proj", &fields).await;
    assert_eq!(edited.status, StatusCode::SEE_OTHER, "{}", edited.body);
}
