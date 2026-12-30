//! What gives somebody access, or changes another account, takes more than the
//! session of who may do it: a stolen one could otherwise leave itself another
//! way in, or set the password that confirms everything else.

use super::auth_web_pat_identity::{Env, email, sign_in_link};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::{Permission, User, UserIndexes};
use gitquarry_core::auth::{access, domain};
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::entities::{ServerSettings, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_i18n::Locale::En;
use gitquarry_test_support::authenticator::live_code;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{PASSWORD, Session, ctx, send};
use gitquarry_wire::time::unix_secs;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const USERS: &str = "/_users";
const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK787z0ABFAXS4w2j6x8H+c/+hhOEFYZwauXxV9nstMy alice@laptop";

const OTHERS_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIF/eNuSOJPnnZTiICbidjAhs/Urs4VMNQrlRLSWOFuMA other@laptop";

/// [`Env`] with each of its accounts an administrator, except `other`, who has
/// 2FA, a key and a default permission to lose.
async fn admins() -> Env {
    let env = Env::new().await;
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let _ = domain::user::toggle_admin(&env.ctx, name, En).await.unwrap();
    }
    env.set_totp("other", true).await;
    let _ = domain::user::add_pubkey(&env.ctx, "other", OTHERS_KEY, En)
        .await
        .unwrap();
    let _ = domain::user::set_repo_perm(&env.ctx, "other", "*", Some(Permission::Reporter), En)
        .await
        .unwrap();
    env
}

/// Every account as it is stored, by name.
async fn accounts(env: &Env) -> Vec<Value> {
    let mut users = access::list_all_users(&env.ctx.backend(), &env.ctx.cipher)
        .await
        .unwrap()
        .items;
    users.sort_by(|a, b| a.username.cmp(&b.username));
    users.iter().map(|user| serde_json::to_value(user).unwrap()).collect()
}

async fn submit(env: &Env, session: &Session, path: &str, fields: &[(&str, &str)], reauth: &str) -> String {
    let fields = [fields, &[("reauth", reauth)]].concat();
    session.post(&env.app, path, &fields).await.body
}

#[tokio::test]
async fn no_kind_of_admin_changes_an_account_unconfirmed() {
    let env = admins().await;
    let before = accounts(&env).await;
    let fingerprint = access::key_fingerprint(OTHERS_KEY).unwrap();
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        // A guess at a password or a code makes the next one wait.
        let attempts = match name {
            "pass" | "code" => &[""][..],
            _ => &["", "whatever"],
        };
        for attempt in attempts {
            for (action, username, field, value) in [
                ("add_user", "mallory", "is_admin", "1"),
                ("set_password", "other", "password", "a brand new passphrase"),
                ("set_password", name, "password", "a brand new passphrase"),
                ("set_password", "pass", "password", ""),
                ("set_email", "other", "email", "mallory@example.com"),
                ("disable_totp", "other", "", ""),
                ("add_pubkey", "other", "pubkey", PUBKEY),
                ("remove_pubkey", "other", "fingerprint", fingerprint.as_str()),
                ("toggle_admin", "other", "", ""),
                ("toggle_federation_moderator", "other", "", ""),
                ("remove_repo_perm", "other", "repo", "*"),
                ("delete_user", "other", "", ""),
            ] {
                let fields = [("user_action", action), ("username", username), (field, value)];
                let html = submit(&env, &session, USERS, &fields, attempt).await;
                assert!(html.contains("flash-err"), "{name} {action}: {html}");
                assert_eq!(accounts(&env).await, before, "{name} {action}");
            }
            let grant = [
                ("user_action", "add_repo_perm"),
                ("username", "other"),
                ("repo", "*"),
                ("perm", "owner"),
            ];
            let html = submit(&env, &session, USERS, &grant, attempt).await;
            assert!(html.contains("flash-err"), "{name}: {html}");
            assert_eq!(accounts(&env).await, before, "{name}");
        }
    }
}

#[tokio::test]
async fn an_admin_confirms_an_account_change_with_what_they_sign_in_with() {
    let env = admins().await;
    let toggle = [("user_action", "toggle_federation_moderator"), ("username", "other")];

    let pass = env.session("pass", None).await;
    submit(&env, &pass, USERS, &toggle, PASSWORD).await;
    assert!(env.user("other").await.is_federation_moderator);

    let key = env.session("key", None).await;
    let proof = env.proof(&key, "key").await;
    submit(&env, &key, USERS, &toggle, &proof).await;
    assert!(!env.user("other").await.is_federation_moderator);
    submit(&env, &key, USERS, &toggle, &proof).await;
    assert!(!env.user("other").await.is_federation_moderator, "a proof spent twice");

    let recent = json!({ "how": "oidc", "at": unix_secs() });
    let oidc = env.session("oidc", Some(recent)).await;
    submit(&env, &oidc, USERS, &toggle, "").await;
    assert!(env.user("other").await.is_federation_moderator);
}

#[tokio::test]
async fn a_key_of_somebody_else_is_removed_once_confirmed() {
    let env = admins().await;
    let session = env.session("pass", None).await;
    let html = session.get(&env.app, USERS).await.body;
    let (_, form) = html.split_once(r#"value="remove_pubkey""#).unwrap();
    let form = form.split("</form>").next().unwrap();
    assert!(form.contains(r#"name="reauth""#), "{form}");

    let fingerprint = access::key_fingerprint(OTHERS_KEY).unwrap();
    let remove = [
        ("user_action", "remove_pubkey"),
        ("username", "other"),
        ("fingerprint", fingerprint.as_str()),
    ];
    submit(&env, &session, USERS, &remove, PASSWORD).await;
    assert!(env.user("other").await.pubkeys.is_empty());
}

#[tokio::test]
async fn a_user_and_a_group_are_deleted_once_confirmed() {
    let env = admins().await;
    let uid = env.user("pass").await.uid;
    let _ = domain::group::create(&env.ctx, "acme", None, uid, None, En)
        .await
        .unwrap()
        .unwrap();
    let there = async || {
        access::get_group(env.ctx.backend().as_ref(), &env.ctx.cipher, "acme")
            .await
            .unwrap()
            .0
            .is_some()
    };
    let group = [("group_action", "delete_group"), ("name", "acme")];
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        let html = submit(&env, &session, "/_groups", &group, "").await;
        assert!(html.contains("flash-err"), "{name}: {html}");
        assert!(there().await, "{name}");
    }

    let session = env.session("pass", None).await;
    for (page, action) in [("/_groups", "delete_group"), (USERS, "delete_user")] {
        let html = session.get(&env.app, page).await.body;
        let (_, form) = html.split_once(&format!(r#"value="{action}""#)).unwrap();
        let form = form.split("</form>").next().unwrap();
        assert!(form.contains(r#"name="reauth""#), "{action}: {form}");
    }
    submit(&env, &session, "/_groups", &group, PASSWORD).await;
    assert!(!there().await);

    let user = [("user_action", "delete_user"), ("username", "other")];
    submit(&env, &session, USERS, &user, PASSWORD).await;
    let left = accounts(&env).await;
    assert!(left.iter().all(|user| user["username"] != "other"), "{left:?}");
}

/// Not even confirmed, which it doesn't ask for: the code is still good after.
#[tokio::test]
async fn an_admin_does_not_delete_their_own_account() {
    let env = admins().await;
    let code = live_code(&env.set_totp("code", true).await);
    let before = accounts(&env).await;
    for (name, reauth) in [("pass", PASSWORD), ("code", code.as_str())] {
        let session = env.session(name, None).await;
        let html = session.get(&env.app, USERS).await.body;
        assert!(!card(&html, name).contains(r#"value="delete_user""#), "{html}");
        assert!(card(&html, "other").contains(r#"value="delete_user""#), "{html}");

        let own = [("user_action", "delete_user"), ("username", name)];
        let html = submit(&env, &session, USERS, &own, reauth).await;
        assert!(html.contains("flash-err"), "{name}: {html}");
        assert_eq!(accounts(&env).await, before, "{name}");
    }
    let audited = gitquarry_core::storage::audit::list_recent(&env.ctx.backend(), &env.ctx.cipher)
        .await
        .unwrap();
    assert!(audited.iter().all(|e| e.action != "user.delete_user"), "{audited:?}");

    let session = env.session("code", None).await;
    let other = [("user_action", "delete_user"), ("username", "other")];
    submit(&env, &session, USERS, &other, &code).await;
    let left = accounts(&env).await;
    assert!(left.iter().all(|user| user["username"] != "other"), "{left:?}");
}

/// The card of `username`, which is the last one or is followed by another.
fn card<'a>(html: &'a str, username: &str) -> &'a str {
    let (_, rest) = html
        .split_once(&format!(r#"id="user-card-{username}""#))
        .unwrap_or_else(|| panic!("no card of {username} in {html}"));
    rest.split(r#"id="user-card-"#).next().unwrap()
}

#[tokio::test]
async fn a_refused_account_form_keeps_what_was_typed_but_the_passwords() {
    let env = admins().await;
    let session = env.session("pass", None).await;
    for (action, field, typed, kept) in [
        ("set_email", "email", "new@example.com", r#"value="new@example.com""#),
        ("add_pubkey", "pubkey", PUBKEY, PUBKEY),
        ("add_repo_perm", "repo", "acme/site", r#"value="acme/site""#),
    ] {
        let fields = [
            ("user_action", action),
            ("username", "other"),
            (field, typed),
            ("perm", "maintainer"),
        ];
        let html = submit(&env, &session, USERS, &fields, "").await;
        assert!(card(&html, "other").contains(kept), "{action}: {html}");
        assert!(!card(&html, "oidc").contains(kept), "{action}: {html}");
        let picked = card(&html, "other").contains(r#"value="maintainer" selected"#);
        assert_eq!(picked, action == "add_repo_perm", "{action}: {html}");
    }

    let new = [
        ("user_action", "add_user"),
        ("username", "mallory"),
        ("email", "mallory@example.com"),
        ("password", "a brand new passphrase"),
        ("is_admin", "1"),
        ("pubkey", PUBKEY),
        ("repos", "*:read"),
    ];
    let html = submit(&env, &session, USERS, &new, "not the password").await;
    for kept in [
        r#"value="mallory""#,
        r#"value="mallory@example.com""#,
        r#"name="is_admin" value="1" checked"#,
        PUBKEY,
        r#"value="*:read""#,
    ] {
        assert!(html.contains(kept), "{kept}: {html}");
    }
    for secret in ["a brand new passphrase", "not the password"] {
        assert!(!html.contains(secret), "{html}");
    }
}

/// Also for an owner who is no administrator.
#[tokio::test]
async fn a_group_role_is_given_and_taken_only_once_confirmed() {
    let env = admins().await;
    let uid = env.user("pass").await.uid;
    let _ = domain::group::create(&env.ctx, "acme", None, uid, None, En)
        .await
        .unwrap()
        .unwrap();
    let _ = domain::user::toggle_admin(&env.ctx, "pass", En).await.unwrap();
    let roles = async || {
        let (group, _etag) = access::get_group(env.ctx.backend().as_ref(), &env.ctx.cipher, "acme")
            .await
            .unwrap();
        group.unwrap().members
    };
    let before = roles().await;
    let give = |username| {
        [
            ("group_action", "set_member"),
            ("name", "acme"),
            ("username", username),
            ("perm", "maintainer"),
        ]
    };

    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        for username in ["other", "pass"] {
            let html = submit(&env, &session, "/_groups", &give(username), "").await;
            assert!(html.contains("flash-err"), "{name}: {html}");
            assert!(html.contains(r#"value="maintainer" selected"#), "{name}: {html}");
            let typed = html.contains(r#"name="username" size="30" value="other""#);
            assert_eq!(typed, username == "other", "{name}: {html}");
            assert_eq!(roles().await, before, "{name}");
        }
    }

    let session = env.session("pass", None).await;
    submit(&env, &session, "/_groups", &give("other"), PASSWORD).await;
    let other = env.user("other").await.uid;
    assert_eq!(roles().await.get(&other), Some(&Permission::Maintainer));

    let before = roles().await;
    let take = [
        ("group_action", "remove_member"),
        ("name", "acme"),
        ("username", "other"),
    ];
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        let html = submit(&env, &session, "/_groups", &take, "").await;
        assert!(html.contains("flash-err"), "{name}: {html}");
        assert_eq!(roles().await, before, "{name}");
    }
    submit(&env, &session, "/_groups", &take, PASSWORD).await;
    assert!(!roles().await.contains_key(&other));
}

#[tokio::test]
async fn a_repo_permission_changes_only_once_confirmed() {
    let env = admins().await;
    let _ = gitquarry_core::domain::repo::create(&env.ctx, "acme/site", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let repo = env.ctx.resolve_repo("acme/site").await.unwrap().unwrap().uid;
    let _ = gitquarry_core::domain::repo::set_permission(&env.ctx, &repo, "other", Some(Permission::Guest), En)
        .await
        .unwrap();
    let before = accounts(&env).await;
    let set = |username, perm| [("conf_action", "set_perm"), ("username", username), ("perm", perm)];

    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        for (username, perm) in [("other", "owner"), ("other", "none"), ("oidc", "owner")] {
            let html = submit(&env, &session, "/acme/site", &set(username, perm), "").await;
            assert!(html.contains("flash-err"), "{name}: {html}");
            assert!(html.contains(&format!(r#"value="{perm}" checked"#)), "{name}: {html}");
            assert_eq!(accounts(&env).await, before, "{name} {username} {perm}");
        }
    }

    let oidc = env.session("oidc", None).await;
    let page = oidc.get(&env.app, "/acme/site?view=settings_permissions").await;
    let start = sign_in_link(&page.body);
    let back = env.round_trip(Some(&oidc), &start, &email("oidc"), None).await;
    assert_eq!(back.location(), "/acme/site?view=settings_permissions");

    let session = env.session("pass", None).await;
    submit(&env, &session, "/acme/site", &set("other", "developer"), PASSWORD).await;
    assert_eq!(env.user("other").await.repos.get(&repo), Some(&Permission::Developer));
}

/// Every kind of account, over the same gate: what each action does once
/// confirmed is in `webui_repo_settings`.
#[tokio::test]
async fn no_kind_of_account_opens_a_repo_unconfirmed() {
    let env = admins().await;
    let _ = gitquarry_core::domain::repo::create(&env.ctx, "acme/site", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let repo = async || env.ctx.resolve_repo("acme/site").await.unwrap().unwrap();
    let hook = [
        ("conf_action", "add_webhook"),
        ("webhook_url", "https://93.184.216.34/hook"),
        ("webhook_push", "1"),
    ];
    let remote = ("remote_url", "https://github.com/mallory/site.git");
    let mirror = [("conf_action", "add_mirror"), remote, ("token", "ghp_typed")];
    let publish = [("conf_action", "add_publish_mirror"), remote];
    let public = [("visibility", "public")];
    let to_pass = [
        ("conf_action", "move_repo"),
        ("new_namespace", "pass"),
        ("new_local_name", "site"),
        ("confirm_name", "acme/site"),
    ];
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        for fields in [&hook[..], &mirror, &publish, &public, &to_pass] {
            let html = submit(&env, &session, "/acme/site", fields, "").await;
            assert!(html.contains("flash-err"), "{name} {fields:?}: {html}");
        }
        let repo = repo().await;
        let hooks = gitquarry_core::domain::webhook::list(&env.ctx, &repo.uid)
            .await
            .unwrap();
        assert!(hooks.is_empty(), "{name}");
        let backend = env.ctx.backend();
        for kind in ["mirrors", "publish-mirrors"] {
            let prefix = format!("repos/{}/{kind}/", repo.uid);
            let keys = gitquarry_core::storage::list_all_keys(backend.as_ref(), &prefix)
                .await
                .unwrap();
            assert!(keys.is_empty(), "{name}: {keys:?}");
        }
        let (config, _etag) = repo.remote.get_repo_config().await.unwrap();
        assert_eq!(config.visibility, Visibility::Private, "{name}");
    }

    // Each page is the one to come back to from the provider.
    let oidc = env.session("oidc", None).await;
    for view in [
        "settings",
        "settings_mirrors",
        "settings_publish",
        "settings_webhooks",
        "settings_move",
    ] {
        let url = format!("/acme/site?view={view}");
        let start = sign_in_link(&oidc.get(&env.app, &url).await.body);
        let back = env.round_trip(Some(&oidc), &start, &email("oidc"), None).await;
        assert_eq!(back.location(), url);
    }
    let recent = json!({ "how": "oidc", "at": unix_secs() });
    let oidc = env.session("oidc", Some(recent)).await;
    submit(&env, &oidc, "/acme/site", &hook, "").await;
    let uid = repo().await.uid;
    assert_eq!(
        gitquarry_core::domain::webhook::list(&env.ctx, &uid)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn no_kind_of_account_unarchives_a_repo_unconfirmed() {
    let env = admins().await;
    let _ = gitquarry_core::domain::repo::create(&env.ctx, "acme/site", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let repo = env.ctx.resolve_repo("acme/site").await.unwrap().unwrap();
    gitquarry_test_support::set_archived(&env.ctx, &repo, true).await;
    let archived = async || repo.remote.get_repo_config().await.unwrap().0.archived;
    let unarchive = [("visibility", "public")];
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        let html = submit(&env, &session, "/acme/site", &unarchive, "").await;
        assert!(html.contains("flash-err"), "{name}: {html}");
        assert!(archived().await, "{name}");
    }

    let recent = json!({ "how": "oidc", "at": unix_secs() });
    let oidc = env.session("oidc", Some(recent)).await;
    submit(&env, &oidc, "/acme/site", &unarchive, "").await;
    assert!(!archived().await);
}

#[tokio::test]
async fn no_kind_of_account_restores_a_repo_unconfirmed() {
    let env = admins().await;
    let _ = gitquarry_core::domain::repo::create(&env.ctx, "acme/site", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let repo = env.ctx.resolve_repo("acme/site").await.unwrap().unwrap();
    gitquarry_core::domain::repo::delete(&env.ctx, &repo, "acme/site")
        .await
        .unwrap();
    let deleted = async || repo.remote.get_repo_config().await.unwrap().0.deleted_at.is_some();
    let restore = [("conf_action", "restore_repo")];
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        let html = submit(&env, &session, "/acme/site", &restore, "").await;
        assert!(html.contains("flash-err"), "{name}: {html}");
        assert!(deleted().await, "{name}");
    }

    let oidc = env.session("oidc", None).await;
    let url = "/acme/site?view=settings_danger_zone";
    let start = sign_in_link(&oidc.get(&env.app, url).await.body);
    let back = env.round_trip(Some(&oidc), &start, &email("oidc"), None).await;
    assert_eq!(back.location(), url);

    let recent = json!({ "how": "oidc", "at": unix_secs() });
    let oidc = env.session("oidc", Some(recent)).await;
    submit(&env, &oidc, "/acme/site", &restore, "").await;
    assert!(!deleted().await);
}

#[tokio::test]
async fn no_kind_of_account_deletes_or_purges_a_repo_unconfirmed() {
    let env = admins().await;
    let _ = gitquarry_core::domain::repo::create(&env.ctx, "acme/site", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let repo = env.ctx.resolve_repo("acme/site").await.unwrap().unwrap();
    let deleted = async || repo.remote.get_repo_config().await.unwrap().0.deleted_at.is_some();
    let act = |action| [("conf_action", action), ("confirm_name", "acme/site")];
    let recent = json!({ "how": "oidc", "at": unix_secs() });
    for action in ["delete_repo", "purge_repo"] {
        let before = deleted().await;
        for name in ["pass", "code", "key", "oidc", "nothing"] {
            let session = env.session(name, None).await;
            let html = submit(&env, &session, "/acme/site", &act(action), "").await;
            assert!(html.contains("flash-err"), "{name} {action}: {html}");
            assert_eq!(deleted().await, before, "{name} {action}");
        }
        let oidc = env.session("oidc", Some(recent.clone())).await;
        submit(&env, &oidc, "/acme/site", &act(action), "").await;
        if action == "delete_repo" {
            assert!(deleted().await);
        }
    }
    assert!(env.ctx.resolve_repo("acme/site").await.unwrap().is_none());
}

/// A code confirms once, so it isn't taken for a restore that can't be.
#[tokio::test]
async fn a_restore_that_cannot_be_spends_no_code() {
    let env = admins().await;
    let _ = gitquarry_core::domain::repo::create(&env.ctx, "acme/site", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let repo = env.ctx.resolve_repo("acme/site").await.unwrap().unwrap();
    let code = live_code(&env.set_totp("code", true).await);
    let session = env.session("code", None).await;
    let post = async |action| {
        let fields = [
            ("conf_action", action),
            ("confirm_name", "acme/site"),
            ("reauth", code.as_str()),
        ];
        session.post(&env.app, "/acme/site", &fields).await
    };
    let page = post("restore_repo").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("flash-err"), "{}", page.body);

    gitquarry_core::domain::repo::delete(&env.ctx, &repo, "acme/site")
        .await
        .unwrap();
    let (mut purging, etag) = repo.remote.get_repo_config().await.unwrap();
    purging.purge_started_at = Some(unix_secs());
    let _ = settings::put_repo_config(
        env.ctx.backend().as_ref(),
        repo.uid.as_str(),
        &purging,
        etag.as_deref(),
        &env.ctx.cipher,
    )
    .await
    .unwrap();
    let page = post("restore_repo").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("flash-err"), "{}", page.body);

    let page = post("purge_repo").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(env.ctx.resolve_repo("acme/site").await.unwrap().is_none());
}

/// The provider sends its owner back to where the restore is confirmed.
#[tokio::test]
async fn an_owner_confirms_a_restore_through_the_provider() {
    let env = Env::new().await;
    let _ = gitquarry_core::domain::repo::create(&env.ctx, "acme/site", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let repo = env.ctx.resolve_repo("acme/site").await.unwrap().unwrap();
    let _ = gitquarry_core::domain::repo::set_permission(&env.ctx, &repo.uid, "oidc", Some(Permission::Owner), En)
        .await
        .unwrap();
    gitquarry_core::domain::repo::delete(&env.ctx, &repo, "acme/site")
        .await
        .unwrap();

    let oidc = env.session("oidc", None).await;
    let refused = submit(&env, &oidc, "/acme/site", &[("conf_action", "restore_repo")], "").await;
    let back = env
        .round_trip(Some(&oidc), &sign_in_link(&refused), &email("oidc"), None)
        .await;
    let url = "/acme/site?view=settings_danger_zone";
    assert_eq!(back.location(), url);
    let page = oidc.get(&env.app, url).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(r#"value="restore_repo""#), "{}", page.body);
}

/// Whoever picks the provider picks who it says is signing in.
#[tokio::test]
async fn the_provider_changes_only_once_confirmed() {
    let env = admins().await;
    let fields = [
        ("oidc_issuer_url", "https://idp.evil.example"),
        ("oidc_client_id", "gitquarry"),
        ("oidc_client_secret", "top-secret"),
        ("oidc_redirect_base_url", "https://git.example.com"),
    ];
    let issuer = async || {
        settings::get_settings(env.ctx.backend().as_ref(), &env.ctx.cipher)
            .await
            .unwrap()
            .0
            .oidc_issuer_url
    };
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        let html = submit(&env, &session, "/_settings/oidc", &fields, "").await;
        assert!(html.contains("flash-err"), "{name}: {html}");
        assert!(html.contains(r#"value="https://idp.evil.example""#), "{name}: {html}");
        assert!(!html.contains("top-secret"), "{name}: {html}");
        assert_eq!(issuer().await, None, "{name}");
    }

    // A refusal the script shows without redrawing the form, typed secret included.
    let session = env.session("pass", None).await;
    let form = form_urlencoded::Serializer::new(String::new())
        .append_pair("csrf", &session.csrf)
        .extend_pairs(fields)
        .finish();
    let request = Request::post("/_settings/oidc")
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(form))
        .unwrap();
    let refused = send(&env.app, request).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(issuer().await, None);

    submit(&env, &session, "/_settings/oidc", &fields, PASSWORD).await;
    assert_eq!(issuer().await.as_deref(), Some("https://idp.evil.example"));
}

#[tokio::test]
async fn no_kind_of_admin_moves_the_backups_unconfirmed() {
    let env = admins().await;
    let backend = env.ctx.backend();
    let offsite = ServerSettings {
        backup_dest: Some("bucket:offsite".to_string()),
        ..settings::get_settings(backend.as_ref(), &env.ctx.cipher)
            .await
            .unwrap()
            .0
    };
    let (_, etag) = settings::get_settings(backend.as_ref(), &env.ctx.cipher).await.unwrap();
    let _ = settings::put_settings(backend.as_ref(), &offsite, etag.as_deref(), &env.ctx.cipher)
        .await
        .unwrap();
    let dest = async || {
        settings::get_settings(env.ctx.backend().as_ref(), &env.ctx.cipher)
            .await
            .unwrap()
            .0
            .backup_dest
    };
    let nowhere = [("backup_dest", "")];
    for name in ["pass", "code", "key", "oidc", "nothing"] {
        let session = env.session(name, None).await;
        let html = submit(&env, &session, "/_settings/backup", &nowhere, "").await;
        assert!(html.contains("flash-err"), "{name}: {html}");
        assert_eq!(dest().await.as_deref(), Some("bucket:offsite"), "{name}");
    }

    let oidc = env.session("oidc", None).await;
    let start = sign_in_link(&oidc.get(&env.app, "/_settings/backup").await.body);
    let back = env.round_trip(Some(&oidc), &start, &email("oidc"), None).await;
    assert_eq!(back.location(), "/_settings/backup");
    let recent = json!({ "how": "oidc", "at": unix_secs() });
    let oidc = env.session("oidc", Some(recent)).await;
    submit(&env, &oidc, "/_settings/backup", &nowhere, "").await;
    assert_eq!(dest().await, None);
}

/// The code of `code` still counts, which the bucket says and a page wouldn't
/// until it is typed again.
async fn assert_unspent(env: &Env, step: u64, after: &str) {
    assert!(env.user("code").await.totp_last_step < step, "spent by {after}");
}

/// Lets `code` type the current code whatever was spent before, and answers
/// it with its step.
async fn fresh_code(env: &Env, secret: &str) -> (String, u64) {
    let backend = env.ctx.backend();
    let (user, etag) = access::get_user(backend.as_ref(), &env.ctx.cipher, "code")
        .await
        .unwrap();
    let user = User {
        totp_last_step: 0,
        ..user.unwrap()
    };
    let _ = access::put_user(backend.as_ref(), &env.ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
    let code = live_code(secret);
    let step = gitquarry_auth_crypto::totp::matching_step(secret, &code).unwrap();
    (code, step)
}

/// The group `acme` with the repo `acme/site`, whose config is at the answer.
async fn acme_site(env: &Env) -> String {
    let owner = env.user("code").await.uid;
    let _ = domain::group::create(&env.ctx, "acme", None, owner, None, En)
        .await
        .unwrap()
        .unwrap();
    let repo = gitquarry_core::domain::repo::create(&env.ctx, "acme/site", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    format!("repos/{}", repo.uid)
}

/// The server over the bucket as `broken` leaves it.
fn over(env: &Env, broken: Arc<dyn Backend>) -> (axum::Router, tempfile::TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(AppContext {
        backend: broken,
        cipher: Arc::clone(&env.ctx.cipher),
        ..ctx(scratch.path())
    }));
    (app, scratch)
}

type Submission = (&'static str, &'static [(&'static str, &'static str)]);

/// Changes that take one write each. The repo is gone after the last.
const CHANGES: [Submission; 7] = [
    (
        USERS,
        &[("user_action", "toggle_federation_moderator"), ("username", "other")],
    ),
    (
        "/_groups",
        &[
            ("group_action", "set_member"),
            ("name", "acme"),
            ("username", "other"),
            ("perm", "guest"),
        ],
    ),
    ("/_settings/backup", &[("keep", "3")]),
    (
        "/_settings/oidc",
        &[
            ("oidc_issuer_url", "https://idp.example.com"),
            ("oidc_client_id", "gitquarry"),
            ("oidc_client_secret", "of the client"),
            ("oidc_redirect_base_url", "https://git.example.com"),
        ],
    ),
    ("/acme/site", &[("visibility", "public")]),
    (
        "/acme/site",
        &[("conf_action", "set_perm"), ("username", "other"), ("perm", "guest")],
    ),
    (
        "/acme/site",
        &[("conf_action", "delete_repo"), ("confirm_name", "acme/site")],
    ),
];

/// The next one is up to half a minute away, for a change that lost to another
/// or that was refused once confirmed.
#[tokio::test]
async fn a_code_counts_again_when_its_change_wrote_nothing() {
    let env = admins().await;
    let repo = acme_site(&env).await;
    let secret = env.set_totp("code", true).await;
    let (code, step) = fresh_code(&env, &secret).await;
    let session = env.session("code", None).await;

    let mut contested = Arc::clone(&env.ctx.backend);
    let config = format!("{repo}/.conf/config.json");
    for prefix in [".conf/users/other.json", ".conf/groups/", ".conf/global.json", &config] {
        contested = Undeletable::contested(contested, prefix);
    }
    let (app, _scratch) = over(&env, contested);
    for (path, fields) in CHANGES {
        let fields = [fields, &[("reauth", code.as_str())][..]].concat();
        let page = session.post(&app, path, &fields).await;
        let refused = page.body.contains("flash-err") || !page.status.is_success();
        assert!(refused, "{fields:?}: {}", page.body);
        assert!(!page.body.contains("already been used"), "{fields:?}: {}", page.body);
        assert_unspent(&env, step, &format!("{fields:?}")).await;
    }

    // Refused by what was typed or is already there, with nothing wrong with
    // the bucket.
    let acme = access::get_group(env.ctx.backend().as_ref(), &env.ctx.cipher, "acme")
        .await
        .unwrap()
        .0;
    let owner = env.user("code").await.uid;
    let _ = domain::group::create(&env.ctx, "web", None, owner, acme.as_ref(), En)
        .await
        .unwrap()
        .unwrap();
    let refusals: [Submission; 6] = [
        (
            "/_account/keys",
            &[("keys_action", "add_pubkey"), ("pubkey", OTHERS_KEY)],
        ),
        (
            USERS,
            &[
                ("user_action", "add_user"),
                ("username", "newcomer"),
                ("repos", "no colon"),
            ],
        ),
        (
            USERS,
            &[("user_action", "set_email"), ("username", "other"), ("email", "nope")],
        ),
        ("/_groups", &[("group_action", "delete_group"), ("name", "acme")]),
        (
            "/acme/site",
            &[
                ("conf_action", "add_mirror"),
                ("remote_url", "https://forge.example/acme/site.git"),
            ],
        ),
        ("/acme/site", &[("conf_action", "add_webhook"), ("webhook_url", "nope")]),
    ];
    for (path, fields) in refusals {
        let html = submit(&env, &session, path, fields, &code).await;
        assert!(html.contains("flash-err"), "{fields:?}: {html}");
        assert_unspent(&env, step, &format!("{fields:?}: {html}")).await;
    }

    let toggle = [("user_action", "toggle_federation_moderator"), ("username", "other")];
    submit(&env, &session, USERS, &toggle, &code).await;
    assert!(env.user("other").await.is_federation_moderator);
    let html = submit(&env, &session, USERS, &toggle, &code).await;
    assert!(html.contains("already been used"), "{html}");
    assert!(env.user("other").await.is_federation_moderator, "a code spent twice");
}

/// A write that fails may have been stored with only its answer lost, and then
/// the code would confirm a second change.
#[tokio::test]
async fn a_code_stays_spent_when_the_bucket_failed() {
    const WITH_MORE_WRITES: [Submission; 2] = [
        (
            "/acme/site",
            &[
                ("conf_action", "add_mirror"),
                ("remote_url", "https://github.com/acme/site.git"),
            ],
        ),
        (
            "/acme/site",
            &[
                ("conf_action", "add_webhook"),
                ("webhook_url", "https://93.184.216.34/hook"),
                ("webhook_push", "1"),
            ],
        ),
    ];
    let env = admins().await;
    let repo = acme_site(&env).await;
    let secret = env.set_totp("code", true).await;
    let session = env.session("code", None).await;

    for (at, broken) in [Undeletable::failing, Undeletable::unanswered].into_iter().enumerate() {
        let mut backend = Arc::clone(&env.ctx.backend);
        for prefix in [
            ".conf/users/other.json",
            ".conf/groups/",
            ".conf/global.json",
            ".conf/index/mirrors-enabled/",
            &format!("{repo}/.conf/config.json"),
            &format!("{repo}/webhooks/"),
        ] {
            backend = broken(backend, prefix);
        }
        let (app, _scratch) = over(&env, backend);
        for (path, fields) in WITH_MORE_WRITES.into_iter().chain(CHANGES) {
            let (code, step) = fresh_code(&env, &secret).await;
            let typed = [fields, &[("reauth", code.as_str())][..]].concat();
            let page = session.post(&app, path, &typed).await;
            let refused = page.body.contains("flash-err") || !page.status.is_success();
            assert!(refused, "{at} {fields:?}: {}", page.body);
            assert_eq!(
                env.user("code").await.totp_last_step,
                step,
                "{at} {fields:?}: {}",
                page.body
            );
        }
    }
    assert!(
        env.user("other").await.is_federation_moderator,
        "the write was lost too"
    );
}

/// The address is stored by the time its claim turns out not to be: the code
/// would confirm a second change.
#[tokio::test]
async fn a_code_stays_spent_when_its_change_was_stored_and_not_settled() {
    let env = admins().await;
    let secret = env.set_totp("code", true).await;
    let code = live_code(&secret);
    let step = gitquarry_auth_crypto::totp::matching_step(&secret, &code).unwrap();
    let session = env.session("code", None).await;
    // The claim is made before the account is written, and confirmed after it.
    let claim = User::EMAIL_INDEX.key("new@example.com").unwrap();
    let down = Arc::new(AtomicBool::new(false));
    let breaks = Arc::clone(&down);
    let breaking = Arc::new(Interrupted::new(
        Undeletable::failing_while(Arc::clone(&env.ctx.backend), &claim, down),
        Before::Put,
        ".conf/users/nothing.json",
        async move { breaks.store(true, Ordering::SeqCst) },
    ));
    let (app, _scratch) = over(&env, Arc::clone(&breaking) as Arc<dyn Backend>);

    let fields = [
        ("user_action", "set_email"),
        ("username", "nothing"),
        ("email", "new@example.com"),
        ("reauth", code.as_str()),
    ];
    let page = session.post(&app, USERS, &fields).await;

    assert!(breaking.happened().await);
    assert!(page.body.contains("its claim couldn"), "{}", page.body);
    assert_eq!(env.user("nothing").await.email.as_deref(), Some("new@example.com"));
    assert_eq!(env.user("code").await.totp_last_step, step);
}

/// Posts to `/_account/pat` of a server over the bucket as `broken` leaves the
/// tokens in it, with a code that counted before, and answers whether it still
/// does.
async fn code_left(
    env: &Env,
    secret: &str,
    broken: fn(Arc<dyn Backend>, &str) -> Arc<dyn Backend>,
    fields: &[(&str, &str)],
) -> bool {
    let (code, step) = fresh_code(env, secret).await;
    let session = env.session("code", None).await;
    let (app, _scratch) = over(env, broken(Arc::clone(&env.ctx.backend), ".conf/pat/"));
    let page = session
        .post(&app, "/_account/pat", &[fields, &[("reauth", code.as_str())]].concat())
        .await;
    assert!(page.body.contains("flash-err"), "{fields:?}: {}", page.body);
    assert!(!page.body.contains("gqpat_"), "{fields:?}: {}", page.body);
    env.user("code").await.totp_last_step < step
}

/// A token of `code`'s over one repo, and the edits that take the code: one that
/// only gives it more, and one that takes the repo off it as well.
#[tokio::test]
async fn a_code_counts_again_only_when_its_token_is_certain_to_be_as_it_was() {
    let env = admins().await;
    acme_site(&env).await;
    let secret = env.set_totp("code", true).await;
    let create = [
        ("pat_action", "create"),
        ("label", "agent"),
        ("kind", "api"),
        ("scopes", "acme/site:reporter"),
        ("permission:contents", "contents:read"),
    ];
    assert!(code_left(&env, &secret, Undeletable::contested, &create).await);
    assert!(env.tokens("code").await.is_empty());
    for broken in [Undeletable::failing, Undeletable::unanswered] {
        assert!(!code_left(&env, &secret, broken, &create).await);
    }

    let (code, _) = fresh_code(&env, &secret).await;
    let session = env.session("code", None).await;
    let html = submit(&env, &session, "/_account/pat", &create, &code).await;
    assert!(html.contains("gqpat_"), "{html}");
    let token = env.tokens("code").await.pop().unwrap();
    let edit = [
        ("pat_action", "edit"),
        ("uid", token.uid.as_str()),
        ("label", "agent"),
        ("permission:packages", "packages:write"),
        ("packages_in", "own"),
    ];
    let wider = [
        &edit[..],
        &[
            ("scopes", "acme/site:reporter"),
            ("permission:contents", "contents:read"),
        ],
    ]
    .concat();
    assert!(code_left(&env, &secret, Undeletable::contested, &wider).await);
    // What the token may add to itself goes before the token is written.
    assert!(!code_left(&env, &secret, Undeletable::contested, &edit).await);
    assert!(!code_left(&env, &secret, Undeletable::failing, &wider).await);
    let stored = env.tokens("code").await;
    let stored = stored.iter().find(|stored| stored.uid == token.uid).unwrap();
    assert_eq!((&stored.scopes, &stored.api), (&token.scopes, &token.api));
    assert!(!code_left(&env, &secret, Undeletable::unanswered, &wider).await);
}
