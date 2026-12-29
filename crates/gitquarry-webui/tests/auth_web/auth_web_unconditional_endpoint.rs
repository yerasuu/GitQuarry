//! Deletes on a bucket without conditional ones, as MinIO and R2 are: each page takes
//! effect, and the name is free again.

use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::{PASSWORD, Session, ctx, user};
use std::collections::BTreeMap;
use std::sync::Arc;

#[tokio::test]
async fn a_token_a_group_and_a_user_are_deleted() {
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
    assert!(!page.status.is_server_error(), "{}", page.body);
    assert!(
        access::get_pat(backend, cipher, token.uid.as_str())
            .await
            .unwrap()
            .is_none()
    );

    let deleted = [("group_action", "delete_group"), ("name", "acme"), ("reauth", PASSWORD)];
    let page = carol.post(&app, "/_groups", &deleted).await;
    assert!(!page.status.is_server_error(), "{}", page.body);
    assert!(access::get_group(backend, cipher, "acme").await.unwrap().0.is_none());

    let deleted = [
        ("user_action", "delete_user"),
        ("username", "alice"),
        ("reauth", PASSWORD),
    ];
    let page = carol.post(&app, "/_users", &deleted).await;
    assert!(!page.status.is_server_error(), "{}", page.body);
    assert!(access::get_user(backend, cipher, "alice").await.unwrap().0.is_none());

    let again = group::create(&ctx, "acme", None, carol_uid, None, Locale::En).await;
    assert_eq!(again.unwrap(), Some(Cas::Ok));
    user(&ctx, "alice", false).await;
}
