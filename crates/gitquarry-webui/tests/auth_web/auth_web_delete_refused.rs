//! Deletes on a bucket without conditional ones, as MinIO and R2 are until an
//! operator sets `allow_unconditional_delete`: each page says so, and what it
//! was asked to delete is still there.

use axum::http::StatusCode;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::{Session, ctx, user};
use std::collections::BTreeMap;
use std::sync::Arc;

const KEY: &str = "allow_unconditional_delete";

#[tokio::test]
async fn a_refused_delete_names_the_key_that_allows_it() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = FakeS3::start().await;
    let ctx = Arc::new(bucket.serve(ctx(dir.path())));
    user(&ctx, "carol", true).await;
    user(&ctx, "alice", false).await;
    let backend = ctx.backend();
    let (backend, cipher) = (backend.as_ref(), &ctx.cipher);
    let carol_uid = access::get_user(backend, cipher, "carol").await.unwrap().0.unwrap().uid;
    let _ = group::create(&ctx, "acme", None, carol_uid.clone(), None, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let scopes = BTreeMap::from([(Uid::new(), Permission::Developer)]);
    let (token, _secret) = pat::create(&ctx, &carol_uid, "laptop", scopes, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;

    let revoked = [("pat_action", "revoke"), ("uid", token.uid.as_str())];
    let page = carol.post(&app, "/_account/pat", &revoked).await;
    assert!(page.body.contains(KEY), "{}", page.body);
    assert!(
        access::get_pat(backend, cipher, token.uid.as_str())
            .await
            .unwrap()
            .is_some()
    );

    let deleted = [("group_action", "delete_group"), ("name", "acme")];
    let page = carol.post(&app, "/_groups", &deleted).await;
    assert!(page.body.contains(KEY), "{}", page.body);
    assert!(access::get_group(backend, cipher, "acme").await.unwrap().0.is_some());

    let deleted = [("user_action", "delete_user"), ("username", "alice")];
    let page = carol.post(&app, "/_users", &deleted).await;
    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(page.body.contains(KEY), "{}", page.body);
    assert!(access::get_user(backend, cipher, "alice").await.unwrap().0.is_some());
}
