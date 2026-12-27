//! Data migrations run by `gitquarry migrate` next to a live server: a write
//! that lands in the middle of a pass must neither be undone by it nor leave
//! anyone with access they no longer have.

use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group::drop_member;
use gitquarry_core::auth::entities::{Group, GroupIndexes, Permission, Team, User, UserIndexes};
use gitquarry_core::migrations::{self, READER_FLOOR, Step};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use std::collections::BTreeSet;
use std::sync::Arc;

const BOB: &str = ".conf/users/bob.json";
const ACME: &str = ".conf/groups/acme.json";

/// `acme` as an older release stored it, with bob and eve maintainers of `web`
/// only through a team scoped to that repo. Returns `web`.
async fn legacy_group(bucket: &dyn Backend) -> Uid {
    let cipher = cipher();
    let mut members = BTreeSet::new();
    for username in ["bob", "eve"] {
        let user = User {
            uid: Uid::new(),
            username: username.to_string(),
            ..Default::default()
        };
        let stored = access::put_user(bucket, &cipher, &user, None).await.unwrap();
        assert_eq!(stored, Cas::Ok);
        user.claim_uid(bucket, &cipher).await.unwrap();
        members.insert(user.uid);
    }
    let web = Uid::new();
    let group = Group {
        uid: Uid::new(),
        name: "acme".to_string(),
        legacy_teams: vec![Team {
            name: "frontend".to_string(),
            members,
            permission: Permission::Maintainer,
            repos: Some(BTreeSet::from([web.clone()])),
        }],
        ..Default::default()
    };
    let stored = access::put_group(bucket, &cipher, &group, None).await.unwrap();
    assert_eq!(stored, Cas::Ok);
    group.claim_uid(bucket, &cipher).await.unwrap();
    web
}

async fn remove_bob_from_acme(bucket: Arc<dyn Backend>) {
    let cipher = cipher();
    let bob = user(bucket.as_ref(), "bob").await;
    let (group, etag) = access::get_group(bucket.as_ref(), &cipher, "acme").await.unwrap();
    let mut group = group.unwrap();
    drop_member(&mut group, &bob.uid);
    let stored = access::put_group(bucket.as_ref(), &cipher, &group, etag.as_deref()).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

async fn user(bucket: &dyn Backend, name: &str) -> User {
    access::get_user(bucket, &cipher(), name).await.unwrap().0.unwrap()
}

/// Migrates with `write` landing right before the pass first writes `key`, then
/// once more as the next startup would, for whatever the first pass left.
async fn migrate_beside(bucket: &Arc<dyn Backend>, key: &str, write: impl Future<Output = ()> + Send + 'static) {
    let live = Arc::new(Interrupted::new(Arc::clone(bucket), Before::Put, key, write));
    let raced: Arc<dyn Backend> = live.clone();
    migrations::run_pending(&raced, &cipher(), Step::Rolling).await.unwrap();
    assert!(live.happened().await, "the pass never wrote {key}");
    migrations::run_pending(bucket, &cipher(), Step::Rolling).await.unwrap();
    let stored = migrations::stored_version(bucket.as_ref(), &cipher()).await.unwrap();
    assert_eq!(stored.version, migrations::PREVIOUS_RELEASE_REVISION);
}

#[tokio::test]
async fn a_member_removed_while_their_team_is_migrated_gets_no_grant() {
    for key in [BOB, ACME] {
        let dir = tempfile::tempdir().unwrap();
        let bucket = backend(dir.path());
        let web = legacy_group(bucket.as_ref()).await;

        migrate_beside(&bucket, key, remove_bob_from_acme(Arc::clone(&bucket))).await;

        let bob = user(bucket.as_ref(), "bob").await;
        assert_eq!(
            bob.repos.get(&web),
            None,
            "a removed member has access, removed before {key}"
        );
        let eve = user(bucket.as_ref(), "eve").await;
        assert_eq!(eve.repos.get(&web), Some(&Permission::Maintainer), "{key}");
        let indexed = access::list_repo_permission_uids(bucket.as_ref(), &web).await.unwrap();
        assert_eq!(indexed, [eve.uid], "{key}");
    }
}

/// The server raises the floor in the same object as the migration's stamp.
#[tokio::test]
async fn a_floor_raised_while_a_migration_is_stamped_keeps_both() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    legacy_group(bucket.as_ref()).await;
    let server = Arc::clone(&bucket);

    migrate_beside(&bucket, ".conf/data-version.json", async move {
        migrations::raise_reader_floor(server.as_ref(), &cipher(), READER_FLOOR)
            .await
            .unwrap();
    })
    .await;

    let stored = migrations::stored_version(bucket.as_ref(), &cipher()).await.unwrap();
    assert_eq!(stored.min_reader, READER_FLOOR);
}
