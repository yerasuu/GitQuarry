//! Success notices and number errors of the account and settings forms, read
//! in the language the browser asks for.

use axum::http::StatusCode;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{PASSWORD, Session, ctx, user};
use std::sync::Arc;

const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK787z0ABFAXS4w2j6x8H+c/+hhOEFYZwauXxV9nstMy root@laptop";

async fn spanish_admin() -> (tempfile::TempDir, axum::Router, Session) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    user(&ctx, "root", true).await;
    repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let app = gitquarry_webui::webui::router(ctx);
    let mut session = Session::login(&app, "root").await;
    session.cookie.push_str("; locale=es");
    (dir, app, session)
}

#[tokio::test]
async fn saved_notices_follow_the_readers_language() {
    let (_dir, app, session) = spanish_admin().await;
    let add_user = [("user_action", "add_user"), ("username", "bob"), ("reauth", PASSWORD)];
    let add_key = [("keys_action", "add_pubkey"), ("pubkey", PUBKEY), ("reauth", PASSWORD)];
    for (path, fields, notice) in [
        (
            "/_account/appearance",
            &[("appearance_action", "set_theme_pref"), ("theme", "dark")][..],
            "guardado.",
        ),
        (
            "/_account/favorites",
            &[("favorites_action", "set_visibility"), ("favorites_public", "1")],
            "guardado.",
        ),
        ("/_account/keys", &add_key, "guardado."),
        (
            "/_account/security",
            &[("security_action", "enable_totp"), ("reauth", PASSWORD)],
            "guardado.",
        ),
        ("/_users", &add_user, "guardado en el bucket."),
        ("/team/proj", &[("description", "d")], "guardado en el bucket."),
    ] {
        let page = session.post(&app, path, fields).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        assert!(page.body.contains(notice), "{path}: {}", page.body);
        for english in [">saved.", "saved to the bucket."] {
            assert!(!page.body.contains(english), "{path}: {}", page.body);
        }
    }
}

#[tokio::test]
async fn a_backup_number_that_is_not_one_is_named_in_the_readers_language() {
    let (_dir, app, session) = spanish_admin().await;
    for (field, name) in [
        ("keep", "snapshots a conservar"),
        ("audit_keep_months", "meses de auditoría"),
        ("delete_grace_days", "días de gracia al borrar"),
        ("concurrency", "concurrencia"),
    ] {
        let page = session.post(&app, "/_settings/backup", &[(field, "many")]).await;
        assert_eq!(page.status, StatusCode::OK, "{field}: {}", page.body);
        let error = format!("{name}: no es un número");
        assert!(page.body.contains(&error), "{field}: {}", page.body);
    }
}
