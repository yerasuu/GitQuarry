//! Repos of an owner named like the key of an entry, on a store that hides nested keys
//! as MinIO does, where `s3db` refuses to write below such a key.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::settings::list_owned_repo_uids;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::fake_s3::FakeS3;

/// Every index of a repo is written best-effort, so a refused key would only show as a
/// repo missing from what reads that index.
#[tokio::test]
async fn repos_of_owners_named_in_json_are_indexed_on_minio() {
    let bucket = FakeS3::start().await;
    bucket.hide_nested_keys();
    let dir = tempfile::tempdir().unwrap();
    let ctx: AppContext = bucket.serve(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "bob.json", false).await;
    let made = group::create(&ctx, "acme.json", None, Uid::new(), None, Locale::En).await;
    let _ = made.unwrap().unwrap();

    for namespace in ["bob.json", "acme.json"] {
        let name = format!("{namespace}/proj.json");
        let owner = repo::resolve_owner_ref(&ctx, namespace).await.unwrap();
        repo::create(&ctx, &name, None, owner.clone(), None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        let resolved = ctx.resolve_repo(&name).await.unwrap().expect("found by name");
        let owned = list_owned_repo_uids(ctx.backend().as_ref(), owner.as_ref().expect("an owner"))
            .await
            .unwrap();
        assert_eq!(owned, std::slice::from_ref(&resolved.uid), "{name}");
        let granted = repo::set_permission(&ctx, &resolved.uid, "bob.json", Some(Permission::Developer), Locale::En);
        let _ = granted.await.unwrap();
    }
}
