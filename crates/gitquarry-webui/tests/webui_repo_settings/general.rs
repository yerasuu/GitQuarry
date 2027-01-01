//! The general section: description, visibility, archived, template flag.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::PASSWORD;

/// Regression: `owner` used to be a free `<select>` any admin could point
/// at an unrelated user/group, independent of the repo's actual namespace.
/// `save_conf` leaves it as it is, so there's nothing left to submit here —
/// and a hand-crafted `owner` field is ignored.
#[tokio::test]
async fn owner_is_shown_read_only_and_a_submitted_owner_is_ignored() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings"), Some(&root)).await.body;
    assert!(!html.contains(r#"<select name="owner""#), "{html}");
    assert!(html.contains(">alice "), "{html}");
    assert!(html.contains("move the repo below"), "{html}");

    let before = gq.config().await.owner;
    let saved = gq.save(&root, &[("owner", "root"), ("description", "d")]).await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    let after = gq.config().await;
    assert_eq!(after.description.as_deref(), Some("d"));
    assert_eq!(after.owner, before);
}

/// The namespace may be another account's by now, and the save anybody's who was
/// given the repo (#1418, CWE-708).
#[tokio::test]
async fn a_save_or_a_rename_does_not_give_the_repo_to_whoever_has_its_namespace() {
    let gq = Instance::new().await;
    gq.user_with_perm("carol", Permission::Owner).await;
    gq.grant("alice", Permission::Owner).await;
    let deleted = Some(OwnerRef::User(Uid::new()));
    gq.set_owner(deleted.clone()).await;

    for who in ["carol", "alice"] {
        let session = gq.login(who).await;
        let saved = gq.save(&session, &[("description", who)]).await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        let config = gq.config().await;
        assert_eq!((config.description.as_deref(), &config.owner), (Some(who), &deleted));
    }

    let uid = gq.resolved().await.uid;
    let alice = gq.login("alice").await;
    let rename = |to| {
        [
            ("conf_action", "move_repo"),
            ("reauth", PASSWORD),
            ("new_namespace", "alice"),
            ("new_local_name", to),
            ("confirm_name", REPO),
        ]
    };
    let renamed = gq.save(&alice, &rename("renamed")).await;
    assert_eq!(renamed.status, StatusCode::SEE_OTHER, "{}", renamed.body);
    let (config, _etag) = gq.ctx.remote_for_uid(&uid).get_repo_config().await.unwrap();
    assert_eq!((config.full_name.as_str(), &config.owner), ("alice/renamed", &deleted));
}

/// With no owner on record a rename would have to take it from the name, which is
/// for an admin to say.
#[tokio::test]
async fn only_an_admin_renames_a_repo_with_no_owner_on_record() {
    let gq = Instance::new().await;
    gq.grant("alice", Permission::Owner).await;
    gq.set_owner(None).await;
    let rename = [
        ("conf_action", "move_repo"),
        ("reauth", PASSWORD),
        ("new_namespace", "alice"),
        ("new_local_name", "renamed"),
        ("confirm_name", REPO),
    ];

    let refused = gq.save(&gq.login("alice").await, &rename).await;
    let why = gitquarry_i18n::shared::repo::move_target_not_allowed(gitquarry_i18n::Locale::En, "alice");
    assert!(
        refused.body.contains(&maud::html! { (why) }.into_string()),
        "{}",
        refused.body
    );
    let config = gq.config().await;
    assert_eq!((config.full_name.as_str(), config.owner), (REPO, None));

    let renamed = gq.save(&gq.login("root").await, &rename).await;
    assert_eq!(renamed.status, StatusCode::SEE_OTHER, "{}", renamed.body);
    let alice = gitquarry_core::domain::repo::resolve_owner_ref(&gq.ctx, "alice").await;
    let repo = gq.ctx.resolve_repo("alice/renamed").await.unwrap().unwrap();
    let owner = repo.remote.get_repo_config().await.unwrap().0.owner;
    assert_eq!(owner, alice.unwrap());
}

#[tokio::test]
async fn is_template_checkbox_is_unchecked_until_saved_checked() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings"), Some(&root)).await.body;
    assert!(
        html.contains(r#"input type="checkbox" name="is_template" value="1">"#),
        "{html}"
    );

    gq.save(&root, &[("is_template", "1")]).await;
    let html = gq.get(&settings_url("settings"), Some(&root)).await.body;
    assert!(
        html.contains(r#"input type="checkbox" name="is_template" value="1" checked"#),
        "{html}"
    );
}

/// The description is typed by whoever manages the repo and shown to
/// every admin who opens this page.
#[tokio::test]
async fn a_stored_description_is_escaped_back_into_the_form() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    gq.save(&root, &[("description", r#""><script>alert(1)</script>"#)])
        .await;
    let html = gq.get(&settings_url("settings"), Some(&root)).await.body;
    assert!(!html.contains("<script>alert(1)</script>"), "{html}");
    assert!(
        html.contains(r#"name="description" value="&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;""#),
        "{html}"
    );
}

/// Each save moves the repo in or out of the visible index the anonymous
/// home page lists from, and the form reads the stored tier back.
#[tokio::test]
async fn saving_unlisted_and_back_moves_the_repo_off_and_onto_the_index() {
    use gitquarry_core::storage::entities::Visibility;
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings"), Some(&root)).await.body;
    assert!(html.contains(r#"<option value="unlisted">"#), "{html}");
    assert!(html.contains("Unlisted is not secret"), "{html}");

    for (field, visibility, on_index) in [
        ("unlisted", Visibility::Unlisted, false),
        ("private", Visibility::Private, false),
        ("unlisted", Visibility::Unlisted, false),
        ("public", Visibility::Public, true),
    ] {
        let saved = gq.save(&root, &[("reauth", PASSWORD), ("visibility", field)]).await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        assert_eq!(gq.config().await.visibility, visibility);
        let uids = gitquarry_core::storage::settings::list_visible_repo_uids(gq.ctx.backend().as_ref())
            .await
            .unwrap();
        assert_eq!(uids.contains(&gq.resolved().await.uid), on_index, "{field}");
        // The home page reads the index through a short-TTL cache, so only
        // the hiding half shows there at once: the per-repo recheck drops a
        // cached uid whose config is no longer listed.
        if !on_index {
            let index = gq.get("/", None).await.body;
            assert!(!index.contains(REPO), "{field}: {index}");
        }
    }

    gq.save(&root, &[("reauth", PASSWORD), ("visibility", "unlisted")])
        .await;
    let html = gq.get(&settings_url("settings"), Some(&root)).await.body;
    assert!(html.contains(r#"<option value="unlisted" selected>"#), "{html}");
}

/// The same detail the API records for `PATCH /_api/v1/repos/{uid}`, so a
/// visibility flip reads alike whichever surface made it.
/// The title bar is outside the section an async save replaces, and shows the
/// visibility, the description and the archived notice (#1091).
#[tokio::test]
async fn an_async_save_brings_the_title_bar_up_to_date() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings"), Some(&root)).await.body;
    assert!(page.contains(r##"data-async-extra-target="#title-bar""##), "{page}");
    assert_eq!(page.matches(r#"id="title-bar""#).count(), 1, "{page}");

    for (visibility, badge) in [
        ("private", Some("private")),
        ("unlisted", Some("unlisted")),
        ("public", None),
    ] {
        let fields = [
            ("reauth", PASSWORD),
            ("visibility", visibility),
            ("description", "Now described"),
        ];
        let saved = gq.save_async(&root, &fields).await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        // `app.js` takes the second root element for the extra target.
        let (section, title) = saved
            .body
            .split_once(r#"</div><table id="title-bar""#)
            .unwrap_or_else(|| panic!("no title bar: {}", saved.body));
        assert!(section.starts_with(r#"<div id="repo-settings-body">"#), "{section}");
        assert!(title.ends_with("</table>"), "{title}");
        assert!(title.contains("Now described"), "{title}");
        assert_eq!(title.contains(r#"class="badge""#), badge.is_some(), "{title}");
        assert!(title.contains(badge.unwrap_or_default()), "{title}");
    }
}

#[tokio::test]
async fn a_save_audits_the_visibility_flip_and_a_description_change() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let saved = gq
        .save(
            &root,
            &[("reauth", PASSWORD), ("visibility", "private"), ("description", "d")],
        )
        .await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);

    let audit = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap();
    let detail = audit
        .iter()
        .find(|e| e.action == "repo.set_conf" && e.target == REPO)
        .and_then(|e| e.detail.as_deref());
    assert_eq!(
        detail,
        Some("visibility=public->private archived=false is_template=false description_changed=true")
    );
}

/// The rules of the API and `gitquarry repo set`, which this form went past.
#[tokio::test]
async fn a_description_the_api_refuses_is_refused_here_too() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let long = "x".repeat(1025);
    for (description, why) in [("one\u{7}two", "control characters"), (&long, "too long")] {
        let page = gq.save(&root, &[("description", description), ("archived", "1")]).await;
        assert!(page.body.contains(why), "{}", page.body);
        let config = gq.config().await;
        assert!(config.description.is_none() && !config.archived);
    }
}
