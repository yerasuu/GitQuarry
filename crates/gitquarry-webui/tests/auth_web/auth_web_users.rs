//! `/_users`: the admin-only user/role page, driven through `router()` with
//! a real admin session (`carol`) — and refused to everyone else.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, User, UserIndexes};
use gitquarry_core::auth::token_permissions::{CreateIn, Level, Permissions, Subject};
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::owned_repo;
use gitquarry_test_support::undeletable::{Undeletable, refusing_deletes};
use gitquarry_test_support::{PASSWORD, Session, avatar, avatar_owners, ctx, post_form, send, stored_by_names};
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

async fn setup(root: &std::path::Path) -> (Arc<AppContext>, axum::Router, Session) {
    let ctx = Arc::new(ctx(root));
    gitquarry_test_support::user(&ctx, "carol", true).await;
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;
    (ctx, app, carol)
}

async fn user(ctx: &AppContext, username: &str) -> User {
    access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap()
        .0
        .unwrap()
}

async fn users_page(app: &axum::Router, session: &Session, uri: &str) -> String {
    let page = session.get(app, uri).await;
    assert_eq!(page.status, StatusCode::OK, "GET {uri}");
    page.body
}

#[tokio::test]
async fn only_an_admin_reaches_the_page_or_its_actions() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, _carol) = setup(dir.path()).await;

    let page = Session::get_as(&app, "/_users", None).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.location(), "/_login?return_to=/_users");

    let alice = Session::login(&app, "alice").await;
    assert_eq!(alice.get(&app, "/_users").await.status, StatusCode::FORBIDDEN);
    // Alice's own session and its token, pointed at the admin action.
    let fields = [
        ("user_action", "toggle_admin"),
        ("username", "alice"),
        ("is_admin", "1"),
    ];
    let page = alice.post(&app, "/_users", &fields).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(!user(&ctx, "alice").await.is_admin);
}

#[tokio::test]
async fn a_users_post_without_the_session_csrf_token_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;

    let fields = [
        ("csrf", "forged"),
        ("user_action", "toggle_admin"),
        ("username", "alice"),
        ("is_admin", "1"),
    ];
    assert_eq!(
        post_form(&app, "/_users", Some(&carol.cookie), &fields).await.status,
        StatusCode::BAD_REQUEST
    );
    assert!(!user(&ctx, "alice").await.is_admin);
}

#[tokio::test]
async fn users_page_echoes_the_search_query_in_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, carol) = setup(dir.path()).await;
    let html = users_page(&app, &carol, "/_users?q=ali").await;
    assert!(html.contains(r#"input name="q" value="ali""#), "{html}");
    assert!(html.contains(r#"id="user-card-alice""#), "{html}");
    assert!(!html.contains(r#"id="user-card-carol""#), "{html}");
}

#[tokio::test]
async fn a_user_card_lists_each_repo_grant_with_a_remove_button() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let public = gitquarry_core::storage::entities::Visibility::Public;
    gitquarry_core::domain::repo::create(
        &ctx,
        "acme/project-a",
        Some("Project A".to_string()),
        None,
        None,
        public,
    )
    .await
    .unwrap()
    .unwrap();
    let en = gitquarry_i18n::Locale::En;
    let _ = domain::user::set_repo_perm(&ctx, "alice", "acme/project-a", Some(Permission::Developer), en)
        .await
        .unwrap();
    let _ = domain::user::set_repo_perm(&ctx, "alice", "*", Some(Permission::Reporter), en)
        .await
        .unwrap();

    let html = users_page(&app, &carol, "/_users?q=alice").await;
    // Label and `full_name`: the row shows the former, its remove form
    // submits the latter.
    assert!(html.contains("<code>acme/Project A</code>"), "{html}");
    assert!(html.contains(r#"name="repo" value="acme/project-a""#), "{html}");
    assert!(html.contains(">developer</span>"), "{html}");
    assert!(html.contains("<code>*</code>"), "{html}");
    assert!(html.contains(">reporter</span>"), "{html}");
    assert!(html.contains(r#"value="remove_repo_perm""#), "{html}");

    let html = users_page(&app, &carol, "/_users?q=carol").await;
    assert!(html.contains("(no repos yet"), "{html}");
}

/// Regression: every action whose whole effect stays inside one user's own
/// card targets that card's own `id`; `delete_user` targets `#users-list`
/// instead, since it changes which cards exist. An async submit gets back
/// exactly the fragment its form names. Losing either quietly brings back
/// the browser's "confirm resubmission" dialog on F5 for that action.
#[tokio::test]
async fn card_actions_and_delete_target_the_right_fragment() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, carol) = setup(dir.path()).await;

    // `x-gq-async` because that is how `style/app.js` sends a `data-async`
    // submit, so only the fragment its target names comes back.
    let request = Request::post("/_users")
        .header(header::COOKIE, &carol.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(format!(
            "csrf={}&user_action=set_storage_quota&username=alice&storage_quota=5G",
            carol.csrf
        )))
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::OK);
    let card = page.body;
    assert!(
        card.starts_with(r#"<div class="card card-pad user-card" id="user-card-alice">"#),
        "{card}"
    );
    assert_eq!(
        card.matches(r##"data-async data-async-target="#user-card-alice""##)
            .count(),
        7,
        "{card}"
    );
    assert_eq!(
        card.matches(r##"data-async data-async-target="#users-list""##).count(),
        1,
        "{card}"
    );

    let request = Request::post("/_users")
        .header(header::COOKIE, &carol.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(format!(
            "csrf={}&user_action=delete_user&username=alice&reauth={PASSWORD}",
            carol.csrf
        )))
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::OK);
    let list = page.body;
    assert!(list.starts_with(r#"<div id="users-list">"#), "{list}");
    assert!(!list.contains("user-card-alice"), "{list}");
}

#[tokio::test]
async fn a_user_card_offers_totp_disable_only_when_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;

    let html = users_page(&app, &carol, "/_users?q=alice").await;
    assert!(!html.contains(r#"value="disable_totp""#), "{html}");

    let (alice, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let mut alice = alice.unwrap();
    alice.totp_enabled = true;
    alice.totp_secret = Some("JBSWY3DPEHPK3PXP".to_string());
    let _ = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &alice, etag.as_deref())
        .await
        .unwrap();
    let html = users_page(&app, &carol, "/_users?q=alice").await;
    assert!(html.contains(r#"value="disable_totp""#), "{html}");

    carol
        .post(
            &app,
            "/_users",
            &[
                ("user_action", "disable_totp"),
                ("reauth", PASSWORD),
                ("username", "alice"),
            ],
        )
        .await;
    assert!(!user(&ctx, "alice").await.totp_enabled);
}

#[tokio::test]
async fn toggle_federation_moderator_flips_the_flag_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let fields = [
        ("user_action", "toggle_federation_moderator"),
        ("reauth", PASSWORD),
        ("username", "alice"),
    ];

    let page = carol.post(&app, "/_users", &fields).await;
    assert_eq!(page.status, StatusCode::OK);
    let alice = user(&ctx, "alice").await;
    assert!(alice.is_federation_moderator);
    assert!(!alice.is_admin);

    carol.post(&app, "/_users", &fields).await;
    assert!(!user(&ctx, "alice").await.is_federation_moderator);
}

#[tokio::test]
async fn a_refused_user_says_what_is_taken_in_the_viewers_language() {
    use gitquarry_i18n::Locale::{En, Es};
    use gitquarry_i18n::shared::auth::name_already_taken;
    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK787z0ABFAXS4w2j6x8H+c/+hhOEFYZwauXxV9nstMy alice@laptop";
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let first = [
        ("user_action", "add_user"),
        ("reauth", PASSWORD),
        ("username", "bob"),
        ("email", "bob@example.com"),
        ("pubkey", KEY),
    ];
    carol.post(&app, "/_users", &first).await;
    assert_eq!(user(&ctx, "bob").await.pubkeys.len(), 1);

    let spanish = Session {
        cookie: format!("{}; locale=es", carol.cookie),
        csrf: carol.csrf.clone(),
    };
    // An admin isn't told to check that the address or the key is theirs.
    for (session, locale, email_taken, key_taken) in [
        (
            &carol,
            En,
            "that email can't be used: it is already in use",
            "that key can't be added: it is already in use",
        ),
        (
            &spanish,
            Es,
            "ese email no se puede usar: ya está en uso",
            "esa clave no se puede añadir: ya está en uso",
        ),
    ] {
        for (action, username, email, pubkey, refusal) in [
            ("add_user", "dan", "bob@example.com", "", email_taken.to_string()),
            ("add_user", "dan", "", KEY, key_taken.to_string()),
            ("add_user", "dan", "dan@example.com", KEY, key_taken.to_string()),
            (
                "add_user",
                "alice",
                "bob@example.com",
                KEY,
                name_already_taken(locale, "alice"),
            ),
            ("set_email", "alice", "bob@example.com", "", email_taken.to_string()),
            ("add_pubkey", "alice", "", KEY, key_taken.to_string()),
        ] {
            let fields = [
                ("user_action", action),
                ("reauth", PASSWORD),
                ("username", username),
                ("email", email),
                ("pubkey", pubkey),
            ];
            let html = session.post(&app, "/_users", &fields).await.body;
            assert!(html.contains(&refusal), "{username} {email}: {html}");
            if username == "dan" {
                assert!(!html.contains(&name_already_taken(locale, "dan")), "{html}");
            }
        }
    }
}

/// Which key it was, as `gitquarry user ssh-key` and `/_account/keys` record.
#[tokio::test]
async fn an_ssh_key_added_or_removed_is_audited_with_its_fingerprint() {
    const PUBKEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK787z0ABFAXS4w2j6x8H+c/+hhOEFYZwauXxV9nstMy alice@laptop";
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let fingerprint = access::key_fingerprint(PUBKEY).unwrap();

    for (action, field, value) in [
        ("add_pubkey", "pubkey", format!(" {PUBKEY}\n")),
        ("remove_pubkey", "fingerprint", fingerprint.clone()),
    ] {
        let fields = [
            ("user_action", action),
            ("reauth", PASSWORD),
            ("username", "alice"),
            (field, value.as_str()),
        ];
        carol.post(&app, "/_users", &fields).await;
    }

    let mut entries = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    entries.reverse();
    let found: Vec<_> = entries
        .iter()
        .map(|e| {
            (
                e.actor.as_str(),
                e.action.as_str(),
                e.target.as_str(),
                e.detail.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("carol", "user.add_pubkey", "alice", Some(fingerprint.as_str())),
            ("carol", "user.remove_pubkey", "alice", Some(fingerprint.as_str())),
        ]
    );
}

#[tokio::test]
async fn creating_a_user_with_an_ssh_key_is_audited_with_its_fingerprint() {
    const PUBKEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK787z0ABFAXS4w2j6x8H+c/+hhOEFYZwauXxV9nstMy alice@laptop";
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let pubkey = format!(" {PUBKEY}\n");
    let fields = [
        ("user_action", "add_user"),
        ("reauth", PASSWORD),
        ("username", "bob"),
        ("email", "bob@example.com"),
        ("pubkey", pubkey.as_str()),
    ];
    carol.post(&app, "/_users", &fields).await;

    let entries = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    let created = entries.iter().find(|e| e.action == "user.add_user").unwrap();
    assert_eq!(created.detail, Some(access::key_fingerprint(PUBKEY).unwrap()));
}

/// The claim on the address is made before the account is stored and confirmed
/// after it, which fails here.
#[tokio::test]
async fn a_creation_that_fails_once_the_account_is_stored_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let (calm, _app, carol) = setup(dir.path()).await;
    let claim = User::EMAIL_INDEX.key("bob@example.com").unwrap();
    let down = Arc::new(AtomicBool::new(false));
    let breaks = Arc::clone(&down);
    let bucket = Interrupted::new(
        Undeletable::failing_while(Arc::clone(&calm.backend), &claim, down),
        Before::PutUnder,
        ".conf/users.index/uid/",
        async move { breaks.store(true, Ordering::SeqCst) },
    );
    let app = gitquarry_webui::webui::router(Arc::new(AppContext {
        backend: Arc::new(bucket),
        cipher: Arc::clone(&calm.cipher),
        ..ctx(&dir.path().join("other"))
    }));
    let fields = [
        ("user_action", "add_user"),
        ("reauth", PASSWORD),
        ("username", "bob"),
        ("email", "bob@example.com"),
    ];

    let page = carol.post(&app, "/_users", &fields).await;

    assert!(page.body.contains("claim on their email couldn"), "{}", page.body);
    user(&calm, "bob").await;
    let entries = gitquarry_core::storage::audit::list_recent(&calm.backend(), &calm.cipher)
        .await
        .unwrap();
    let created: Vec<_> = entries.iter().filter(|e| e.action == "user.add_user").collect();
    assert_eq!(created.len(), 1, "{entries:?}");
    assert_eq!(
        (created[0].actor.as_str(), created[0].target.as_str()),
        ("carol", "bob")
    );
    let detail = created[0].detail.as_deref().unwrap_or_default();
    assert!(detail.contains("couldn't be confirmed"), "{detail}");
}

#[tokio::test]
async fn the_users_page_says_how_many_accounts_cannot_be_parsed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let html = users_page(&app, &carol, "/_users").await;
    assert!(!html.contains("can't be read"), "{html}");

    let key = ".conf/users/alice.json";
    let sealed = ctx.cipher.seal(key, b"not a user", CompressionStrategy::None).unwrap();
    let (_, etag) = ctx.backend.get(key).await.unwrap();
    let _ = ctx.backend.put_cas(key, sealed, etag.as_deref()).await.unwrap();
    let html = users_page(&app, &carol, "/_users").await;
    assert!(html.contains(r#"id="user-card-carol""#), "{html}");
    assert!(html.contains("1 can't be read"), "{html}");
}

#[tokio::test]
async fn a_user_that_cannot_be_decrypted_fails_the_users_page() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let key = ".conf/users/alice.json";
    let (_, etag) = ctx.backend.get(key).await.unwrap();
    let _ = ctx
        .backend
        .put_cas(key, b"garbage".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let page = carol.get(&app, "/_users").await;

    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
}

#[tokio::test]
async fn deleting_a_user_on_the_page_deletes_their_avatar() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    avatar(&ctx, "alice").await;
    avatar(&ctx, "carol").await;

    let fields = [
        ("user_action", "delete_user"),
        ("username", "alice"),
        ("reauth", PASSWORD),
    ];
    let page = carol.post(&app, "/_users", &fields).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(avatar_owners(ctx.backend().as_ref()).await, ["carol"]);
}

#[tokio::test]
async fn a_deleted_user_whose_avatar_the_bucket_keeps_is_not_shown_as_done() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = refusing_deletes(ctx(dir.path()), "avatars/");
    let ctx = Arc::new(ctx);
    gitquarry_test_support::user(&ctx, "carol", true).await;
    gitquarry_test_support::user(&ctx, "alice", false).await;
    avatar(&ctx, "alice").await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;

    let fields = [
        ("user_action", "delete_user"),
        ("username", "alice"),
        ("reauth", PASSWORD),
    ];
    let page = carol.post(&app, "/_users", &fields).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains("flash-err") && page.body.contains("avatar image"),
        "{}",
        page.body
    );
    let (alice, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert!(alice.is_none());
    let audited = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    assert!(
        audited.iter().any(|entry| entry.action == "user.delete_user"),
        "{audited:?}"
    );
}

#[tokio::test]
async fn a_deleted_user_is_audited_when_archived_credentials_stay_in_the_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(refusing_deletes(ctx(dir.path()), ".conf/users/.history/"));
    for (name, is_admin) in [("carol", true), ("alice", false), ("old", false)] {
        gitquarry_test_support::user(&ctx, name, is_admin).await;
    }
    // As an earlier version deleted it, with its record archived.
    User::delete(ctx.backend().as_ref(), &ctx.cipher, "old").await.unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;

    let fields = [
        ("user_action", "delete_user"),
        ("username", "alice"),
        ("reauth", PASSWORD),
    ];
    let page = carol.post(&app, "/_users", &fields).await;

    let (alice, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert!(alice.is_none());
    let audited = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    assert!(
        audited
            .iter()
            .any(|entry| entry.action == "user.delete_user" && entry.target == "alice" && entry.actor == "carol"),
        "{audited:?}"
    );
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains("flash-err") && page.body.contains("--archived-credentials"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn the_tokens_a_failed_deletion_revoked_are_audited() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(refusing_deletes(ctx(dir.path()), ".conf/users/alice.json"));
    for (name, is_admin) in [("carol", true), ("alice", false)] {
        gitquarry_test_support::user(&ctx, name, is_admin).await;
    }
    let token = serde_json::json!({ "uid": "t1", "owner": "alice" });
    let _ = s3db::Collection::new(".conf/tokens")
        .without_history()
        .put(ctx.backend().as_ref(), &ctx.cipher, "t1", &token, None)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;

    let fields = [
        ("user_action", "delete_user"),
        ("username", "alice"),
        ("reauth", PASSWORD),
    ];
    let page = carol.post(&app, "/_users", &fields).await;

    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
    user(&ctx, "alice").await;
    let audited = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    let entries: Vec<_> = audited
        .iter()
        .map(|e| {
            (
                e.actor.as_str(),
                e.action.as_str(),
                e.target.as_str(),
                e.detail.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        entries,
        [("carol", "federation_token.revoke", "t1", Some("owner=alice"))]
    );
}

/// The token is of an earlier `alice`, whose deletion left it.
#[tokio::test]
async fn the_tokens_an_undone_creation_revoked_are_audited() {
    let dir = tempfile::tempdir().unwrap();
    let calm = Arc::new(ctx(dir.path()));
    gitquarry_test_support::user(&calm, "carol", true).await;
    let token = serde_json::json!({ "uid": "t1", "owner": "alice", "token_hash": "0".repeat(64) });
    let _ = s3db::Collection::new(".conf/tokens")
        .without_history()
        .put(calm.backend().as_ref(), &calm.cipher, "t1", &token, None)
        .await
        .unwrap();
    let busy = gitquarry_test_support::name_taken_meanwhile(Arc::clone(&calm), "alice", &dir.path().join("other"));
    let app = gitquarry_webui::webui::router(Arc::new(busy));
    let carol = Session::login(&app, "carol").await;

    let page = carol
        .post(
            &app,
            "/_users",
            &[("user_action", "add_user"), ("reauth", PASSWORD), ("username", "alice")],
        )
        .await;

    assert!(page.body.contains("flash-err"), "{}", page.body);
    let (alice, _etag) = access::get_user(calm.backend().as_ref(), &calm.cipher, "alice")
        .await
        .unwrap();
    assert!(alice.is_none());
    let audited = gitquarry_core::storage::audit::list_recent(&calm.backend(), &calm.cipher)
        .await
        .unwrap();
    let entries: Vec<_> = audited
        .iter()
        .map(|e| {
            (
                e.actor.as_str(),
                e.action.as_str(),
                e.target.as_str(),
                e.detail.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        entries,
        [("carol", "federation_token.revoke", "t1", Some("owner=alice"))]
    );
}

/// The tokens may be revoked all the same, and only federation's log says so (#1334).
#[tokio::test]
async fn a_revocation_federation_never_answers_is_audited_as_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let mute = axum::Router::new().fallback(std::future::pending::<()>);
    let ctx = Arc::new(gitquarry_test_support::federation_served_by(ctx(dir.path()), mute).await);
    for (name, is_admin) in [("carol", true), ("alice", false)] {
        gitquarry_test_support::user(&ctx, name, is_admin).await;
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;

    for (action, username) in [("add_user", "bob"), ("delete_user", "alice")] {
        let fields = [("user_action", action), ("reauth", PASSWORD), ("username", username)];
        carol.post(&app, "/_users", &fields).await;
    }

    user(&ctx, "alice").await;
    let (bob, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "bob")
        .await
        .unwrap();
    assert!(bob.is_none());
    let audited = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    let mut trail: Vec<_> = audited
        .into_iter()
        .map(|e| format!("{} {} {} {}", e.actor, e.action, e.target, e.detail.unwrap_or_default()))
        .collect();
    trail.sort();
    assert_eq!(
        trail,
        [
            "carol federation_token.unconfirmed alice action=revoke, owner=alice, no answer from federation",
            "carol federation_token.unconfirmed bob action=revoke, owner=bob, no answer from federation",
        ]
    );
}

#[tokio::test]
async fn a_name_whose_deleted_account_left_repos_is_refused_saying_so() {
    use gitquarry_core::storage::entities::{OwnerRef, Visibility};
    use gitquarry_i18n::Locale::En;
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let owner = OwnerRef::User(user(&ctx, "alice").await.uid);
    let private = Visibility::Private;
    let created = gitquarry_core::domain::repo::create(&ctx, "alice/secret", None, Some(owner), None, private).await;
    assert!(created.unwrap().is_some());
    domain::user::delete(&ctx, "alice").await.unwrap();
    let refusal = maud::html! { (gitquarry_i18n::shared::auth::repos_left_under_name(En, "alice")) }.into_string();

    let add_user = [
        ("user_action", "add_user"),
        ("reauth", PASSWORD),
        ("username", "alice"),
        ("email", "alice@example.com"),
    ];
    let page = carol.post(&app, "/_users", &add_user).await;
    assert!(page.body.contains(&refusal), "{}", page.body);
    let add_group = [("group_action", "add_group"), ("reauth", PASSWORD), ("name", "alice")];
    let page = carol.post(&app, "/_groups", &add_group).await;
    assert!(page.body.contains(&refusal), "{}", page.body);

    let backend = ctx.backend();
    let (account, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    let (group, _etag) = access::get_group(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    assert!(account.is_none() && group.is_none());
}

/// The uid of a token of `username` that lists the users.
async fn admin_token(ctx: &AppContext, username: &str) -> Uid {
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::AdminRead]),
        ..ApiGrant::default()
    };
    let owner = user(ctx, username).await.uid;
    let made = pat::create_api(ctx, &owner, "agent", BTreeMap::new(), grant, Lifetime::Default).await;
    made.unwrap().unwrap().0.uid
}

/// Of `action`, the target and what is told of it.
async fn audited(ctx: &AppContext, action: &str) -> Vec<(String, String)> {
    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    let entries = entries
        .into_iter()
        .filter(|entry| entry.action == action && entry.actor == "carol");
    entries
        .map(|entry| (entry.target, entry.detail.unwrap_or_default()))
        .collect()
}

fn role<'a>(username: &'a str, is_admin: &'a str) -> [(&'a str, &'a str); 4] {
    [
        ("user_action", "toggle_admin"),
        ("username", username),
        ("is_admin", is_admin),
        ("reauth", PASSWORD),
    ]
}

#[tokio::test]
async fn taking_the_admin_role_off_revokes_the_tokens_over_the_instance() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    carol.post(&app, "/_users", &role("alice", "1")).await;
    assert!(user(&ctx, "alice").await.is_admin);
    let token = admin_token(&ctx, "alice").await;
    let anywhere = Permissions {
        levels: BTreeMap::from([(Subject::RepoCreate, Level::Write)]),
        create_in: Some(CreateIn::Instance),
        ..Permissions::default()
    };
    let alice = user(&ctx, "alice").await.uid;
    let made = pat::create_api(
        &ctx,
        &alice,
        "maker",
        BTreeMap::new(),
        anywhere.into(),
        Lifetime::Default,
    )
    .await;
    let anywhere = made.unwrap().unwrap().0.uid;

    let page = users_page(&app, &carol, "/_users").await;
    assert!(
        page.contains("their tokens with any admin_* permission, or that create repos in any namespace, are revoked"),
        "{page}"
    );
    let page = carol.post(&app, "/_users", &role("alice", "0")).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);

    assert!(!user(&ctx, "alice").await.is_admin);
    for token in [&token, &anywhere] {
        let left = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, token.as_str()).await;
        assert!(left.unwrap().is_none());
    }
    let revoked = audited(&ctx, "pat.revoke").await;
    assert_eq!(revoked.len(), 2, "{revoked:?}");
    assert!(revoked.iter().any(|(target, _)| target == anywhere.as_str()));
    let (_, detail) = revoked.iter().find(|(target, _)| target == token.as_str()).unwrap();
    assert!(
        detail.contains(" by=password") && detail.contains("admin_users:read"),
        "{detail}"
    );

    // From a page drawn before: it says what alice is to be, not to change it.
    carol.post(&app, "/_users", &role("alice", "0")).await;
    assert!(!user(&ctx, "alice").await.is_admin);
    let toggles = audited(&ctx, "user.toggle_admin").await;
    let told: Vec<_> = toggles.iter().rev().map(|(_, detail)| detail.as_str()).collect();
    assert_eq!(told, ["is_admin=true", "is_admin=false", "is_admin=false"]);
}

#[tokio::test]
async fn an_admin_token_the_bucket_keeps_is_told_and_keeps_its_owner_from_the_role() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(refusing_deletes(ctx(dir.path()), ".conf/pat/"));
    gitquarry_test_support::user(&ctx, "carol", true).await;
    gitquarry_test_support::user(&ctx, "alice", true).await;
    admin_token(&ctx, "alice").await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;

    for is_admin in ["0", "1"] {
        let page = carol.post(&app, "/_users", &role("alice", is_admin)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let told = page.body.contains("flash-err") && page.body.contains("could be revoked or limited");
        assert!(told, "{is_admin}: {}", page.body);
        assert!(!user(&ctx, "alice").await.is_admin, "{is_admin}");
    }
    let toggles = audited(&ctx, "user.toggle_admin").await;
    assert_eq!(toggles, [("alice".to_string(), "is_admin=false".to_string())]);
    assert!(audited(&ctx, "pat.revoke").await.is_empty());
}

#[tokio::test]
async fn giving_the_admin_role_takes_the_creation_of_repos_off_an_older_repo_admin_token() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, carol) = setup(dir.path()).await;
    let alice = user(&ctx, "alice").await.uid;
    let repo = owned_repo(&ctx, "alice/app").await.uid;
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoAdmin]),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(repo, Permission::Owner)]);
    let made = pat::create_api(&ctx, &alice, "agent", repos, grant, Lifetime::Default).await;
    let token = made.unwrap().unwrap().0.uid;
    stored_by_names(ctx.backend().as_ref(), &ctx.cipher, &token, &[ApiScope::RepoAdmin]).await;

    let page = users_page(&app, &carol, "/_users").await;
    assert!(
        page.contains("their older repo:admin tokens stop creating repos"),
        "{page}"
    );
    let page = carol.post(&app, "/_users", &role("alice", "1")).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);

    assert!(user(&ctx, "alice").await.is_admin);
    let left = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, token.as_str()).await;
    let grant = left.unwrap().unwrap().api.unwrap();
    assert!(grant.create_in.is_none() && !grant.permissions.contains_key(&Subject::RepoCreate));
    let edits = audited(&ctx, "pat.edit").await;
    let [(target, detail)] = edits.as_slice() else {
        panic!("{edits:?}");
    };
    assert_eq!(target, token.as_str());
    assert!(
        detail.contains(" by=password") && detail.contains("create_in: instance -> none"),
        "{detail}"
    );
}
