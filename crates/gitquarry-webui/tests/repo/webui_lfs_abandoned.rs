//! A Git LFS upload whose client leaves once the object is stored: it is still
//! counted in the repo's size, which its owner's quota sums.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::leaving_client::HeldWrite;
use gitquarry_test_support::{PASSWORD, ctx, user};
use std::sync::Arc;

/// The oid of `hello`.
const OID: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

#[tokio::test]
async fn an_lfs_object_is_counted_after_its_client_left() {
    let dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    let held = HeldWrite::over(Arc::clone(&base.backend));
    let ctx = Arc::new(AppContext {
        backend: held.clone(),
        ..base
    });
    user(&ctx, "alice", false).await;
    let proj = repo::create(&ctx, "team/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let _ = repo::set_permission(&ctx, &proj.uid, "alice", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));

    held.leave_request(&ctx, app, "/config.json", |client, base| {
        client
            .put(format!("{base}/team/proj/info/lfs/objects/{OID}"))
            .basic_auth("alice", Some(PASSWORD))
            .body("hello")
    })
    .await;

    assert!(proj.remote.lfs_object_exists(OID).await.unwrap());
    let (config, _) = proj.remote.get_repo_config().await.unwrap();
    assert_eq!(config.lfs_bytes, 5);
}
