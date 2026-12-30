//! `/_account/pat`: the logged-in account's personal access tokens, created
//! and revoked through `router()` with a real session.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::auth::access;
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Within};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::{audit, settings};
use gitquarry_test_support::namespaces::{group_of, set_role};
use gitquarry_test_support::{PASSWORD, Page, Session, ctx, send, set_admin, user};
use std::sync::Arc;

/// `/_account/pat` as `session` sees it, which has to render.
async fn pat_page(app: &axum::Router, session: &Session) -> String {
    let page = session.get(app, "/_account/pat").await;
    assert_eq!(page.status, StatusCode::OK, "GET /_account/pat");
    page.body
}

/// `fields` with the password every new token takes.
async fn post_pat(app: &axum::Router, session: &Session, fields: &[(&str, &str)]) -> Page {
    let mut all = fields.to_vec();
    all.push(("reauth", PASSWORD));
    session.post(app, "/_account/pat", &all).await
}

/// Owned by its namespace's user, since the form lists repositories from their
/// owner's index.
async fn own_repo(
    ctx: &gitquarry_core::app::AppContext,
    name: &str,
    visibility: gitquarry_core::storage::entities::Visibility,
) {
    let namespace = name.split('/').next().unwrap();
    let user = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, namespace)
        .await
        .unwrap()
        .0
        .unwrap();
    let owner = gitquarry_core::storage::entities::OwnerRef::User(user.uid);
    gitquarry_core::domain::repo::create(ctx, name, None, Some(owner), None, visibility)
        .await
        .unwrap()
        .unwrap();
}

async fn app_with_alice(root: &std::path::Path) -> (axum::Router, Session) {
    let ctx = ctx(root);
    user(&ctx, "alice", false).await;
    own_repo(
        &ctx,
        "alice/proj",
        gitquarry_core::storage::entities::Visibility::Public,
    )
    .await;
    let app = gitquarry_webui::webui::router(Arc::new(ctx));
    let session = Session::login(&app, "alice").await;
    (app, session)
}

/// The one-time secret out of the reveal banner's `<pre>`.
fn revealed_secret(html: &str) -> &str {
    let start = html.find("<pre>").unwrap_or_else(|| panic!("no secret in {html}")) + "<pre>".len();
    &html[start..start + html[start..].find("</pre>").unwrap()]
}

/// Regression: `revoke` (per-row) and `create` both target `#pat-body` —
/// either one has to refresh the whole wrapper, since the flash banner and
/// the one-time secret reveal sit above the table, outside either form.
/// Losing either form's `data-async` attributes silently brings back the
/// browser's "confirm resubmission" dialog on F5.
#[tokio::test]
async fn create_and_revoke_share_one_async_target() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let html = pat_page(&app, &session).await;
    assert!(html.contains("no tokens yet"), "{html}");
    assert_eq!(
        html.matches(r##"data-async data-async-target="#pat-body""##).count(),
        1,
        "{html}"
    );

    let fields = [
        ("csrf", session.csrf.as_str()),
        ("pat_action", "create"),
        ("label", "ci"),
        ("scopes", "alice/proj:developer"),
        ("reauth", PASSWORD),
    ];
    // As `style/app.js` sends a `data-async` submit, which gets back just
    // the fragment its target names.
    let request = Request::post("/_account/pat")
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(
            form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields)
                .finish(),
        ))
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::OK);
    let fragment = response.body;
    assert!(fragment.starts_with(r#"<div id="pat-body">"#), "{fragment}");
    // One token now listed, so its per-row `revoke` form renders too.
    assert_eq!(
        fragment
            .matches(r##"data-async data-async-target="#pat-body""##)
            .count(),
        2,
        "{fragment}"
    );
    assert!(fragment.contains(r#"value="revoke""#), "{fragment}");
    let secret = revealed_secret(&fragment).to_string();
    assert!(!secret.is_empty());
    // Written once, behind a closed `<details>`, and in no attribute.
    assert!(
        fragment.contains(&format!("<pre>{secret}</pre></details>")),
        "{fragment}"
    );
    assert!(!fragment.contains("<details open"), "{fragment}");
    assert_eq!(fragment.matches(&secret).count(), 1, "{fragment}");
    assert!(fragment.contains("data-secret-copy"), "{fragment}");
    assert!(
        response.headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("no-store")
    );

    // Shown once: a later visit lists the token but never its secret.
    let html = pat_page(&app, &session).await;
    assert!(html.contains(r#"<td data-label="label">ci</td>"#), "{html}");
    assert!(html.contains("<code>alice/proj:developer</code>"), "{html}");
    assert!(!html.contains(&secret), "{html}");
}

#[tokio::test]
async fn revoking_removes_the_token_from_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;
    let fields = [
        ("pat_action", "create"),
        ("label", "ci"),
        ("scopes", "alice/proj:reporter"),
    ];
    post_pat(&app, &session, &fields).await;

    let html = pat_page(&app, &session).await;
    // A control named `action` would shadow the `data-async` form's own
    // `.action`, which `style/app.js` posts to.
    assert!(!html.contains(r#"name="action""#), "{html}");
    let marker = r#"name="uid" value=""#;
    let start = html.find(marker).unwrap() + marker.len();
    let uid = &html[start..start + html[start..].find('"').unwrap()];
    let response = session
        .post(&app, "/_account/pat", &[("pat_action", "revoke"), ("uid", uid)])
        .await;
    assert_eq!(response.status, StatusCode::OK);

    let html = pat_page(&app, &session).await;
    assert!(html.contains("no tokens yet"), "{html}");
}

/// The control `name`'s whole `div.field`: its label, itself and its hint.
fn field_of<'a>(html: &'a str, name: &str) -> &'a str {
    let control = html
        .find(&format!(r#" name="{name}""#))
        .unwrap_or_else(|| panic!("no {name} in {html}"));
    let start = html[..control].rfind(r#"<div class="field">"#).unwrap();
    &html[start..control + html[control..].find("</div>").unwrap()]
}

/// The formats stand in each field's hint, since a placeholder is gone once
/// something is typed. The fields keep the names scripts post.
#[tokio::test]
async fn each_field_is_named_after_what_it_takes_and_shows_its_format() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;
    let spanish = Session {
        cookie: format!("{}; locale=es", session.cookie),
        csrf: session.csrf.clone(),
    };

    for (session, name, label, format) in [
        (&session, "scopes", "repositories", "owner/repo:permission"),
        (
            &session,
            "paths",
            "paths inside a repo (optional)",
            "owner/repo:directory",
        ),
        (&spanish, "scopes", "repositorios", "propietario/repositorio:permiso"),
        (
            &spanish,
            "paths",
            "rutas dentro de un repositorio (opcional)",
            "propietario/repositorio:directorio",
        ),
    ] {
        // The by-hand field of repos is only on a form that already has some.
        let fields = [
            ("pat_action", "create"),
            ("preview", "page"),
            ("scopes", "alice/proj:reporter"),
        ];
        let html = post_pat(&app, session, &fields).await.body;
        let field = field_of(&html, name);
        assert!(field.contains(&format!(">{label}</label>")), "{field}");
        let (_, hint) = field.split_once(r#"<span class="hint">"#).expect("a hint");
        assert!(hint.contains(format), "{field}");
    }
    assert!(!pat_page(&app, &session).await.contains(r#"name="scopes""#));
}

/// The first case is a repo typed under `paths`, as somebody did: its answer
/// has to lead to the field meant for it.
#[tokio::test]
async fn a_refusal_names_the_field_and_its_format() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, _ctx) = app_with_bobs_repos(dir.path()).await;

    let cases: [(&str, &str, &[&str]); 10] = [
        (
            "paths",
            "alice/proj",
            &[
                "paths: invalid entry: alice/proj.",
                "owner/repo:directory",
                "name it in the repositories field",
            ],
        ),
        (
            "paths",
            "alice/proj:/abs",
            &["paths: invalid path: /abs.", "no leading /"],
        ),
        ("paths", "alice/none:src", &["paths: repo", "owner/repo:directory"]),
        (
            "paths",
            "bob/open:src",
            &["paths: a line names a repo", "repositories field"],
        ),
        (
            "scopes",
            "alice/proj",
            &["repositories: invalid entry: alice/proj.", "owner/repo:permission"],
        ),
        (
            "scopes",
            "alice/proj:boss",
            &["repositories: invalid permission: boss.", "be reporter, developer"],
        ),
        (
            "scopes",
            "alice/none:owner",
            &["repositories: repo", "owner/repo:permission"],
        ),
        (
            "scopes",
            "",
            &["repositories: a token with permissions over repos needs at least one repo or group."],
        ),
        (
            "expires_days",
            "soon",
            &["lifetime: invalid number of days: soon.", "whole number"],
        ),
        ("expires_days", "9999", &["lifetime: a token lives at most 365 days"]),
    ];
    for (name, value, answers) in cases {
        let mut fields = vec![
            ("pat_action", "create"),
            ("label", "agent"),
            ("kind", "api"),
            ("scopes", "alice/proj:developer"),
            ("permission:contents", "contents:read"),
        ];
        fields.retain(|(field, _)| *field != name);
        fields.push((name, value));
        let html = post_pat(&app, &session, &fields).await.body;
        let start = html
            .find("flash-err")
            .unwrap_or_else(|| panic!("{name}={value}: {html}"));
        // Only the flash: the form's own hints hold the formats too.
        let flash = &html[start..start + html[start..].find("</p>").unwrap()];
        for answer in answers {
            assert!(flash.contains(answer), "{name}={value}: no {answer:?} in {flash}");
        }
    }
}

/// A PAT can never scope to "every repo" — `*` is refused outright, not
/// looked up as a repo name.
#[tokio::test]
async fn a_wildcard_scope_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let fields = [("pat_action", "create"), ("label", "ci"), ("scopes", "*:owner")];
    let html = post_pat(&app, &session, &fields).await.body;
    assert!(html.contains("can't scope to all repos"), "{html}");
    assert!(html.contains("no tokens yet"), "{html}");
}

#[tokio::test]
async fn a_refused_token_is_shown_as_an_error_and_a_created_one_as_a_success() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let refused = [
        ("pat_action", "create"),
        ("label", "ci"),
        ("kind", "api"),
        ("permission:contents", "contents:read"),
        ("scopes", ""),
    ];
    let html = post_pat(&app, &session, &refused).await.body;
    assert!(html.contains("flash-err"), "{html}");
    assert!(!html.contains("flash-ok"), "{html}");

    let created = [
        ("pat_action", "create"),
        ("label", "pkgs"),
        ("kind", "api"),
        ("permission:packages", "packages:read"),
        ("packages_in", "own"),
    ];
    let html = post_pat(&app, &session, &created).await.body;
    assert!(html.contains("flash-ok"), "{html}");
    assert!(!html.contains("flash-err"), "{html}");
}

#[tokio::test]
async fn a_pat_post_without_the_session_csrf_token_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let fields = [
        ("csrf", "forged"),
        ("pat_action", "create"),
        ("label", "ci"),
        ("scopes", "alice/proj:owner"),
    ];
    let request = Request::post("/_account/pat")
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(
            form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields)
                .finish(),
        ))
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    let html = pat_page(&app, &session).await;
    assert!(html.contains("no tokens yet"), "{html}");

    let response = Session::get_as(&app, "/_account/pat", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_login?return_to=/_account/pat");
}

/// An API token made on this page carries its checked scopes and path list,
/// and its secret opens `/_api/v1` under the same router.
#[tokio::test]
async fn an_api_token_is_created_with_its_scopes_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let fields = [
        ("pat_action", "create"),
        ("label", "agent"),
        ("kind", "api"),
        ("scopes", "alice/proj:developer"),
        ("permission:contents", "contents:read"),
        ("permission:issues", "issues:write"),
        ("paths", "alice/proj:services/api\r\nalice/proj:docs\r\n"),
    ];
    let html = post_pat(&app, &session, &fields).await.body;
    let secret = revealed_secret(&html).to_string();
    assert!(
        html.contains("API <code>contents:read</code> <code>issues:write</code>"),
        "{html}"
    );
    assert!(
        html.contains("<code>alice/proj:developer</code> (<code>docs</code>, <code>services/api</code>)"),
        "{html}"
    );

    let request = Request::get("/_api/v1/whoami")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains(r#""paths":["docs","services/api"]"#),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn merging_is_a_permission_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;
    let html = pat_page(&app, &session).await;
    assert!(html.contains(r#"<option value="merge:write">"#), "{html}");

    for (label, resource, permission) in [
        ("proposer", "permission:contents", "contents:write"),
        ("merger", "permission:merge", "merge:write"),
    ] {
        let fields = [
            ("pat_action", "create"),
            ("label", label),
            ("kind", "api"),
            ("scopes", "alice/proj:developer"),
            (resource, permission),
        ];
        let html = post_pat(&app, &session, &fields).await.body;
        assert!(html.contains(&format!("API <code>{permission}</code></td>")), "{html}");
    }
}

#[tokio::test]
async fn bad_paths_and_paths_on_a_git_token_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let api = |paths| {
        [
            ("pat_action", "create"),
            ("label", "agent"),
            ("kind", "api"),
            ("scopes", "alice/proj:developer"),
            ("permission:contents", "contents:read"),
            ("paths", paths),
        ]
    };
    for paths in ["alice/proj:../etc", "alice/proj:/abs", "alice/other:src", "no-colon"] {
        let html = post_pat(&app, &session, &api(paths)).await.body;
        assert!(!html.contains("<pre>"), "{paths}: {html}");
    }
    let no_scope = [
        ("pat_action", "create"),
        ("label", "agent"),
        ("kind", "api"),
        ("scopes", "alice/proj:developer"),
    ];
    let html = post_pat(&app, &session, &no_scope).await.body;
    assert!(html.contains("at least one permission"), "{html}");
    let git = [
        ("pat_action", "create"),
        ("label", "laptop"),
        ("scopes", "alice/proj:developer"),
        ("paths", "alice/proj:src"),
    ];
    let html = post_pat(&app, &session, &git).await.body;
    assert!(html.contains("paths apply only to API tokens"), "{html}");
    assert!(pat_page(&app, &session).await.contains("no tokens yet"));
}

/// A token for the package registry names no repo (kb #197); a git
/// token, or an API one with a repo scope, still has to.
#[tokio::test]
async fn a_packages_token_is_created_without_a_repo() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let packages = [
        ("pat_action", "create"),
        ("label", "npm"),
        ("kind", "api"),
        ("scopes", ""),
        ("permission:packages", "packages:write"),
        ("packages_in", "own"),
    ];
    let html = post_pat(&app, &session, &packages).await.body;
    revealed_secret(&html);
    assert!(html.contains("API <code>packages:write</code>"), "{html}");

    for fields in [
        &[("pat_action", "create"), ("label", "laptop"), ("scopes", "")][..],
        &[
            ("pat_action", "create"),
            ("label", "agent"),
            ("kind", "api"),
            ("scopes", ""),
            ("permission:contents", "contents:read"),
        ],
    ] {
        let html = post_pat(&app, &session, fields).await.body;
        assert!(html.contains("needs at least one repo"), "{fields:?}: {html}");
    }
}

/// alice and `alice/proj` under `[api] max_token_lifetime_days = max`
/// (`None`: the key left out); the context is kept to read back what the
/// form stored.
async fn app_with_max(
    root: &std::path::Path,
    max: Option<u32>,
) -> (axum::Router, Session, Arc<gitquarry_core::app::AppContext>) {
    let ctx = Arc::new(gitquarry_core::app::AppContext {
        api_limits: gitquarry_core::api::limits::ApiLimits::new(&gitquarry_core::config::ApiSection {
            max_token_lifetime_days: max,
            ..Default::default()
        }),
        ..ctx(root)
    });
    user(&ctx, "alice", false).await;
    let public = gitquarry_core::storage::entities::Visibility::Public;
    gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, public)
        .await
        .unwrap()
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "alice").await;
    (app, session, ctx)
}

/// The `expires_at` of every token alice holds, oldest first.
async fn expiries(ctx: &gitquarry_core::app::AppContext) -> Vec<Option<String>> {
    let alice = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap()
        .0
        .unwrap();
    gitquarry_core::auth::access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &alice.uid)
        .await
        .unwrap()
        .into_iter()
        .map(|token| token.expires_at)
        .collect()
}

/// `days` from now, to the day: enough to tell 30 from 90 from none.
fn day_in(days: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    gitquarry_core::storage::audit::format_unix_secs(now + days * 86400)[..10].to_string()
}

#[tokio::test]
async fn without_a_maximum_the_form_offers_no_expiry_and_defaults_to_ninety_days() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_max(dir.path(), Some(0)).await;

    let html = pat_page(&app, &session).await;
    assert!(html.contains(r#"<option value="30">30 days</option>"#), "{html}");
    assert!(
        html.contains(r#"<option value="" selected>default (90 days, 30 with sensitive permissions)</option>"#),
        "{html}"
    );
    assert!(html.contains(r#"<option value="90">90 days</option>"#), "{html}");
    assert!(html.contains(r#"<option value="never">no expiry</option>"#), "{html}");
    assert!(!html.contains(r#"value="max""#), "{html}");

    let create = |lifetime: &'static str, days: &'static str| {
        [
            ("pat_action", "create"),
            ("label", "ci"),
            ("scopes", "alice/proj:developer"),
            ("lifetime", lifetime),
            ("expires_days", days),
        ]
    };
    for (lifetime, days) in [("90", ""), ("30", ""), ("never", ""), ("custom", "7"), ("", "")] {
        let html = post_pat(&app, &session, &create(lifetime, days)).await.body;
        assert!(html.contains("flash-ok"), "{lifetime}/{days}: {html}");
    }
    let custom = post_pat(&app, &session, &create("custom", "")).await.body;
    assert!(custom.contains("flash-err"), "{custom}");

    let stored: Vec<Option<String>> = expiries(&ctx)
        .await
        .into_iter()
        .map(|at| at.map(|at| at[..10].to_string()))
        .collect();
    let expected = [
        Some(day_in(90)),
        Some(day_in(30)),
        None,
        Some(day_in(7)),
        Some(day_in(90)),
    ];
    assert_eq!(stored.len(), expected.len());
    for at in &expected {
        assert!(stored.contains(at), "{at:?} in {stored:?}");
    }
}

#[tokio::test]
async fn under_a_maximum_the_form_offers_it_instead_of_no_expiry_and_refuses_more() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_max(dir.path(), Some(60)).await;

    let html = pat_page(&app, &session).await;
    assert!(html.contains(r#"<option value="30">30 days</option>"#), "{html}");
    assert!(!html.contains(r#"<option value="90""#), "{html}");
    assert!(
        html.contains(r#"<option value="" selected>default (60 days, 30 with sensitive permissions)</option>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<option value="max">the maximum (60 days)</option>"#),
        "{html}"
    );
    assert!(!html.contains(r#"value="never""#), "{html}");
    assert!(html.contains(r#"max="60""#), "{html}");

    let create = |lifetime: &'static str, days: &'static str| {
        [
            ("pat_action", "create"),
            ("label", "ci"),
            ("scopes", "alice/proj:developer"),
            ("lifetime", lifetime),
            ("expires_days", days),
        ]
    };
    for (lifetime, days) in [("never", ""), ("custom", "61"), ("90", "")] {
        let html = post_pat(&app, &session, &create(lifetime, days)).await.body;
        assert!(html.contains("flash-err"), "{lifetime}/{days}: {html}");
    }
    let above = post_pat(&app, &session, &create("custom", "61")).await.body;
    assert!(above.contains("at most 60 days"), "{above}");
    assert!(expiries(&ctx).await.is_empty());

    let html = post_pat(&app, &session, &create("max", "")).await.body;
    assert!(html.contains("flash-ok"), "{html}");
    let html = post_pat(&app, &session, &create("", "")).await.body;
    assert!(html.contains("flash-ok"), "{html}");
    let stored = expiries(&ctx).await;
    assert_eq!(stored.len(), 2);
    for at in stored {
        assert_eq!(at.unwrap()[..10], day_in(60));
    }
}

/// With `[api] max_token_lifetime_days` left out the form keeps 90 days as
/// its default, offers a year as the maximum and no longer offers no expiry.
#[tokio::test]
async fn an_absent_maximum_offers_a_year_and_no_token_without_an_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_max(dir.path(), None).await;

    let html = pat_page(&app, &session).await;
    assert!(
        html.contains(r#"<option value="" selected>default (90 days, 30 with sensitive permissions)</option>"#),
        "{html}"
    );
    assert!(html.contains(r#"<option value="90">90 days</option>"#), "{html}");
    assert!(
        html.contains(r#"<option value="max">the maximum (365 days)</option>"#),
        "{html}"
    );
    assert!(!html.contains(r#"value="never""#), "{html}");
    assert!(html.contains(r#"max="365""#), "{html}");

    let create = |lifetime: &'static str| {
        [
            ("pat_action", "create"),
            ("label", "ci"),
            ("scopes", "alice/proj:developer"),
            ("lifetime", lifetime),
            ("expires_days", ""),
        ]
    };
    let never = post_pat(&app, &session, &create("never")).await.body;
    assert!(never.contains("flash-err"), "{never}");
    assert!(expiries(&ctx).await.is_empty());

    let html = post_pat(&app, &session, &create("max")).await.body;
    assert!(html.contains("flash-ok"), "{html}");
    assert_eq!(expiries(&ctx).await[0].as_deref().unwrap()[..10], day_in(365));
}

/// The form sends its default as an empty lifetime, so that it can be shorter
/// for a token that administers something, which gets no more than its maximum.
#[tokio::test]
async fn an_admin_token_lives_thirty_days_by_default_and_warns() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_max(dir.path(), None).await;
    set_admin(&ctx, "alice", true).await;
    assert!(
        pat_page(&app, &session)
            .await
            .contains("whoever holds this token reaches the whole instance")
    );

    let create = async |permission: &str, lifetime: &str| {
        let resource = format!("permission:{}", permission.split(':').next().unwrap());
        let fields = [
            ("pat_action", "create"),
            ("label", "ops"),
            ("kind", "api"),
            (resource.as_str(), permission),
            ("lifetime", lifetime),
            ("expires_days", ""),
        ];
        post_pat(&app, &session, &fields).await.body
    };
    for lifetime in ["90", "max"] {
        let html = create("admin_users:write", lifetime).await;
        assert!(html.contains("flash-err"), "{lifetime}: {html}");
        assert!(html.contains("at most 30 days"), "{lifetime}: {html}");
    }
    assert!(expiries(&ctx).await.is_empty());
    for (scope, lifetime, days) in [
        ("admin_users:write", "", 30),
        ("admin_audit:read", "", 30),
        ("admin_users:write", "30", 30),
    ] {
        let html = create(scope, lifetime).await;
        assert!(html.contains("flash-ok"), "{scope}/{lifetime}: {html}");
        let warning = format!("administers the instance and is valid until {}", day_in(days));
        assert!(html.contains(&warning), "{scope}/{lifetime}: {html}");
    }
    let html = create("profile:write", "").await;
    assert!(!html.contains("administers the instance and is valid"), "{html}");

    let mut stored: Vec<String> = expiries(&ctx)
        .await
        .into_iter()
        .map(|at| at.unwrap()[..10].to_string())
        .collect();
    stored.sort();
    assert_eq!(stored, [30, 30, 30, 90].map(day_in));
}

#[tokio::test]
async fn a_token_that_administers_repos_lives_ninety_days_at_most() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_max(dir.path(), Some(0)).await;
    let create = async |lifetime: &str, days: &str| {
        let fields = [
            ("pat_action", "create"),
            ("label", "ops"),
            ("kind", "api"),
            ("permission:settings", "settings:write"),
            ("scopes", "alice/proj:owner"),
            ("lifetime", lifetime),
            ("expires_days", days),
        ];
        post_pat(&app, &session, &fields).await.body
    };

    for (lifetime, days) in [("custom", "91"), ("never", "")] {
        let html = create(lifetime, days).await;
        assert!(html.contains("at most 90 days"), "{lifetime}: {html}");
    }
    assert!(expiries(&ctx).await.is_empty());
    for lifetime in ["", "90"] {
        let html = create(lifetime, "").await;
        assert!(html.contains("flash-ok"), "{lifetime}: {html}");
    }
    let mut stored = expiries(&ctx).await;
    stored.sort();
    let days = stored.iter().map(|at| &at.as_deref().unwrap()[..10]);
    assert!(days.eq([day_in(30), day_in(90)]), "{stored:?}");
}

/// bob's repos next to alice's session, for tests about what the form tells
/// her of repos she has no grant on.
async fn app_with_bobs_repos(root: &std::path::Path) -> (axum::Router, Session, Arc<gitquarry_core::app::AppContext>) {
    use gitquarry_core::storage::entities::Visibility;
    let ctx = Arc::new(ctx(root));
    user(&ctx, "alice", false).await;
    user(&ctx, "bob", false).await;
    for (name, visibility) in [
        ("alice/proj", Visibility::Public),
        ("bob/secret", Visibility::Private),
        ("bob/open", Visibility::Public),
        ("bob/by-link", Visibility::Unlisted),
    ] {
        own_repo(&ctx, name, visibility).await;
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "alice").await;
    (app, session, ctx)
}

/// Any difference between the two would tell which private repos exist.
#[tokio::test]
async fn a_repo_the_session_cannot_open_answers_exactly_like_a_missing_one() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_bobs_repos(dir.path()).await;

    let answer = async |repo: &str, kind: &str, scopes: String, paths: String| {
        let fields = [
            ("pat_action", "create"),
            ("label", "probe"),
            ("kind", kind),
            ("permission:contents", "contents:read"),
            ("scopes", scopes.as_str()),
            ("paths", paths.as_str()),
        ];
        let page = post_pat(&app, &session, &fields).await;
        assert!(page.body.contains("flash-err"), "{repo}: {}", page.body);
        (page.status, page.body.replace(repo, "REPO"))
    };
    for kind in ["git", "api"] {
        let scoped = async |repo: &str| answer(repo, kind, format!("{repo}:reporter"), String::new()).await;
        assert_eq!(scoped("bob/secret").await, scoped("bob/nothing").await, "{kind}");
    }
    let confined =
        async |repo: &str| answer(repo, "api", "alice/proj:reporter".to_string(), format!("{repo}:src")).await;
    assert_eq!(confined("bob/secret").await, confined("bob/nothing").await);
    assert!(expiries(&ctx).await.is_empty());
}

#[tokio::test]
async fn a_repo_anyone_can_open_is_still_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, _ctx) = app_with_bobs_repos(dir.path()).await;

    for repo in ["bob/open", "bob/by-link"] {
        let scopes = format!("{repo}:reporter");
        let fields = [("pat_action", "create"), ("label", "ci"), ("scopes", scopes.as_str())];
        let html = post_pat(&app, &session, &fields).await.body;
        assert!(html.contains("flash-ok"), "{repo}: {html}");
    }
}

#[tokio::test]
async fn the_page_stops_naming_a_repo_once_its_owner_revokes_the_grant() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_bobs_repos(dir.path()).await;
    let secret = ctx.resolve_repo("bob/secret").await.unwrap().unwrap().uid;
    let grant = async |perm| {
        let _ = gitquarry_core::domain::repo::set_permission(&ctx, &secret, "alice", perm, gitquarry_i18n::Locale::En)
            .await
            .unwrap();
    };

    grant(Some(gitquarry_core::auth::entities::Permission::Reporter)).await;
    let fields = [
        ("pat_action", "create"),
        ("label", "ci"),
        ("scopes", "bob/secret:reporter"),
    ];
    post_pat(&app, &session, &fields).await;
    let html = pat_page(&app, &session).await;
    assert!(html.contains("<code>bob/secret:reporter</code>"), "{html}");

    grant(None).await;
    let html = pat_page(&app, &session).await;
    assert!(html.contains(r#"<td data-label="label">ci</td>"#), "{html}");
    assert!(!html.contains("bob/secret"), "{html}");
}

/// Every answer of the form, not only its labels, is in the viewer's language.
#[tokio::test]
async fn the_answers_follow_the_viewers_language() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;
    let spanish = Session {
        cookie: format!("{}; locale=es", session.cookie),
        csrf: session.csrf,
    };

    let create = |extra: &[(&'static str, &'static str)]| {
        let mut fields = vec![
            ("pat_action", "create"),
            ("label", "ci"),
            ("scopes", "alice/proj:reporter"),
        ];
        for &(name, value) in extra {
            fields.retain(|(field, _)| *field != name);
            fields.push((name, value));
        }
        fields
    };
    for (extra, answer) in [
        (vec![], "token creado."),
        (vec![("scopes", "alice/proj")], "entrada no válida: alice/proj"),
        (vec![("scopes", "alice/proj:boss")], "permiso no válido: boss"),
        (vec![("scopes", "*:owner")], "no puede abarcar todos los repositorios"),
        (
            vec![("scopes", "")],
            "un token necesita al menos un repositorio o grupo.",
        ),
        (vec![("label", "")], "la etiqueta no puede estar vacía"),
        (vec![("expires_days", "0")], "un token vive al menos 1 día."),
        (vec![("expires_days", "9999")], "no 9999."),
        (vec![("expires_days", "soon")], "número de días no válido: soon"),
        (vec![("lifetime", "custom")], "escribe la duración del token en días."),
        (vec![("lifetime", "never")], "tiene que caducar en esta instancia"),
        (
            vec![("paths", "alice/proj:docs")],
            "las rutas solo valen para tokens de API",
        ),
        (vec![("kind", "api")], "un token de API necesita al menos un permiso."),
        (
            vec![
                ("kind", "api"),
                ("permission:contents", "contents:read"),
                ("paths", "alice/proj:../x"),
            ],
            "ruta no válida: ../x",
        ),
        (
            vec![
                ("kind", "api"),
                ("permission:contents", "contents:read"),
                ("paths", "alice/proj:"),
            ],
            "no puede llevar la raíz del repositorio",
        ),
    ] {
        let html = post_pat(&app, &spanish, &create(&extra)).await.body;
        assert!(html.contains(answer), "{extra:?}: {html}");
    }

    let html = pat_page(&app, &spanish).await;
    let marker = r#"name="uid" value=""#;
    let start = html.find(marker).unwrap() + marker.len();
    let uid = &html[start..start + html[start..].find('"').unwrap()];
    let revoke = [("pat_action", "revoke"), ("uid", uid)];
    let html = post_pat(&app, &spanish, &revoke).await.body;
    assert!(html.contains("revocado."), "{html}");
}

/// The same entries `gitquarry token` and the API write.
#[tokio::test]
async fn creating_and_revoking_a_token_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    for name in ["alice", "bob"] {
        user(&ctx, name, false).await;
    }
    gitquarry_test_support::repo(&ctx, "alice/proj").await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let alice = Session::login(&app, "alice").await;
    let bob = Session::login(&app, "bob").await;
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let owner = gitquarry_core::auth::access::get_user(backend.as_ref(), cipher, "alice")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid;

    let create = [
        ("pat_action", "create"),
        ("label", "ci"),
        ("scopes", "alice/proj:reporter"),
    ];
    let html = post_pat(&app, &alice, &create).await.body;
    let secret = revealed_secret(&html).to_string();
    let tokens = gitquarry_core::auth::access::list_tokens_for_owner(backend.as_ref(), cipher, &owner)
        .await
        .unwrap();
    let uid = tokens[0].uid.as_str();
    let revoke = [("pat_action", "revoke"), ("uid", uid)];
    // Somebody else's token and one already gone: nothing was revoked.
    post_pat(&app, &bob, &revoke).await;
    post_pat(&app, &alice, &revoke).await;
    post_pat(&app, &alice, &revoke).await;

    let mut entries = gitquarry_core::storage::audit::list_recent(&backend, cipher)
        .await
        .unwrap();
    entries.reverse();
    let found: Vec<_> = entries
        .iter()
        .map(|entry| (entry.actor.as_str(), entry.action.as_str(), entry.target.as_str()))
        .collect();
    assert_eq!(found, [("alice", "pat.create", uid), ("alice", "pat.revoke", uid)]);
    let proj = settings::resolve_repo_name(backend.as_ref(), cipher, "alice/proj")
        .await
        .unwrap()
        .unwrap();
    let expiry = tokens[0].expires_at.as_deref().unwrap();
    let named = format!("token={uid} owner={owner}");
    let grant =
        format!("grant: kind=git label=\"ci\" class=normal repos=[{proj}:reporter] namespaces=[] expires_at={expiry}");
    let made = format!("{named} by=password; {grant}");
    let revoked = format!("{named} by=session; {grant}");
    for (entry, detail) in entries.iter().zip([made, revoked]) {
        assert_eq!(entry.detail.as_deref(), Some(detail.as_str()));
        assert!(!detail.contains(&secret));
    }
}

/// The purge is of every revoked token's copies, so what stays may be of one
/// revoked before.
#[tokio::test]
async fn a_copy_left_in_the_bucket_is_not_said_to_be_of_the_token_just_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::undeletable::refusing_deletes(ctx(dir.path()), ".conf/pat/.history/");
    user(&ctx, "alice", false).await;
    let ctx = Arc::new(ctx);
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let alice = Session::login(&app, "alice").await;
    let owner = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid;
    let (token, _) = gitquarry_core::auth::domain::pat::create(
        &ctx,
        &owner,
        "ci",
        std::collections::BTreeMap::from([(
            gitquarry_core::storage::uid::Uid::new(),
            gitquarry_core::auth::entities::Permission::Reporter,
        )]),
        gitquarry_core::auth::domain::pat::Lifetime::Default,
    )
    .await
    .unwrap()
    .unwrap();

    let revoke = [("pat_action", "revoke"), ("uid", token.uid.as_str())];
    let html = post_pat(&app, &alice, &revoke).await.body;

    assert!(html.contains("or of another revoked token's"), "{html}");
}

/// `page`'s text between `start` and the first `end` after it.
fn between<'a>(page: &'a str, start: &str, end: &str) -> &'a str {
    let from = page.find(start).unwrap_or_else(|| panic!("no {start} in {page}"));
    &page[from..from
        + page[from..]
            .find(end)
            .unwrap_or_else(|| panic!("no {end} after {start}"))]
}

#[tokio::test]
async fn a_refused_form_keeps_what_was_typed_and_a_created_one_starts_over() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let mut fields = vec![
        ("pat_action", "create"),
        ("label", "my \"agent\""),
        ("kind", "api"),
        ("scopes", "alice/proj:maintainer"),
        ("permission:contents", "contents:read"),
        ("permission:issues", "issues:write"),
        ("lifetime", "custom"),
        ("expires_days", "9999"),
        ("path_kind:0", "file"),
        ("path_repo:0", "alice/proj"),
        ("path:0", "docs/index.md"),
        ("paths", "alice/proj:src"),
    ];
    let html = post_pat(&app, &session, &fields).await.body;
    assert!(html.contains("flash-err"), "{html}");
    for kept in [
        r#"value="my &quot;agent&quot;""#,
        r#"name="kind" value="api" checked"#,
        r#"<option value="contents:read" selected>"#,
        r#"<option value="issues:write" selected>"#,
        r#"name="scopes" size="60" value="alice/proj:maintainer""#,
        r#"<option value="custom" selected>"#,
        r#"value="9999""#,
        r#"<option value="file" selected>"#,
        r#"<option value="alice/proj" selected>"#,
        r#"value="docs/index.md""#,
        ">alice/proj:src</textarea>",
    ] {
        assert!(html.contains(kept), "no {kept} in {html}");
    }
    assert!(!html.contains(r#"<option value="contents:write" selected>"#), "{html}");

    fields.retain(|(name, _)| *name != "expires_days");
    fields.push(("expires_days", "7"));
    let html = post_pat(&app, &session, &fields).await.body;
    assert!(html.contains("flash-ok"), "{html}");
    let form = between(&html, r#"id="create-token""#, "</form>");
    assert!(!form.contains("my &quot;"), "{form}");
    assert!(!form.contains("alice/proj:maintainer"), "{form}");
    assert!(!html.contains(r#"<option value="contents:read" selected>"#), "{html}");
}

/// alice's own repo, one of a group she is in, one granted to her read-only,
/// and three of bob's that a token of hers would do nothing in.
#[tokio::test]
async fn only_repos_the_account_holds_a_permission_on_are_offered() {
    use gitquarry_core::auth::entities::Permission;
    use gitquarry_core::storage::entities::Visibility;
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_bobs_repos(dir.path()).await;
    for name in ["bob/granted", "bob/placeholder"] {
        gitquarry_core::domain::repo::create(&ctx, name, None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap();
    }
    for (name, tier) in [
        ("bob/granted", Permission::Reporter),
        ("bob/placeholder", Permission::Guest),
    ] {
        let uid = ctx.resolve_repo(name).await.unwrap().unwrap().uid;
        let _ =
            gitquarry_core::domain::repo::set_permission(&ctx, &uid, "alice", Some(tier), gitquarry_i18n::Locale::En)
                .await
                .unwrap();
    }

    let html = pat_page(&app, &session).await;
    let own = between(&html, r#"name="repo_access:alice/proj""#, "</select>");
    assert!(
        own.contains(r#"value="read""#) && own.contains(r#"value="write""#),
        "{own}"
    );
    let granted = between(&html, r#"name="repo_access:bob/granted""#, "</select>");
    assert!(granted.contains(r#"value="read""#), "{granted}");
    assert!(!granted.contains(r#"value="write""#), "{granted}");
    for hidden in ["bob/secret", "bob/open", "bob/by-link", "bob/placeholder"] {
        assert!(!html.contains(hidden), "{hidden} in {html}");
    }
}

#[tokio::test]
async fn repos_and_paths_picked_from_the_lists_make_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let fields = [
        ("pat_action", "create"),
        ("label", "agent"),
        ("kind", "api"),
        ("permission:contents", "contents:write"),
        ("repo_access:alice/proj", "write"),
        ("path_kind:0", "directory"),
        ("path_repo:0", "alice/proj"),
        ("path:0", "services/api/"),
        ("path_kind:1", "directory"),
        ("path_repo:1", ""),
        ("path:1", ""),
    ];
    let html = post_pat(&app, &session, &fields).await.body;
    assert!(
        html.contains("<code>alice/proj:developer</code> (<code>services/api</code>)"),
        "{html}"
    );

    // Written by hand, a repo counts as written, whatever the list says.
    let both = [
        ("pat_action", "create"),
        ("label", "reader"),
        ("repo_access:alice/proj", "write"),
        ("scopes", "alice/proj:reporter"),
    ];
    let html = post_pat(&app, &session, &both).await.body;
    assert!(html.contains("<code>alice/proj:reporter</code>"), "{html}");
}

#[tokio::test]
async fn a_path_row_is_refused_by_what_is_wrong_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, _ctx) = app_with_bobs_repos(dir.path()).await;

    for (kind, repo, path, answer) in [
        ("directory", "alice/proj", "", "each row needs both"),
        ("directory", "", "src", "each row needs both"),
        ("directory", "alice/proj", "/src", "invalid path: /src"),
        ("directory", "alice/proj", "../src", "invalid path: ../src"),
        ("file", "alice/proj", "src/", "is a directory and not a file"),
        ("directory", "bob/open", "src", "a line names a repo the token does not"),
        ("directory", "bob/secret", "src", "doesn't exist"),
    ] {
        let fields = [
            ("pat_action", "create"),
            ("label", "agent"),
            ("kind", "api"),
            ("permission:contents", "contents:read"),
            ("repo_access:alice/proj", "read"),
            ("path_kind:0", kind),
            ("path_repo:0", repo),
            ("path:0", path),
        ];
        let html = post_pat(&app, &session, &fields).await.body;
        assert!(html.contains("flash-err"), "{repo}:{path}: {html}");
        assert!(html.contains(answer), "{repo}:{path}: {html}");
    }
}

/// A repo picked and then no longer offered keeps a control of its own, rather
/// than vanishing from a form that was refused.
#[tokio::test]
async fn a_picked_repo_that_is_not_listed_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, _ctx) = app_with_bobs_repos(dir.path()).await;
    let fields = [
        ("pat_action", "create"),
        ("label", ""),
        ("repo_access:bob/open", "read"),
    ];
    let html = post_pat(&app, &session, &fields).await.body;
    let control = between(&html, r#"name="repo_access:bob/open""#, "</select>");
    assert!(control.contains(r#"<option value="read" selected>"#), "{control}");
}

#[tokio::test]
async fn each_use_fills_the_form_in() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    for (preset, kind, permissions) in [
        ("clone", "git", &[][..]),
        ("ci", "git", &[]),
        ("gq", "api", &["contents:write", "merge_requests:write", "issues:write"]),
        ("create", "api", &["repo:create"]),
        ("agent", "api", &["repo:create", "contents:write", "issues:write"]),
        ("packages", "api", &["packages:write"]),
        ("review", "api", &["contents:read", "merge_requests:write"]),
        ("release", "api", &["contents:read", "releases:write"]),
        ("nonsense", "git", &[]),
    ] {
        let page = session.get(&app, &format!("/_account/pat?use={preset}")).await;
        assert_eq!(page.status, StatusCode::OK, "{preset}");
        let html = page.body;
        assert!(
            html.contains(&format!(r#"name="kind" value="{kind}" checked"#)),
            "{preset}: {html}"
        );
        for entry in CATALOGUE {
            let chosen = html.contains(&format!(r#"<option value="{}" selected>"#, entry.name));
            assert_eq!(chosen, permissions.contains(&entry.name), "{preset}: {}", entry.name);
        }
        // No use says where anything is held.
        for place in ["create_in", "packages_in", "groups_in"] {
            let control = between(&html, &format!(r#"name="{place}""#), "</select>");
            assert!(!control.contains("selected"), "{preset}: {control}");
        }
        assert_eq!(html.contains("aria-current=\"true\""), preset != "nonsense", "{preset}");
    }
}

/// The token may be gone by the time somebody asks what it could do.
#[tokio::test]
async fn the_audit_says_all_a_new_token_may_do() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_bobs_repos(dir.path()).await;
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let alice = access::get_user(backend.as_ref(), cipher, "alice").await;
    let alice = alice.unwrap().0.unwrap().uid;
    let team = group_of(&ctx, &alice, "team", None).await.uid;
    own_repo(&ctx, "alice/mine", Visibility::Private).await;
    let mine = settings::resolve_repo_name(backend.as_ref(), cipher, "alice/mine")
        .await
        .unwrap()
        .unwrap();

    let fields = [
        ("pat_action", "create"),
        ("label", "agent"),
        ("kind", "api"),
        ("scopes", "alice/mine:developer"),
        ("path_repo:0", "alice/mine"),
        ("path:0", "src"),
        ("permission:contents", "contents:write"),
        ("permission:merge_requests", "merge_requests:write"),
        ("permission:releases", "releases:write"),
        ("permission:fork", "fork:write"),
        ("permission:repo", "repo:create"),
        ("create_at:team", "1"),
        ("adds_created", "1"),
    ];
    let html = post_pat(&app, &session, &fields).await.body;

    let secret = revealed_secret(&html);
    let token = access::resolve_by_secret(backend.as_ref(), cipher, secret).await;
    let token = token.unwrap().unwrap();
    let trail = audit::list_recent(&backend, cipher).await.unwrap();
    let entry = trail.iter().find(|entry| entry.action == "pat.create").unwrap();
    let expected = format!(
        "token={} owner={alice} by=password; grant: kind=api label=\"agent\" class=sensitive \
         permissions=contents:write,merge_requests:write,releases:write,fork:write,repo:create \
         create_in=[{team}(\"team\")] adds_created=true packages_in=none groups_in=none \
         repos=[{mine}:developer in {{\"src\"}}] namespaces=[] expires_at={}",
        token.uid,
        token.expires_at.as_deref().unwrap()
    );
    let detail = entry.detail.as_deref().unwrap();
    assert_eq!(detail, expected);
    assert!(!detail.contains(secret) && !detail.contains(&token.token_hash));
}

/// Its form names no repo, and says where only in words of its own.
#[tokio::test]
async fn a_token_that_only_creates_repos_is_made_without_any() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_bobs_repos(dir.path()).await;
    let create = async |extra: &[(&str, &str)]| {
        let mut fields = vec![("label", "maker"), ("pat_action", "create"), ("kind", "api")];
        fields.push(("permission:repo", "repo:create"));
        fields.extend_from_slice(extra);
        post_pat(&app, &session, &fields).await.body
    };
    let everywhere = create(&[("create_in", "own")]).await;
    let secret = revealed_secret(&everywhere).to_string();
    let grant = async |secret: &str| {
        let token = access::resolve_by_secret(ctx.backend().as_ref(), &ctx.cipher, secret).await;
        let token = token.unwrap().unwrap();
        assert!(token.scopes.is_empty());
        token.api.unwrap()
    };
    let made = grant(&secret).await;
    assert_eq!((made.create_in, made.adds_created), (Some(CreateIn::Own), false));

    // Places ticked count, whatever was chosen: a browser without JavaScript posts
    // the choice it was left with.
    let some = create(&[("create_in", "own"), ("create_at:alice", "1"), ("adds_created", "1")]).await;
    assert!(some.contains("places it creates in: 1"), "{some}");
    let made = grant(revealed_secret(&some)).await;
    let alice = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice").await;
    let alice = alice.unwrap().0.unwrap().uid;
    let only = CreateIn::Listed([alice].into());
    assert_eq!((made.create_in, made.adds_created), (Some(only), true));

    let empty = create(&[("create_in", "listed")]).await;
    assert!(empty.contains("tick some"), "{empty}");
    let bobs = create(&[("create_at:bob", "1")]).await;
    let nobodys = create(&[("create_at:nobody", "1")]).await;
    assert!(bobs.contains("you own no namespace called"), "{bobs}");
    assert!(nobodys.contains("you own no namespace called"), "{nobodys}");
    assert_eq!(expiries(&ctx).await.len(), 2);

    let summary = async |extra: &[(&str, &str)]| {
        let mut fields = vec![("pat_action", "create"), ("preview", "summary"), ("kind", "api")];
        fields.push(("permission:repo", "repo:create"));
        fields.extend_from_slice(extra);
        post_pat(&app, &session, &fields).await.body
    };
    let alone = summary(&[("create_in", "own")]).await;
    assert!(alone.contains("in the groups you own."), "{alone}");
    assert!(alone.contains("reach those it creates"), "{alone}");
    assert!(alone.contains("It reaches no repo."), "{alone}");
    assert!(alone.contains(&day_in(30)), "{alone}");
    let listed = summary(&[("create_at:alice", "1"), ("adds_created", "1")]).await;
    assert!(listed.contains("only in <code>alice</code>."), "{listed}");
    assert!(listed.contains("It may add those it creates"), "{listed}");
}

/// A token for packages reaches every namespace only when its owner says so.
#[tokio::test]
async fn a_packages_token_says_whose_packages_it_reaches() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_bobs_repos(dir.path()).await;
    let uid = async |name: &str| {
        let user = access::get_user(ctx.backend().as_ref(), &ctx.cipher, name).await;
        user.unwrap().0.unwrap().uid
    };
    let (alice, bob) = (uid("alice").await, uid("bob").await);
    let team = group_of(&ctx, &bob, "team", None).await;
    set_role(&ctx, &team, "alice", Some("developer")).await;
    group_of(&ctx, &bob, "hidden", None).await;
    let create = async |extra: &[(&str, &str)]| {
        let mut fields = vec![("label", "npm"), ("pat_action", "create"), ("kind", "api")];
        fields.push(("permission:packages", "packages:write"));
        fields.extend_from_slice(extra);
        post_pat(&app, &session, &fields).await.body
    };

    for (nowhere, why) in [
        (&[][..], "choose where they are held"),
        (&[("packages_in", "everywhere")], "choose where they are held"),
        (&[("packages_in", "listed")], "choose where they are held"),
        // Places ticked for something else are not those of packages.
        (
            &[("packages_in", "listed"), ("create_at:alice", "1")],
            "choose where they are held",
        ),
        (&[("packages_at:hidden", "1")], "you are in no namespace called"),
        (&[("packages_at:nobody", "1")], "you are in no namespace called"),
        (&[("packages_at:bob", "1")], "you are in no namespace called"),
    ] {
        let html = create(nowhere).await;
        assert!(html.contains(why), "{nowhere:?}: {html}");
    }
    assert!(expiries(&ctx).await.is_empty());

    // Places ticked count, whatever was chosen.
    let some = create(&[
        ("packages_in", "own"),
        ("packages_at:alice", "1"),
        ("packages_at:team", "1"),
    ])
    .await;
    assert!(some.contains("places with packages: 2"), "{some}");
    let held = async |html: &str| {
        let token = access::resolve_by_secret(ctx.backend().as_ref(), &ctx.cipher, revealed_secret(html)).await;
        token.unwrap().unwrap().api.unwrap().packages_in
    };
    assert_eq!(held(&some).await, Some(Within::Listed([alice, team.uid].into())));
    let all = create(&[("packages_in", "own")]).await;
    assert_eq!(held(&all).await, Some(Within::Own));
}

#[tokio::test]
async fn the_summary_says_what_the_token_would_do_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session, ctx) = app_with_bobs_repos(dir.path()).await;
    let summary = async |extra: &[(&str, &str)]| {
        let mut fields = vec![("pat_action", "create"), ("label", "x"), ("preview", "summary")];
        fields.extend_from_slice(extra);
        post_pat(&app, &session, &fields).await.body
    };

    let git = summary(&[("repo_access:alice/proj", "read")]).await;
    assert!(git.starts_with(r#"<div id="pat-summary""#), "{git}");
    assert!(git.contains("Uses git over HTTPS"), "{git}");
    assert!(git.contains("<code>alice/proj</code>: at most, read."), "{git}");
    assert!(git.contains(&day_in(90)), "{git}");

    let api = summary(&[
        ("kind", "api"),
        ("permission:contents", "contents:write"),
        ("repo_access:alice/proj", "write"),
        ("path_repo:0", "alice/proj"),
        ("path:0", "docs"),
    ])
    .await;
    assert!(api.contains("<code>contents:write</code>"), "{api}");
    assert!(
        api.contains("at most, read and write, only inside <code>docs</code>"),
        "{api}"
    );
    assert!(!api.contains("need more than the token has here"), "{api}");

    // A permission that only reads isn't raised by the repo's permission, and one
    // that writes isn't served by a permission to read.
    let reads = summary(&[
        ("kind", "api"),
        ("permission:contents", "contents:read"),
        ("scopes", "alice/proj:owner"),
    ])
    .await;
    assert!(reads.contains(": at most, read."), "{reads}");
    let low = summary(&[
        ("kind", "api"),
        ("permission:contents", "contents:write"),
        ("repo_access:alice/proj", "read"),
    ])
    .await;
    assert!(low.contains("need more than the token has here"), "{low}");
    // Public, but alice holds no permission there for a token to pass on.
    let foreign = summary(&[("scopes", "bob/open:owner")]).await;
    assert!(foreign.contains("<code>bob/open</code>: nothing"), "{foreign}");

    let packages = summary(&[
        ("kind", "api"),
        ("permission:packages", "packages:write"),
        ("packages_in", "own"),
    ])
    .await;
    assert!(packages.contains("It reaches no repo."), "{packages}");
    assert!(
        packages.contains("all your groups, those to come included."),
        "{packages}"
    );
    let some = summary(&[
        ("kind", "api"),
        ("permission:packages", "packages:write"),
        ("packages_at:alice", "1"),
    ])
    .await;
    assert!(some.contains("packages only in <code>alice</code>."), "{some}");
    let unsaid = summary(&[("kind", "api"), ("permission:packages", "packages:write")]).await;
    assert!(unsaid.contains("choose where they are held"), "{unsaid}");
    let admin = summary(&[("kind", "api"), ("permission:admin_audit", "admin_audit:read")]).await;
    assert!(admin.contains(&day_in(30)), "{admin}");

    let missing = summary(&[]).await;
    assert!(missing.contains("needs at least one repo"), "{missing}");
    let secret = summary(&[("scopes", "bob/secret:reporter")]).await;
    let nothing = summary(&[("scopes", "bob/nothing:reporter")]).await;
    assert_eq!(secret.replace("bob/secret", "R"), nothing.replace("bob/nothing", "R"));

    assert!(expiries(&ctx).await.is_empty());
}

/// The button of a browser without JavaScript: the whole page again, with the
/// summary filled in and the form as it was.
#[tokio::test]
async fn the_summary_button_answers_the_page_with_the_form_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;
    let fields = [
        ("pat_action", "create"),
        ("label", "laptop"),
        ("repo_access:alice/proj", "write"),
        ("preview", "page"),
    ];
    let html = post_pat(&app, &session, &fields).await.body;
    assert!(html.contains("<html"), "{html}");
    assert!(
        html.contains("<code>alice/proj</code>: at most, read and write."),
        "{html}"
    );
    assert!(html.contains(r#"value="laptop""#), "{html}");
    assert!(html.contains(r#"<option value="write" selected>"#), "{html}");
    assert!(html.contains("no tokens yet"), "{html}");
}

/// An async submit leaves the reader at the form, below what the answer says.
#[tokio::test]
async fn pat_js_brings_the_answer_to_a_submit_into_view() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _) = app_with_alice(dir.path()).await;

    let script = Session::get_as(&app, "/_assets/pat.js", None).await;

    assert_eq!(script.status, StatusCode::OK);
    assert!(script.body.contains(r##""#pat-body > .flash, #pat-body > .alert""##));
    assert!(script.body.contains("scrollIntoView"));
}

/// On a phone each token is a block whose cells carry their column's name.
#[tokio::test]
async fn the_token_table_stacks_on_a_narrow_screen() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;
    let fields = [
        ("pat_action", "create"),
        ("label", "ci"),
        ("scopes", "alice/proj:developer"),
    ];
    let created = post_pat(&app, &session, &fields).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);

    let html = pat_page(&app, &session).await;
    let css = session.get(&app, "/_assets/style.css").await.body;

    assert!(html.contains(r#"<table class="list pat-tokens">"#), "{html}");
    assert!(html.contains(r#"<td data-label="label">ci</td>"#), "{html}");
    assert!(css.contains("table.pat-tokens td[data-label]::before"));
}

#[tokio::test]
async fn the_custom_number_of_days_has_an_accessible_name() {
    let dir = tempfile::tempdir().unwrap();
    let (app, session) = app_with_alice(dir.path()).await;

    let html = pat_page(&app, &session).await;

    let (_, input) = html.split_once(r#"name="expires_days""#).unwrap();
    let input = input.split('>').next().unwrap();
    assert!(input.contains(r#"aria-label="custom lifetime in days""#), "{input}");
}

#[tokio::test]
async fn a_full_account_is_told_how_to_make_room() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    user(&ctx, "root", true).await;
    let repo = gitquarry_test_support::namespaces::owned_repo(&ctx, "root/proj")
        .await
        .uid;
    let root = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "root")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid;
    let tokens = gitquarry_test_support::git_tokens(&ctx, &root, &repo, 100).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let session = Session::login(&app, "root").await;
    let spanish = Session {
        cookie: format!("{}; locale=es", session.cookie),
        csrf: session.csrf.clone(),
    };
    let create = [
        ("pat_action", "create"),
        ("label", "one more"),
        ("scopes", "root/proj:reporter"),
    ];

    for (viewer, says) in [
        (
            &session,
            ["already has 100 tokens", "revoke one you no longer use", "90 days"],
        ),
        (
            &spanish,
            ["ya tiene 100 tokens", "revoca alguno que ya no uses", "90 días"],
        ),
    ] {
        let html = post_pat(&app, viewer, &create).await.body;
        for part in says {
            assert!(html.contains(part), "{part}: {html}");
        }
        assert!(!html.contains("<pre>gqpat_"), "{html}");
        // What was typed is still there to send again.
        assert!(html.contains(r#"value="one more""#), "{html}");
    }

    let revoke = [("pat_action", "revoke"), ("uid", tokens[0].uid.as_str())];
    post_pat(&app, &session, &revoke).await;
    let html = post_pat(&app, &session, &create).await.body;
    assert!(revealed_secret(&html).starts_with("gqpat_"), "{html}");
}
