//! A file sent through a web form, slow to arrive, with what lets it through
//! taken away by another process meanwhile: it is judged by what is stored once
//! all of it is in.

use super::webui_api_late_body::{World, late, world};
use axum::http::{Request, StatusCode, header};
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::{release, repo};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, avatar_owners, send, user};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Loss {
    Nothing,
    /// Every session of the account closed, by a new password.
    Session,
    Account,
    /// The account deleted, and another one made under its name with the same
    /// password and grant.
    Successor,
    Grant,
}

pub(super) async fn new_carol(w: &World) {
    user(&w.elsewhere, "carol", false).await;
    set_grant(w, Some(Permission::Developer)).await;
}

async fn set_grant(w: &World, permission: Option<Permission>) {
    let _ = repo::set_permission(&w.elsewhere, &w.proj.uid, "carol", permission, Locale::En)
        .await
        .unwrap();
}

pub(super) async fn lose(w: &World, loss: Loss) {
    match loss {
        Loss::Nothing => {}
        Loss::Session => {
            let _ = accounts::set_password(&w.elsewhere, "carol", Some("another long password"), Locale::En)
                .await
                .unwrap();
        }
        Loss::Account => accounts::delete(&w.elsewhere, "carol").await.unwrap(),
        Loss::Successor => {
            accounts::delete(&w.elsewhere, "carol").await.unwrap();
            new_carol(w).await;
        }
        Loss::Grant => set_grant(w, None).await,
    }
}

/// `text` and then `content` as the file `field`, submitted by `session`, which
/// `first` runs before the first byte of.
async fn upload(
    w: &World,
    session: &Session,
    path: &str,
    text: &[(&str, &str)],
    (field, content): (&str, &str),
    first: impl Future<Output = ()> + Send + 'static,
) -> Page {
    let csrf = [("csrf", session.csrf.as_str())];
    let mut body = String::new();
    for (name, value) in csrf.iter().chain(text) {
        body += &format!("--gq\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
    }
    body += &format!(
        "--gq\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"tool.bin\"\r\n\r\n{content}\r\n--gq--\r\n"
    );
    let request = Request::post(path)
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=gq")
        .body(late(body, first))
        .unwrap();
    send(&w.app, request).await
}

async fn upload_as_carol(w: &Arc<World>, path: &str, text: &[(&str, &str)], file: (&str, &str), loss: Loss) -> Page {
    new_carol(w).await;
    let session = Session::login(&w.app, "carol").await;
    let world = Arc::clone(w);
    upload(w, &session, path, text, file, async move { lose(&world, loss).await }).await
}

fn assert_judged(page: &Page, loss: Loss, landed: bool) {
    assert_eq!(
        landed,
        loss == Loss::Nothing,
        "{loss:?}: {}: {}",
        page.status,
        page.body
    );
    match loss {
        Loss::Grant => assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body),
        Loss::Nothing => assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body),
        _ => assert!(page.location().starts_with("/_login?"), "{loss:?}: {}", page.location()),
    }
}

const ASSET_UPLOAD: &str = "/_releases/asset_upload/alice/proj";

async fn has_asset(w: &World) -> bool {
    let stored = release::get(&w.proj, "v1", true, Locale::En).await.unwrap();
    !stored.assets.is_empty()
}

#[tokio::test]
async fn a_release_asset_is_judged_when_all_of_it_is_in() {
    for loss in [
        Loss::Nothing,
        Loss::Session,
        Loss::Account,
        Loss::Successor,
        Loss::Grant,
    ] {
        let w = Arc::new(world().await);

        let page = upload_as_carol(&w, ASSET_UPLOAD, &[("tag", "v1")], ("file", "bytes"), loss).await;

        assert_judged(&page, loss, has_asset(&w).await);
    }
}

#[tokio::test]
async fn an_avatar_is_judged_when_all_of_it_is_in() {
    for loss in [Loss::Nothing, Loss::Session, Loss::Account, Loss::Successor] {
        let w = Arc::new(world().await);

        let page = upload_as_carol(&w, "/_account/profile", &[], ("avatar", "RIFF0000WEBP"), loss).await;

        let images = avatar_owners(w.elsewhere.backend().as_ref()).await;
        assert_judged(&page, loss, !images.is_empty());
    }
}
