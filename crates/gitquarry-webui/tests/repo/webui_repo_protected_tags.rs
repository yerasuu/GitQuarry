//! Creating a tag from the refs tab under a protected name that is free.

use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::settings;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, Work, ctx, user};
use std::sync::Arc;

#[tokio::test]
async fn only_an_owner_creates_a_protected_tag_from_the_web() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    for name in ["alice", "bob"] {
        user(&ctx, name, false).await;
    }
    let owner = repo::resolve_owner_ref(&ctx, "alice").await.unwrap();
    let proj = repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let _ = repo::set_permission(&ctx, &proj.uid, "bob", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "hi\n")], "init").await;
    work.push(&proj, "refs/heads/main").await;
    let (mut config, etag) = proj.remote.get_repo_config().await.unwrap();
    config.protected_tags.insert("lts".to_string());
    let _ = settings::put_repo_config(
        ctx.backend().as_ref(),
        proj.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let tags = async || {
        let refs = proj.remote.get_latest_manifest().await.unwrap().0.refs;
        refs.into_keys()
            .filter(|name| name.starts_with("refs/tags/"))
            .collect::<Vec<_>>()
    };
    let create = "/_tags/create/alice/proj";

    let bob = Session::login(&app, "bob").await;
    let page = bob.post(&app, create, &[("tag", "lts"), ("source", "main")]).await;
    assert!(page.body.contains("only an owner can create it"), "{}", page.body);
    bob.post(&app, create, &[("tag", "free"), ("source", "main")]).await;
    assert_eq!(tags().await, ["refs/tags/free"]);

    let alice = Session::login(&app, "alice").await;
    alice.post(&app, create, &[("tag", "lts"), ("source", "main")]).await;
    assert_eq!(tags().await, ["refs/tags/free", "refs/tags/lts"]);
}
