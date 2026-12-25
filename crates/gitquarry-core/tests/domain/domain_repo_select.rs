//! `domain::repo_select::select`: the read-only inventory a bulk repo
//! operation is planned from.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo::{self, ConfPatch};
use gitquarry_core::domain::repo_select::{Selector, select};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;

async fn create(ctx: &AppContext, name: &str, visibility: Visibility) -> ResolvedRepo {
    repo::create(ctx, name, None, None, None, visibility)
        .await
        .unwrap()
        .unwrap()
}

async fn names(ctx: &AppContext, selector: &Selector) -> Vec<String> {
    let mut names: Vec<String> = select(ctx, selector)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.full_name)
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn rows_come_back_ordered_by_uid_with_their_config_etag() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    for name in ["a/one", "b/two", "c/three"] {
        create(&ctx, name, Visibility::Public).await;
    }

    let rows = select(&ctx, &Selector::default()).await.unwrap();

    assert_eq!(rows.len(), 3);
    assert!(rows.windows(2).all(|w| w[0].uid < w[1].uid));
    let resolved = ctx.resolve_repo("b/two").await.unwrap().unwrap();
    let (_config, etag) = resolved.remote.get_repo_config().await.unwrap();
    let row = rows.iter().find(|r| r.uid == resolved.uid).unwrap();
    assert_eq!(Some(row.config_etag.clone()), etag);
}

#[tokio::test]
async fn namespace_glob_and_visibility_filters_combine() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create(&ctx, "team/api", Visibility::Public).await;
    create(&ctx, "team/web", Visibility::Private).await;
    create(&ctx, "team/api-docs", Visibility::Public).await;
    create(&ctx, "teamwork/api", Visibility::Public).await;

    let in_team = Selector {
        namespace: Some("team".into()),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &in_team).await, ["team/api", "team/api-docs", "team/web"]);

    let glob = Selector {
        name_glob: Some("team/api*".into()),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &glob).await, ["team/api", "team/api-docs"]);

    let one_char = Selector {
        name_glob: Some("team/??b".into()),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &one_char).await, ["team/web"]);

    let both = Selector {
        visibility: Some(Visibility::Public),
        ..in_team
    };
    assert_eq!(names(&ctx, &both).await, ["team/api", "team/api-docs"]);
}

#[tokio::test]
async fn deleted_archived_and_owner_filters() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let live = create(&ctx, "t/live", Visibility::Public).await;
    let gone = create(&ctx, "t/gone", Visibility::Public).await;
    repo::delete(&ctx, &gone, "t/gone").await.unwrap();
    let owner = OwnerRef::User(Uid::from("owner-1".to_string()));
    let patch = ConfPatch {
        description: None,
        owner: Some(owner.clone()),
        visibility: Visibility::Public,
        archived: true,
        is_template: false,
    };
    let _ = repo::set_conf(&ctx, &live, patch).await.unwrap();

    let only_deleted = Selector {
        deleted: Some(true),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &only_deleted).await, ["t/gone"]);
    let only_live = Selector {
        deleted: Some(false),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &only_live).await, ["t/live"]);
    let archived = Selector {
        archived: Some(true),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &archived).await, ["t/live"]);
    let owned = Selector {
        owner: Some(owner),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &owned).await, ["t/live"]);
}

#[tokio::test]
async fn min_bytes_inactivity_and_uid_filters() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let big = create(&ctx, "t/big", Visibility::Public).await;
    let small = create(&ctx, "t/small", Visibility::Public).await;
    settings::bump_pack_bytes(ctx.backend().as_ref(), &ctx.cipher, &big.uid, 700).await;
    settings::bump_lfs_bytes(ctx.backend().as_ref(), &ctx.cipher, &big.uid, 400).await;
    settings::bump_pack_bytes(ctx.backend().as_ref(), &ctx.cipher, &small.uid, 10).await;

    let heavy = Selector {
        min_bytes: Some(1000),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &heavy).await, ["t/big"]);

    let far_future = Selector {
        inactive_since: Some(u64::MAX),
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &far_future).await, ["t/big", "t/small"]);
    let long_ago = Selector {
        inactive_since: Some(1),
        ..Selector::default()
    };
    assert!(names(&ctx, &long_ago).await.is_empty());

    let by_uid = Selector {
        uids: vec![small.uid.clone(), Uid::from("no-such-repo".to_string())],
        ..Selector::default()
    };
    assert_eq!(names(&ctx, &by_uid).await, ["t/small"]);
}
