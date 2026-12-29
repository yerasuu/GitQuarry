//! `/_account/profile`: the logged-in account's avatar and email addresses,
//! driven through `router()` with a real session.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::set_avatar;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::refusing_deletes;
use gitquarry_test_support::{PASSWORD, Session, avatar, ctx, post_form, send, user};
use std::sync::Arc;

/// The page at `uri` for `session`, which must render.
async fn page(app: &axum::Router, session: &Session, uri: &str) -> String {
    let page = session.get(app, uri).await;
    assert_eq!(page.status, StatusCode::OK, "GET {uri}");
    page.body
}

async fn app_with_alice(root: &std::path::Path) -> (axum::Router, Session) {
    let ctx = ctx(root);
    user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::new(ctx));
    let session = Session::login(&app, "alice").await;
    (app, session)
}

/// Regression: `set_email` targets `#primary-email-section`,
/// `add_secondary_email` (alongside `remove_secondary_email`) targets
/// `#secondary-emails-table` — neither can share the other's target, since
/// a page-level fragment swapped into either would corrupt it
/// (`style/app.js`'s `target.replaceWith` taking the whole `<html>` as the
/// replacement). Losing either attribute quietly brings back the browser's
/// "confirm resubmission" dialog on F5.
#[tokio::test]
async fn email_forms_target_their_own_section() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;
    page(&app, &session, "/_account/profile").await;

    let fields = [
        ("csrf", session.csrf.as_str()),
        ("email_action", "add_secondary_email"),
        ("secondary_email", "alt@example.com"),
    ];
    // `x-gq-async` because that is how `style/app.js` sends a `data-async`
    // submit, so only the fragment its target names comes back.
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&fields)
        .finish();
    let request = Request::post("/_account/profile/emails")
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(body))
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::OK);
    let fragment = response.body;
    assert!(
        fragment.starts_with(r#"<div id="secondary-emails-table">"#),
        "{fragment}"
    );
    assert!(fragment.contains("alt@example.com"), "{fragment}");

    let fields = [
        ("csrf", session.csrf.as_str()),
        ("email_action", "set_email"),
        ("email", "alice@example.com"),
        ("reauth", PASSWORD),
    ];
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&fields)
        .finish();
    let request = Request::post("/_account/profile/emails")
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(body))
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::OK);
    let fragment = response.body;
    assert!(
        fragment.starts_with(r#"<div id="primary-email-section">"#),
        "{fragment}"
    );
    assert!(fragment.contains(r#"value="alice@example.com""#), "{fragment}");

    let html = page(&app, &session, "/_account/profile").await;
    assert!(
        html.contains(r##"data-async data-async-target="#primary-email-section""##),
        "{html}"
    );
    // The add form plus the one existing row's remove form.
    assert_eq!(
        html.matches(r##"data-async data-async-target="#secondary-emails-table""##)
            .count(),
        2,
        "{html}"
    );
}

#[tokio::test]
async fn an_email_post_without_the_session_csrf_token_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let fields = [
        ("csrf", "forged"),
        ("email_action", "set_email"),
        ("email", "mallory@example.com"),
    ];
    let response = post_form(&app, "/_account/profile/emails", Some(&session.cookie), &fields).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    let html = page(&app, &session, "/_account/profile").await;
    assert!(!html.contains("mallory@example.com"), "{html}");

    let response = Session::get_as(&app, "/_account/profile", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_login?return_to=/_account/profile");
}

/// The address decides who a sign-in through OIDC is, once that is turned on.
#[tokio::test]
async fn the_primary_address_changes_only_once_its_owner_confirms() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    for (reauth, changed) in [("", false), ("guess", false), (PASSWORD, true)] {
        let fields = [
            ("email_action", "set_email"),
            ("email", "new@example.com"),
            ("reauth", reauth),
        ];
        let html = session.post(&app, "/_account/profile/emails", &fields).await.body;
        assert_eq!(html.contains("flash-ok"), changed, "{reauth:?}: {html}");
        let html = page(&app, &session, "/_account/profile").await;
        assert_eq!(html.contains("new@example.com"), changed, "{reauth:?}: {html}");
    }
}

/// Any difference between the two would tell whether an account exists.
#[tokio::test]
async fn an_account_without_an_avatar_answers_exactly_like_an_unknown_user() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _session) = app_with_alice(dir.path()).await;

    let without = Session::get_as(&app, "/_avatar/alice", None).await;
    let unknown = Session::get_as(&app, "/_avatar/nobody", None).await;
    assert_eq!(without.status, StatusCode::NOT_FOUND);
    assert_eq!(without.status, unknown.status);
    assert_eq!(without.headers, unknown.headers);
    assert_eq!(without.body, unknown.body);
}

#[tokio::test]
async fn an_uploaded_avatar_is_served_and_shown_to_anyone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let source = dir.path().join("upload");
    std::fs::write(&source, b"avatar bytes").unwrap();
    let _ = gitquarry_core::auth::domain::user::set_avatar(
        &ctx,
        "alice",
        "image/png",
        &source,
        gitquarry_i18n::Locale::DEFAULT,
    )
    .await
    .unwrap();

    let image = Session::get_as(&app, "/_avatar/alice", None).await;
    assert_eq!(image.status, StatusCode::OK);
    assert_eq!(image.headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(image.body, "avatar bytes");
    let profile = Session::get_as(&app, "/_profile/alice", None).await;
    assert!(
        profile.body.contains(r#"<img src="/_avatar/alice""#),
        "{}",
        profile.body
    );
}

/// The account still says it has an avatar, but its image is gone or can't be
/// decrypted: an error here would tell that the account exists.
#[tokio::test]
async fn an_unreadable_avatar_answers_exactly_like_an_unknown_user() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let source = dir.path().join("upload");
    std::fs::write(&source, b"avatar bytes").unwrap();
    let _ = gitquarry_core::auth::domain::user::set_avatar(
        &ctx,
        "alice",
        "image/png",
        &source,
        gitquarry_i18n::Locale::DEFAULT,
    )
    .await
    .unwrap();
    let unknown = Session::get_as(&app, "/_avatar/nobody", None).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    let stored = stored_images(&ctx).await.remove(0);
    ctx.backend().put_stream(&stored, &source).await.unwrap();
    let corrupt = Session::get_as(&app, "/_avatar/alice", None).await;
    ctx.avatar_remote()
        .delete_avatar(stored.strip_prefix("avatars/").unwrap())
        .await
        .unwrap();
    let missing = Session::get_as(&app, "/_avatar/alice", None).await;
    for page in [corrupt, missing] {
        assert_eq!(page.status, unknown.status);
        assert_eq!(page.headers, unknown.headers);
        assert_eq!(page.body, unknown.body);
    }
}

/// Saying so would let anyone test whose address has an account here.
#[tokio::test]
async fn an_email_in_use_is_refused_without_saying_it_is_another_users() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    user(&ctx, "alice", false).await;
    gitquarry_test_support::account(&ctx, "bob", Some("bob@example.com")).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "alice").await;

    for fields in [
        &[
            ("email_action", "set_email"),
            ("email", "bob@example.com"),
            ("reauth", PASSWORD),
        ][..],
        &[
            ("email_action", "add_secondary_email"),
            ("secondary_email", "bob@example.com"),
        ],
    ] {
        let html = session.post(&app, "/_account/profile/emails", fields).await.body;
        assert!(html.contains("flash-err"), "{html}");
        assert!(html.contains("check that it is yours"), "{html}");
        assert!(!html.contains("another user"), "{html}");
    }
}

#[tokio::test]
async fn changing_the_own_addresses_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "alice").await;

    for (action, field, email) in [
        ("set_email", "email", "alice@example.com"),
        // Refused, so not entries.
        ("set_email", "email", "nowhere"),
        ("add_secondary_email", "secondary_email", "nowhere"),
        ("add_secondary_email", "secondary_email", "alice@old.example"),
        ("remove_secondary_email", "secondary_email", "alice@old.example"),
    ] {
        let fields = [("email_action", action), (field, email), ("reauth", PASSWORD)];
        session.post(&app, "/_account/profile/emails", &fields).await;
    }

    let mut entries = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    entries.reverse();
    assert!(
        entries
            .iter()
            .all(|entry| entry.actor == "alice" && entry.target == "alice")
    );
    let found: Vec<_> = entries.iter().map(|entry| entry.action.as_str()).collect();
    assert_eq!(
        found,
        [
            "user.set_email",
            "user.add_secondary_email",
            "user.remove_secondary_email"
        ]
    );
}

/// The least that is taken for a PNG.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n rest of the image";

/// Another request changes the account between the read of `path` and its write:
/// nothing was saved, so neither the page nor the audit log may say so.
async fn a_conflicting_avatar_change(path: &str, upload: bool) {
    let dir = tempfile::tempdir().unwrap();
    let seeded = ctx(dir.path());
    user(&seeded, "alice", false).await;
    let source = dir.path().join("upload");
    std::fs::write(&source, PNG).unwrap();
    if !upload {
        let _ = set_avatar(&seeded, "alice", "image/png", &source, Locale::DEFAULT)
            .await
            .unwrap();
    }
    let (backend, cipher) = (Arc::clone(&seeded.backend), Arc::clone(&seeded.cipher));
    let racing = Arc::new(Interrupted::new(
        Arc::clone(&seeded.backend),
        Before::Put,
        ".conf/users/alice.json",
        async move {
            let (user, etag) = access::get_user(backend.as_ref(), &cipher, "alice").await.unwrap();
            let mut user = user.unwrap();
            user.theme_default = "dark".to_string();
            let put = access::put_user(backend.as_ref(), &cipher, &user, etag.as_deref()).await;
            assert_eq!(put.unwrap(), Cas::Ok);
        },
    ));
    let ctx = Arc::new(AppContext {
        backend: Arc::clone(&racing) as Arc<dyn Backend>,
        ..seeded
    });
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "alice").await;
    assert!(!racing.happened().await);

    let response = if upload {
        let mut body = format!(
            "--gq\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\n{}\r\n\
             --gq\r\nContent-Disposition: form-data; name=\"avatar\"; filename=\"a.png\"\r\n\r\n",
            session.csrf
        )
        .into_bytes();
        body.extend_from_slice(PNG);
        body.extend_from_slice(b"\r\n--gq--\r\n");
        let request = Request::post(path)
            .header(header::COOKIE, &session.cookie)
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=gq")
            .body(Body::from(body))
            .unwrap();
        send(&app, request).await
    } else {
        session.post(&app, path, &[]).await
    };

    assert!(racing.happened().await);
    assert_eq!(response.location(), "/_account/profile");
    let cookies = format!("{}; {}", session.cookie, response.cookie("gq_flash"));
    let html = Session::get_as(&app, "/_account/profile", Some(&cookies)).await.body;
    assert!(html.contains("flash-err"), "{html}");
    let (user, _etag) = access::get_user(ctx.backend.as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert_eq!(user.unwrap().avatar_content_type.is_some(), !upload);
    let audited = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    assert!(
        audited.iter().all(|entry| !entry.action.starts_with("avatar.")),
        "{audited:?}"
    );
}

#[tokio::test]
async fn an_avatar_that_lost_to_another_change_is_not_told_as_saved() {
    a_conflicting_avatar_change("/_account/profile", true).await;
}

#[tokio::test]
async fn an_avatar_removal_that_lost_to_another_change_is_not_told_as_done() {
    a_conflicting_avatar_change("/_account/profile/delete", false).await;
}

/// The account has no avatar any more, but its image is still stored.
#[tokio::test]
async fn an_avatar_removal_whose_image_the_bucket_keeps_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(refusing_deletes(ctx(dir.path()), "avatars/"));
    user(&ctx, "alice", false).await;
    avatar(&ctx, "alice").await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "alice").await;

    let response = session.post(&app, "/_account/profile/delete", &[]).await;

    assert_eq!(response.location(), "/_account/profile");
    let cookies = format!("{}; {}", session.cookie, response.cookie("gq_flash"));
    let html = Session::get_as(&app, "/_account/profile", Some(&cookies)).await.body;
    assert!(html.contains("flash-err") && html.contains("its image"), "{html}");
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert_eq!(user.unwrap().avatar_content_type, None);
    let audited = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    assert!(
        audited.iter().any(|entry| entry.action == "avatar.remove"),
        "{audited:?}"
    );
}

async fn stored_images(ctx: &AppContext) -> Vec<String> {
    let stored = ctx.backend().list_prefix("avatars/").await.unwrap();
    stored.into_iter().map(|(key, _size)| key).collect()
}

/// Uploads a second image while another request changes the account, over a
/// `first` one or none: what is stored and served has to stay as it was.
async fn an_upload_that_loses(first: Option<&str>) {
    let dir = tempfile::tempdir().unwrap();
    let seeded = ctx(dir.path());
    user(&seeded, "alice", false).await;
    let source = dir.path().join("upload");
    if let Some(first) = first {
        std::fs::write(&source, first).unwrap();
        let set = set_avatar(&seeded, "alice", "image/png", &source, Locale::DEFAULT).await;
        assert_eq!(set.unwrap(), Cas::Ok);
    }
    let before = stored_images(&seeded).await;
    assert_eq!(before.len(), usize::from(first.is_some()));

    let (backend, cipher) = (Arc::clone(&seeded.backend), Arc::clone(&seeded.cipher));
    let racing = Interrupted::new(
        Arc::clone(&seeded.backend),
        Before::Put,
        ".conf/users/alice.json",
        async move {
            let (user, etag) = access::get_user(backend.as_ref(), &cipher, "alice").await.unwrap();
            let mut user = user.unwrap();
            user.theme_default = "dark".to_string();
            let put = access::put_user(backend.as_ref(), &cipher, &user, etag.as_deref()).await;
            assert_eq!(put.unwrap(), Cas::Ok);
        },
    );
    let ctx = Arc::new(AppContext {
        backend: Arc::new(racing),
        ..seeded
    });
    std::fs::write(&source, "second").unwrap();
    let set = set_avatar(&ctx, "alice", "image/webp", &source, Locale::DEFAULT).await;
    assert_eq!(set.unwrap(), Cas::Conflict);

    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let image = Session::get_as(&app, "/_avatar/alice", None).await;
    match first {
        Some(first) => assert_eq!(image.body, first),
        None => assert_eq!(image.status, StatusCode::NOT_FOUND),
    }
    assert_eq!(stored_images(&ctx).await, before);
}

#[tokio::test]
async fn an_upload_that_lost_to_another_change_does_not_replace_the_image() {
    an_upload_that_loses(Some("first")).await;
}

#[tokio::test]
async fn an_upload_that_lost_to_another_change_leaves_no_image_behind() {
    an_upload_that_loses(None).await;
}

#[tokio::test]
async fn a_new_avatar_and_a_removal_delete_the_image_they_replace() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let source = dir.path().join("upload");
    // As 0.7.0 stored it: named after the user, whose record doesn't say.
    std::fs::write(&source, "earlier version").unwrap();
    ctx.avatar_remote().upload_avatar("alice", &source).await.unwrap();
    let backend = ctx.backend();
    let (alice, etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    let mut alice = alice.unwrap();
    alice.avatar_content_type = Some("image/png".to_string());
    let put = access::put_user(backend.as_ref(), &ctx.cipher, &alice, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);
    let image = Session::get_as(&app, "/_avatar/alice", None).await;
    assert_eq!(image.body, "earlier version");

    for bytes in ["second", "third"] {
        std::fs::write(&source, bytes).unwrap();
        let set = set_avatar(&ctx, "alice", "image/webp", &source, Locale::DEFAULT).await;
        assert_eq!(set.unwrap(), Cas::Ok);
        let image = Session::get_as(&app, "/_avatar/alice", None).await;
        assert_eq!(image.body, bytes);
        assert_eq!(image.headers[header::CONTENT_TYPE], "image/webp");
        assert_eq!(stored_images(&ctx).await.len(), 1);
    }
    let removed = gitquarry_core::auth::domain::user::remove_avatar(&ctx, "alice", Locale::DEFAULT).await;
    assert_eq!(removed.unwrap(), Cas::Ok);
    assert!(stored_images(&ctx).await.is_empty());
}
