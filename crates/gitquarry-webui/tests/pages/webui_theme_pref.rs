//! The topbar's light/dark toggle and `/_prefs/theme`, driven through
//! `webui::router` the way a browser reaches them.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_test_support::{Page, Session, ctx, send};
use std::sync::Arc;

/// A router over a fresh bucket holding one empty `acme/proj`: its about
/// tab is a real page rendered through `layout`'s topbar.
async fn app_with_repo(root: &std::path::Path) -> axum::Router {
    let ctx = ctx(root);
    gitquarry_test_support::repo(&ctx, "acme/proj").await;
    gitquarry_webui::webui::router(Arc::new(ctx))
}

async fn about_page(app: &axum::Router, cookie: Option<&str>) -> String {
    let page = Session::get_as(app, "/acme/proj?view=about", cookie).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

async fn toggle(app: &axum::Router, referer: Option<&str>) -> Page {
    let mut request = Request::post("/_prefs/theme")
        .header(header::HOST, "gitquarry.example")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(referer) = referer {
        request = request.header(header::REFERER, referer);
    }
    send(app, request.body(Body::from("theme=dark")).unwrap()).await
}

#[tokio::test]
async fn html_data_theme_follows_the_explicit_cookie_only() {
    let dir = tempfile::tempdir().unwrap();
    let app = app_with_repo(dir.path()).await;

    assert!(
        about_page(&app, Some("theme=dark"))
            .await
            .contains(r#"data-theme="dark""#)
    );
    assert!(
        about_page(&app, Some("theme=light"))
            .await
            .contains(r#"data-theme="light""#)
    );
    // No cookie, or a garbage value: no attribute at all, so
    // `prefers-color-scheme` still decides.
    assert!(!about_page(&app, None).await.contains(r#"data-theme=""#));
    assert!(!about_page(&app, Some("theme=purple")).await.contains(r#"data-theme=""#));
}

#[tokio::test]
async fn toggle_marks_the_current_pick_active() {
    let dir = tempfile::tempdir().unwrap();
    let app = app_with_repo(dir.path()).await;

    let html = about_page(&app, Some("theme=dark")).await;
    assert_eq!(html.matches("theme-btn active").count(), 1);
    assert!(html.contains(r#"value="dark" class="theme-btn active""#));

    // No explicit pick yet: neither button, since following the OS is a real
    // state of its own.
    assert_eq!(about_page(&app, None).await.matches("theme-btn active").count(), 0);
}

#[tokio::test]
async fn toggle_sets_the_explicit_pick_and_redirects_to_a_same_host_referer() {
    let dir = tempfile::tempdir().unwrap();
    let app = app_with_repo(dir.path()).await;

    let response = toggle(&app, Some("https://gitquarry.example/acme/proj?view=log")).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.headers[header::LOCATION], "/acme/proj?view=log");
    let set_cookie = response.headers[header::SET_COOKIE].to_str().unwrap();
    assert!(set_cookie.starts_with("theme=dark;"), "{set_cookie}");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
}

/// As in HTTP/2, whose `:authority` is the URI's.
#[tokio::test]
async fn toggle_goes_back_to_the_page_without_a_host_header() {
    let dir = tempfile::tempdir().unwrap();
    let app = app_with_repo(dir.path()).await;

    for (referer, location) in [
        ("https://gitquarry.example/acme/proj?view=log", "/acme/proj?view=log"),
        ("https://evil.example/acme/proj", "/"),
    ] {
        let request = Request::post("https://gitquarry.example/_prefs/theme")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::REFERER, referer);
        let response = send(&app, request.body(Body::from("theme=dark")).unwrap()).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        assert_eq!(response.headers[header::LOCATION], location, "referer={referer}");
    }
}

#[tokio::test]
async fn toggle_never_follows_a_foreign_or_missing_referer() {
    let dir = tempfile::tempdir().unwrap();
    let app = app_with_repo(dir.path()).await;

    // A cross-host Referer is exactly the open redirect `return_to` fields
    // are already guarded against; the host-prefix and `//` cases are the
    // two ways a naive prefix match would still let one through.
    for referer in [
        Some("https://evil.example/acme/proj"),
        Some("https://gitquarry.example.evil.example/acme/proj"),
        Some("https://gitquarry.example//evil.example"),
        None,
    ] {
        let response = toggle(&app, referer).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        assert_eq!(response.headers[header::LOCATION], "/", "referer={referer:?}");
    }
}

/// Regression for #399: signed in, the topbar and text-size toggles write
/// the account's own defaults, and a cross-site form could do it without
/// the token every other account write needs.
#[tokio::test]
async fn signed_in_the_preference_toggles_need_the_csrf_token() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    gitquarry_test_support::repo(&ctx, "acme/proj").await;
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let alice = Session::login(&app, "alice").await;
    let stored = || async {
        let user = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap()
            .0
            .unwrap();
        (user.theme_default, user.density_default, user.text_size_default)
    };
    let untouched = stored().await;

    for (route, field) in [
        ("/_prefs/theme", ("theme", "dark")),
        ("/_prefs/density", ("density", "airy")),
        ("/_prefs/text_size", ("size", "lg")),
    ] {
        let forged = gitquarry_test_support::post_form(&app, route, Some(&alice.cookie), &[field]).await;
        assert_eq!(forged.status, StatusCode::BAD_REQUEST, "{route}: {}", forged.body);
    }
    assert_eq!(stored().await, untouched);

    // The forms the pages render carry the token, so a real click passes.
    let page = alice.get(&app, "/acme/proj?view=about").await;
    for action in ["/_prefs/theme", "/_prefs/density", "/_prefs/text_size"] {
        let form = page
            .body
            .split(&format!(r#"action="{action}""#))
            .nth(1)
            .and_then(|rest| rest.split("</form>").next())
            .unwrap_or_else(|| panic!("no {action} form: {}", page.body));
        assert!(
            form.contains(&format!(r#"name="csrf" value="{}""#, alice.csrf)),
            "{form}"
        );
    }
    for (route, field) in [
        ("/_prefs/theme", ("theme", "dark")),
        ("/_prefs/density", ("density", "airy")),
        ("/_prefs/text_size", ("size", "lg")),
    ] {
        let page = alice.post(&app, route, &[field]).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{route}: {}", page.body);
    }
    assert_eq!(
        stored().await,
        ("dark".to_string(), "airy".to_string(), "lg".to_string())
    );
}
