//! A mirror's forge token leaves no sealed copy in the bucket once the
//! mirror is deleted or its token replaced (#336): s3db archives a deleted
//! record under the collection's `.history/`, outside the mirror's own
//! prefix.

use gitquarry_core::app::AppContext;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, REPOS_PREFIX, list_all_keys};
use gitquarry_mirror_external::access::{self, ExternalMirror};
use gitquarry_mirror_external::domain::{self, DeleteConfirmation};
use gitquarry_mirror_external::publish::{self, MirrorToken, PublishMirror};
use gitquarry_test_support::ctx;
use gitquarry_test_support::undeletable::refusing_deletes;

const OLD_TOKEN: &str = "ghp_old-token-336-must-vanish";
const NEW_TOKEN: &str = "ghp_new-token-336";
const SHA: &str = "1111111111111111111111111111111111111111";

/// Every key under the repo's `collection` prefix whose object opens to
/// plaintext containing `token`.
async fn keys_holding(ctx: &AppContext, uid: &Uid, collection: &str, token: &str) -> Vec<String> {
    let backend = ctx.backend();
    let mut found = Vec::new();
    for key in list_all_keys(backend.as_ref(), &format!("{REPOS_PREFIX}/{uid}/{collection}/"))
        .await
        .unwrap()
    {
        let (sealed, _etag) = backend.get(&key).await.unwrap();
        let plain = ctx.cipher.open(&key, &sealed).unwrap();
        if plain.windows(token.len()).any(|window| window == token.as_bytes()) {
            found.push(key);
        }
    }
    found
}

async fn external(ctx: &AppContext, uid: &Uid) -> ExternalMirror {
    domain::create(
        ctx,
        uid,
        ExternalMirror {
            remote_url: "https://github.com/acme/demo.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(OLD_TOKEN.to_string()),
            label: "backup".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn publish_mirror(ctx: &AppContext, uid: &Uid) -> PublishMirror {
    publish::create(
        ctx,
        uid,
        PublishMirror {
            label: "public".to_string(),
            remote_url: "https://github.com/acme/public.git".to_string(),
            token: MirrorToken::new(OLD_TOKEN.to_string()),
            inbound_token: MirrorToken::new(format!("{OLD_TOKEN}-inbound")),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn deleting_an_external_mirror_leaves_no_copy_of_its_token() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = ctx.create_repo("alice/mirrored").await.unwrap().unwrap().uid;
    let mirror = external(&ctx, &uid).await;
    assert_eq!(keys_holding(&ctx, &uid, "mirrors", OLD_TOKEN).await.len(), 1);

    domain::delete(&ctx, &uid, &mirror.id, DeleteConfirmation::Unconfirmed)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        keys_holding(&ctx, &uid, "mirrors", OLD_TOKEN).await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn deleting_a_mirror_purges_the_copy_an_earlier_deletion_left() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = ctx.create_repo("alice/mirrored").await.unwrap().unwrap().uid;
    let old = external(&ctx, &uid).await;
    // Deleted the way a server without the purge did, keeping the archive.
    access::delete_external_mirror(ctx.backend().as_ref(), &ctx.cipher, &uid, &old.id)
        .await
        .unwrap();
    assert!(!keys_holding(&ctx, &uid, "mirrors", OLD_TOKEN).await.is_empty());
    let kept = domain::create(
        &ctx,
        &uid,
        ExternalMirror {
            remote_url: "https://github.com/acme/other.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(NEW_TOKEN.to_string()),
            label: "kept".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let other = external(&ctx, &uid).await;

    domain::delete(&ctx, &uid, &other.id, DeleteConfirmation::Unconfirmed)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        keys_holding(&ctx, &uid, "mirrors", OLD_TOKEN).await,
        Vec::<String>::new()
    );
    let (stored, _etag) = domain::get(&ctx, &uid, &kept.id).await.unwrap().unwrap();
    assert_eq!(stored.token.expose(), NEW_TOKEN, "a live mirror is left alone");
}

#[tokio::test]
async fn replacing_an_external_mirrors_token_leaves_no_copy_of_the_old_one() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = ctx.create_repo("alice/mirrored").await.unwrap().unwrap().uid;
    let mirror = external(&ctx, &uid).await;
    // The sync rewrites the record too, before and after the edit.
    access::update_last_synced(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &uid,
        &mirror.id,
        "refs/heads/main",
        SHA,
    )
    .await
    .unwrap();
    let (mut stored, etag) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
    stored.token = gitquarry_mirror_external::publish::MirrorToken::new(NEW_TOKEN.to_string());

    assert!(matches!(
        domain::update(&ctx, &uid, &stored, &etag).await.unwrap(),
        Cas::Ok
    ));
    access::update_last_synced(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &uid,
        &mirror.id,
        "refs/heads/dev",
        SHA,
    )
    .await
    .unwrap();

    assert_eq!(
        keys_holding(&ctx, &uid, "mirrors", OLD_TOKEN).await,
        Vec::<String>::new()
    );
    assert_eq!(keys_holding(&ctx, &uid, "mirrors", NEW_TOKEN).await.len(), 1);
}

#[tokio::test]
async fn deleting_a_publish_mirror_leaves_no_copy_of_its_tokens() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = ctx.create_repo("alice/private").await.unwrap().unwrap().uid;
    let mirror = publish_mirror(&ctx, &uid).await;
    assert_eq!(keys_holding(&ctx, &uid, "publish-mirrors", OLD_TOKEN).await.len(), 1);

    publish::delete(&ctx, &uid, &mirror.id).await.unwrap();

    assert_eq!(
        keys_holding(&ctx, &uid, "publish-mirrors", OLD_TOKEN).await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn replacing_a_publish_mirrors_tokens_leaves_no_copy_of_the_old_ones() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = ctx.create_repo("alice/private").await.unwrap().unwrap().uid;
    let mirror = publish_mirror(&ctx, &uid).await;
    let (mut stored, etag) = publish::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
    stored.token = MirrorToken::new(NEW_TOKEN.to_string());
    stored.inbound_token = MirrorToken::new(format!("{NEW_TOKEN}-inbound"));

    assert!(matches!(
        publish::update(&ctx, &uid, &stored, &etag).await.unwrap(),
        Cas::Ok
    ));

    assert_eq!(
        keys_holding(&ctx, &uid, "publish-mirrors", OLD_TOKEN).await,
        Vec::<String>::new()
    );
}

/// The purge is of every deleted mirror's copies, so what stays may be of one
/// deleted before.
#[tokio::test]
async fn a_copy_left_in_the_bucket_is_not_said_to_be_of_the_mirror_just_deleted() {
    let root = tempfile::tempdir().unwrap();
    let plain = ctx(root.path());
    let uid = plain.create_repo("alice/mirrored").await.unwrap().unwrap().uid;
    let (old, old_publish) = (external(&plain, &uid).await, publish_mirror(&plain, &uid).await);
    access::delete_external_mirror(plain.backend().as_ref(), &plain.cipher, &uid, &old.id)
        .await
        .unwrap();
    s3db::Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/publish-mirrors"))
        .without_history()
        .delete(plain.backend().as_ref(), &plain.cipher, &old_publish.id)
        .await
        .unwrap();
    let (mirror, publish) = (external(&plain, &uid).await, publish_mirror(&plain, &uid).await);

    let ctx = refusing_deletes(plain, &format!("{REPOS_PREFIX}/{uid}/mirrors/.history/{}/", old.id));
    let external = domain::delete(&ctx, &uid, &mirror.id, DeleteConfirmation::Unconfirmed).await;
    let ctx = refusing_deletes(
        ctx,
        &format!("{REPOS_PREFIX}/{uid}/publish-mirrors/.history/{}/", old_publish.id),
    );
    let published = publish::delete(&ctx, &uid, &publish.id).await;

    let external = external.unwrap_err();
    assert!(external.is::<domain::DeletedIncompletely>(), "{external:#}");
    let published = published.unwrap_err();
    assert!(published.is::<publish::DeletedIncompletely>(), "{published:#}");
    for error in [external, published] {
        for said in error
            .chain()
            .map(ToString::to_string)
            .filter(|said| said.contains("deleted"))
        {
            assert!(
                said.contains("deleted before") || said.contains("deleted entr"),
                "{said}"
            );
        }
    }
}

/// The page would offer to delete again a mirror that has nothing left but the
/// time its copy was archived at, which holds no token (#1274).
#[tokio::test]
async fn a_time_without_its_copy_is_no_unfinished_deletion() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = ctx.create_repo("alice/mirrored").await.unwrap().unwrap().uid;
    let (old, old_publish) = (external(&ctx, &uid).await, publish_mirror(&ctx, &uid).await);
    let mut times = Vec::new();
    for (collection, id) in [("mirrors", &old.id), ("publish-mirrors", &old_publish.id)] {
        let prefix = format!("{REPOS_PREFIX}/{uid}/{collection}");
        s3db::Collection::new_owned(prefix.clone())
            .without_history()
            .delete(ctx.backend().as_ref(), &ctx.cipher, id)
            .await
            .unwrap();
        for key in list_all_keys(ctx.backend().as_ref(), &format!("{prefix}/.history/"))
            .await
            .unwrap()
        {
            if key.ends_with(".meta.json") {
                times.push(key);
            } else {
                assert_eq!(ctx.backend().delete(&key).await.unwrap().confirmed, 1);
            }
        }
    }
    assert_eq!(times.len(), 2);

    assert!(domain::unfinished_deletions(&ctx, &uid).await.unwrap().is_empty());
    assert!(publish::unforgotten_copies(&ctx, &uid).await.unwrap().is_empty());

    let (mirror, publish) = (external(&ctx, &uid).await, publish_mirror(&ctx, &uid).await);
    domain::delete(&ctx, &uid, &mirror.id, DeleteConfirmation::Unconfirmed)
        .await
        .unwrap();
    publish::delete(&ctx, &uid, &publish.id).await.unwrap();
    for time in times {
        assert!(list_all_keys(ctx.backend().as_ref(), &time).await.unwrap().is_empty());
    }
}
