use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::username_lookups::MISSES_PER_MINUTE;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_i18n::Locale;
use gitquarry_test_support::PASSWORD;

const REFUSED: &str = "too many usernames";

/// Isolates the `<tr>...</tr>` for `username` by its hidden `username`
/// field, which is unique per row regardless of the identicon rendered
/// before the visible name.
fn row_for<'a>(html: &'a str, username: &str) -> &'a str {
    let marker = format!(r#"name="username" value="{username}""#);
    html.split("<tr>")
        .find(|row| row.contains(&marker))
        .unwrap_or_else(|| panic!("no row for {username} in {html}"))
}

#[tokio::test]
async fn perm_grid_checks_the_radio_matching_the_explicit_entry() {
    let gq = Instance::new().await;
    gq.user_with_perm("bob", Permission::Developer).await;
    gq.user_with_perm("carol", Permission::Reporter).await;
    gq.user("dave", true).await;
    gq.grant("dave", Permission::Reporter).await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_permissions"), Some(&root)).await.body;

    let bob = row_for(&html, "bob");
    assert!(bob.contains(r#"value="developer" checked"#), "{bob}");
    assert!(!bob.contains(r#"value="reporter" checked"#), "{bob}");
    assert!(!bob.contains(r#"value="none" checked"#), "{bob}");

    let carol = row_for(&html, "carol");
    assert!(carol.contains(r#"value="reporter" checked"#), "{carol}");

    let dave = row_for(&html, "dave");
    assert!(dave.contains("badge accent"), "admin badge missing: {dave}");
    assert!(!dave.contains(r#"value="none" checked"#), "{dave}");
}

#[tokio::test]
async fn perm_grid_says_so_without_granted_users() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_permissions"), Some(&root)).await.body;
    assert!(html.contains("no explicit permissions"), "{html}");
}

/// The repo's namespace owner grants a tier without being an admin, and
/// the grid reflects it.
#[tokio::test]
async fn the_owner_can_grant_a_tier_from_the_grid() {
    let gq = Instance::new().await;
    gq.user("bob", false).await;
    let alice = gq.login("alice").await;
    let saved = gq
        .save(
            &alice,
            &[
                ("conf_action", "set_perm"),
                ("username", "bob"),
                ("perm", "maintainer"),
                ("reauth", PASSWORD),
            ],
        )
        .await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert!(
        row_for(&saved.body, "bob").contains(r#"value="maintainer" checked"#),
        "{}",
        saved.body
    );
}

/// A `Maintainer` manages lower tiers, but someone already at `Maintainer`
/// or `Owner` is out of reach: lowering or removing them is an `Owner` decision,
/// however low the tier submitted.
#[tokio::test]
async fn a_maintainer_cannot_demote_or_remove_an_owner() {
    let gq = Instance::new().await;
    gq.user_with_perm("carol", Permission::Owner).await;
    gq.user_with_perm("mallory", Permission::Maintainer).await;
    gq.user("dave", false).await;
    let mallory = gq.login("mallory").await;

    for (target, perm) in [("carol", "reporter"), ("carol", "none"), ("mallory", "guest")] {
        let refused = gq
            .save(
                &mallory,
                &[("conf_action", "set_perm"), ("username", target), ("perm", perm)],
            )
            .await;
        assert_eq!(
            refused.status,
            StatusCode::FORBIDDEN,
            "{target} {perm}: {}",
            refused.body
        );
    }

    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_permissions"), Some(&root)).await.body;
    assert!(row_for(&html, "carol").contains(r#"value="owner" checked"#), "{html}");

    let granted = gq
        .save(
            &mallory,
            &[
                ("conf_action", "set_perm"),
                ("username", "dave"),
                ("perm", "developer"),
                ("reauth", PASSWORD),
            ],
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{}", granted.body);
}

/// A session whose account is gone is bounced to the login page, which has
/// to accept the repo as the place to come back to.
#[tokio::test]
async fn a_dead_session_logs_in_again_and_returns_to_the_repo() {
    let gq = Instance::new().await;
    gq.user("bob", false).await;
    let bob = gq.login("bob").await;
    gitquarry_core::auth::domain::user::delete(&gq.ctx, "bob")
        .await
        .unwrap();

    let bounced = gq.save(&bob, &[("conf_action", "set_description")]).await;
    assert_eq!(bounced.status, StatusCode::SEE_OTHER, "{}", bounced.body);
    let login = gq.get(bounced.location(), None).await;
    assert!(
        login.body.contains(&format!(r#"name="return_to" value="/{REPO}""#)),
        "{}",
        login.body
    );
}

/// Granting says whether the account exists, so a repo owner who keeps naming
/// accounts that don't must stop learning anything, existing names included
/// (CWE-204).
#[tokio::test]
async fn naming_many_unknown_users_ends_in_one_answer_for_every_name() {
    let gq = Instance::new().await;
    for name in ["bob", "carol"] {
        gq.user(name, false).await;
    }
    let alice = gq.login("alice").await;
    let grant = async |session, name: &str| {
        let fields = [
            ("conf_action", "set_perm"),
            ("username", name),
            ("perm", "reporter"),
            ("reauth", PASSWORD),
        ];
        gq.save(session, &fields).await.body
    };
    // Far more than the limit: naming accounts that exist is never counted.
    for _ in 0..3 * MISSES_PER_MINUTE {
        assert!(!grant(&alice, "bob").await.contains(REFUSED));
    }
    for i in 0..MISSES_PER_MINUTE {
        let name = format!("ghost{i}");
        let html = grant(&alice, &name).await;
        assert!(html.contains(&format!("user '{name}' doesn't exist")), "{html}");
    }
    for name in ["ghost", "carol"] {
        let html = grant(&alice, name).await;
        assert!(html.contains(REFUSED), "{name}: {html}");
        assert!(!html.contains(&format!("user '{name}'")), "{name}: {html}");
    }
    let carol = gitquarry_core::auth::access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "carol")
        .await
        .unwrap()
        .0
        .unwrap();
    assert!(carol.repos.is_empty(), "a refused grant was saved");

    // Per account, and never for an admin, who can list every account.
    let root = gq.login("root").await;
    for i in 0..=MISSES_PER_MINUTE {
        assert!(!grant(&root, &format!("ghost{i}")).await.contains(REFUSED));
    }
    assert!(!grant(&root, "carol").await.contains(REFUSED));
}

/// Refusing to touch a privileged account is an answer about it too: a
/// `Maintainer` over the limit gets the same one for a name whose account
/// already outranks them as for a name that matches nobody (CWE-204).
#[tokio::test]
async fn a_limited_maintainer_cannot_tell_a_privileged_account_from_a_missing_one() {
    let gq = Instance::new().await;
    gq.user_with_perm("mallory", Permission::Maintainer).await;
    gq.user("dave", false).await;
    let (backend, cipher) = (gq.ctx.backend(), &gq.ctx.cipher);
    let (dave, etag) = gitquarry_core::auth::access::get_user(backend.as_ref(), cipher, "dave")
        .await
        .unwrap();
    // Not on this repo's grid, so `mallory` has no other way to see it.
    let dave = gitquarry_core::auth::entities::User {
        default_permission: Some(Permission::Maintainer),
        ..dave.unwrap()
    };
    let _ = gitquarry_core::auth::access::put_user(backend.as_ref(), cipher, &dave, etag.as_deref())
        .await
        .unwrap();
    let mallory = gq.login("mallory").await;
    let grant = async |name: &str| {
        let fields = [
            ("conf_action", "set_perm"),
            ("username", name),
            ("perm", "reporter"),
            ("reauth", PASSWORD),
        ];
        gq.save(&mallory, &fields).await
    };

    assert_eq!(grant("dave").await.status, StatusCode::FORBIDDEN);
    for i in 0..MISSES_PER_MINUTE {
        let page = grant(&format!("ghost{i}")).await;
        assert!(!page.body.contains(REFUSED), "{}", page.body);
    }
    let missing = grant("ghost").await;
    assert!(missing.body.contains(REFUSED), "{}", missing.body);
    let existing = grant("dave").await;
    assert_eq!(existing.status, missing.status, "{}", existing.body);
    assert!(existing.body.contains(REFUSED), "{}", existing.body);
}

/// Whoever reviews who has access must not take the grid for all of it.
#[tokio::test]
async fn perm_grid_says_that_a_granted_user_cannot_be_read() {
    let gq = Instance::new().await;
    gq.user_with_perm("bob", Permission::Developer).await;
    gq.user_with_perm("carol", Permission::Reporter).await;
    let root = gq.login("root").await;
    let page = settings_url("settings_permissions");
    let html = gq.get(&page, Some(&root)).await.body;
    assert!(
        !html.contains("permissions are missing") && !html.contains("permission is missing"),
        "{html}"
    );

    let key = ".conf/users/bob.json";
    let sealed = gq
        .ctx
        .cipher
        .seal(key, b"not a user", CompressionStrategy::None)
        .unwrap();
    let (_, etag) = gq.ctx.backend.get(key).await.unwrap();
    let _ = gq.ctx.backend.put_cas(key, sealed, etag.as_deref()).await.unwrap();
    let html = gq.get(&page, Some(&root)).await.body;
    assert!(
        html.contains("a permission is missing from this list: 1 user"),
        "{html}"
    );
    row_for(&html, "carol");
}

/// Another server took the grant away, or closed the account, and this one still has both
/// as they were in its cache.
#[tokio::test]
async fn a_maintainer_another_process_has_just_demoted_changes_nothing() {
    for close_account in [false, true] {
        let mut gq = Instance::new().await;
        gq.user_with_perm("mallory", Permission::Maintainer).await;
        gq.user("dave", false).await;
        let elsewhere = gq.behind_a_cache();
        let mallory = gq.login("mallory").await;
        let page = gq.get(&format!("/{REPO}"), Some(&mallory)).await;
        assert_eq!(page.status, StatusCode::OK);
        let uid = gq.resolved().await.uid;
        if close_account {
            gitquarry_core::auth::domain::user::delete(&elsewhere, "mallory")
                .await
                .unwrap();
        } else {
            let _ = gitquarry_core::domain::repo::set_permission(&elsewhere, &uid, "mallory", None, Locale::En)
                .await
                .unwrap();
        }

        let fields = [
            ("conf_action", "set_perm"),
            ("username", "dave"),
            ("perm", "reporter"),
            ("reauth", PASSWORD),
        ];
        let saved = gq.save(&mallory, &fields).await;

        assert_ne!(saved.status, StatusCode::OK, "{}", saved.body);
        let (dave, _) = gitquarry_core::auth::access::get_user(elsewhere.backend().as_ref(), &elsewhere.cipher, "dave")
            .await
            .unwrap();
        assert!(dave.unwrap().repos.is_empty(), "close_account: {close_account}");
    }
}

#[tokio::test]
async fn each_role_radio_stays_on_the_line_of_its_label() {
    let gq = Instance::new().await;
    gq.user_with_perm("bob", Permission::Developer).await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_permissions"), Some(&root)).await.body;
    // bob's row and the form that adds access.
    assert_eq!(html.matches(r#"<span class="radio-group">"#).count(), 2, "{html}");
    let css = gq.get("/_assets/style.css", None).await.body;
    assert!(css.contains(".radio-group label { white-space: nowrap; }"), "{css}");
}
