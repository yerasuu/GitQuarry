//! `domain::webhook` over a real local bucket: CRUD, the per-repo limit,
//! what a save refuses, and that the secret never leaves the stored record
//! except once, and leaves no archived copy behind a rotation or a delete.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo;
use gitquarry_core::domain::webhook::{self, NewWebhook, SecretChoice, WebhookChanges, WebhookError};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::list_all_keys;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::webhooks::{
    AddressClass, DestinationError, MAX_WEBHOOKS_PER_REPO, Resolver, SecretError, WebhookEvent, WebhookId,
};
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::path::Path;

const OWN_SECRET: &str = "own-secret-marker-366-0123456789";

/// Answers every name with the same addresses, so no test needs DNS.
struct Fixed(Vec<IpAddr>);

#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn lookup(&self, _host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(self.0.clone())
    }
}

fn public() -> Fixed {
    Fixed(vec!["93.184.216.34".parse().unwrap()])
}

fn events(list: &[WebhookEvent]) -> BTreeSet<WebhookEvent> {
    list.iter().copied().collect()
}

async fn repo(ctx: &AppContext) -> ResolvedRepo {
    repo::create(ctx, "alice/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap()
}

fn new_hook<'a>(url: &'a str, secret: SecretChoice<'a>) -> NewWebhook<'a> {
    NewWebhook {
        url,
        events: events(&[WebhookEvent::Push]),
        secret,
        created_by: "alice",
    }
}

async fn webhook_keys(ctx: &AppContext, uid: &Uid) -> Vec<String> {
    list_all_keys(ctx.backend().as_ref(), &format!("repos/{uid}/webhooks/"))
        .await
        .unwrap()
}

async fn history_keys(ctx: &AppContext, uid: &Uid) -> Vec<String> {
    list_all_keys(ctx.backend().as_ref(), &format!("repos/{uid}/webhooks/.history/"))
        .await
        .unwrap()
}

/// Every file of the local bucket, read raw: the sealed objects as they sit
/// on disk.
fn bucket_holds(root: &Path, needle: &str) -> bool {
    fn walk(dir: &Path, needle: &[u8]) -> bool {
        std::fs::read_dir(dir).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, needle)
            } else {
                std::fs::read(&path)
                    .unwrap()
                    .windows(needle.len())
                    .any(|window| window == needle)
            }
        })
    }
    walk(&root.join("bucket"), needle.as_bytes())
}

#[tokio::test]
async fn create_list_get_update_delete_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = repo(&ctx).await;

    let issued = webhook::create(
        &ctx,
        &repo.uid,
        new_hook("https://hooks.example.com/in?token=abc", SecretChoice::Generate),
        &public(),
    )
    .await
    .unwrap();
    let secret = issued.generated_secret.as_ref().unwrap().expose().to_string();
    assert_eq!(secret.len(), 64);
    assert!(secret.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(!format!("{issued:?}").contains(&secret), "{issued:?}");
    let hook = issued.webhook;
    assert!(hook.active);
    assert_eq!(hook.consecutive_failures, 0);
    assert_eq!(hook.disabled_reason, None);
    assert_eq!(hook.created_by, "alice");

    let listed = webhook::list(&ctx, &repo.uid).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, hook.id);
    let got = webhook::get(&ctx, &repo.uid, &hook.id).await.unwrap();
    assert_eq!(got.url, "https://hooks.example.com/in?token=abc");
    for shown in [
        format!("{listed:?}"),
        format!("{got:?}"),
        serde_json::to_string(&got).unwrap(),
    ] {
        assert!(!shown.contains(&secret), "{shown}");
    }
    assert!(
        !bucket_holds(dir.path(), &secret),
        "the secret sits unsealed in the bucket"
    );

    let updated = webhook::update(
        &ctx,
        &repo.uid,
        &hook.id,
        WebhookChanges {
            url: "https://other.example.com/hook",
            events: events(&[WebhookEvent::Issue, WebhookEvent::MergeRequest]),
            active: false,
        },
        &public(),
    )
    .await
    .unwrap();
    assert_eq!(updated.url, "https://other.example.com/hook");
    assert_eq!(
        updated.events,
        events(&[WebhookEvent::Issue, WebhookEvent::MergeRequest])
    );
    assert!(!updated.active);
    assert_eq!(webhook::get(&ctx, &repo.uid, &hook.id).await.unwrap().url, updated.url);

    let deleted = webhook::delete(&ctx, &repo.uid, &hook.id).await.unwrap();
    assert_eq!(deleted.id, hook.id);
    assert!(webhook::list(&ctx, &repo.uid).await.unwrap().is_empty());
    assert!(matches!(
        webhook::get(&ctx, &repo.uid, &hook.id).await,
        Err(WebhookError::NotFound)
    ));
    assert!(matches!(
        webhook::delete(&ctx, &repo.uid, &hook.id).await,
        Err(WebhookError::NotFound)
    ));
}

#[tokio::test]
async fn an_own_secret_is_stored_sealed_and_never_handed_back() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = repo(&ctx).await;

    let issued = webhook::create(
        &ctx,
        &repo.uid,
        new_hook("https://hooks.example.com/in", SecretChoice::Own(OWN_SECRET)),
        &public(),
    )
    .await
    .unwrap();
    assert!(issued.generated_secret.is_none());
    let listed = webhook::list(&ctx, &repo.uid).await.unwrap();
    assert!(!format!("{listed:?}").contains(OWN_SECRET));
    assert!(!bucket_holds(dir.path(), OWN_SECRET));
}

#[tokio::test]
async fn the_twenty_first_webhook_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = repo(&ctx).await;
    for i in 0..MAX_WEBHOOKS_PER_REPO {
        let url = format!("https://hooks.example.com/{i}");
        webhook::create(&ctx, &repo.uid, new_hook(&url, SecretChoice::Generate), &public())
            .await
            .unwrap();
    }
    let refused = webhook::create(
        &ctx,
        &repo.uid,
        new_hook("https://hooks.example.com/one-too-many", SecretChoice::Generate),
        &public(),
    )
    .await;
    assert!(matches!(refused, Err(WebhookError::TooMany)), "{refused:?}");
    assert_eq!(
        webhook::list(&ctx, &repo.uid).await.unwrap().len(),
        MAX_WEBHOOKS_PER_REPO
    );
}

async fn try_create(
    ctx: &AppContext,
    uid: &Uid,
    url: &str,
    secret: SecretChoice<'_>,
    resolver: &Fixed,
) -> Result<webhook::Issued, WebhookError> {
    webhook::create(ctx, uid, new_hook(url, secret), resolver).await
}

#[tokio::test]
async fn invalid_webhooks_are_refused_and_nothing_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = repo(&ctx).await;
    let uid = &repo.uid;
    let public = public();
    let private = Fixed(vec!["10.1.2.3".parse().unwrap()]);
    let metadata = Fixed(vec!["169.254.169.254".parse().unwrap()]);
    let generate = || SecretChoice::Generate;

    for (url, expected) in [
        ("ftp://hooks.example.com/", "UnsupportedScheme"),
        ("http://hooks.example.com/", "HttpNotAllowed"),
        ("https://user:pw@hooks.example.com/", "Credentials"),
        ("https://hooks.example.com/#frag", "Fragment"),
    ] {
        let refused = try_create(&ctx, uid, url, generate(), &public).await;
        assert!(
            matches!(&refused, Err(WebhookError::Destination(e)) if format!("{e:?}") == expected),
            "{url}: {refused:?}"
        );
    }
    for (url, resolver, class) in [
        ("https://internal.example.com/", &private, AddressClass::Private),
        ("https://meta.example.com/", &metadata, AddressClass::Metadata),
        ("https://127.0.0.1/", &public, AddressClass::Loopback),
    ] {
        let refused = try_create(&ctx, uid, url, generate(), resolver).await;
        assert!(
            matches!(&refused, Err(WebhookError::Destination(DestinationError::Forbidden { class: c, .. })) if *c == class),
            "{url}: {refused:?}"
        );
    }
    let long = "x".repeat(129);
    for (secret, expected) in [
        ("too-short", SecretError::Length),
        (long.as_str(), SecretError::Length),
        ("has a space in it, long enough", SecretError::Characters),
        ("ñandú-no-es-ascii-0123456", SecretError::Characters),
    ] {
        let refused = try_create(
            &ctx,
            uid,
            "https://hooks.example.com/",
            SecretChoice::Own(secret),
            &public,
        )
        .await;
        assert!(
            matches!(&refused, Err(WebhookError::Secret(e)) if *e == expected),
            "{secret}: {refused:?}"
        );
    }
    let no_events = webhook::create(
        &ctx,
        uid,
        NewWebhook {
            events: BTreeSet::new(),
            ..new_hook("https://hooks.example.com/", generate())
        },
        &public,
    )
    .await;
    assert!(matches!(no_events, Err(WebhookError::NoEvents)));
    assert!(webhook_keys(&ctx, uid).await.is_empty());

    let hook = try_create(&ctx, uid, "https://hooks.example.com/", generate(), &public)
        .await
        .unwrap()
        .webhook;
    let moved = webhook::update(
        &ctx,
        uid,
        &hook.id,
        WebhookChanges {
            url: "https://internal.example.com/",
            events: events(&[WebhookEvent::Push]),
            active: true,
        },
        &private,
    )
    .await;
    assert!(matches!(
        moved,
        Err(WebhookError::Destination(DestinationError::Forbidden { .. }))
    ));
    assert_eq!(
        webhook::get(&ctx, uid, &hook.id).await.unwrap().url,
        "https://hooks.example.com/"
    );
    let unknown: WebhookId = "0000000000000000".parse().unwrap();
    let missing = webhook::rotate_secret(&ctx, uid, &unknown, generate()).await;
    assert!(matches!(missing, Err(WebhookError::NotFound)));
}

#[test]
fn only_sixteen_lowercase_hex_digits_are_an_id() {
    assert!("0123456789abcdef".parse::<WebhookId>().is_ok());
    for bad in [
        "",
        "0123456789ABCDEF",
        "0123456789abcde",
        "../../../.conf/x",
        "0123456789abcdeg",
    ] {
        assert!(bad.parse::<WebhookId>().is_err(), "{bad}");
    }
}

#[tokio::test]
async fn rotation_replaces_the_secret_and_leaves_no_archived_copy() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = repo(&ctx).await;
    let issued = webhook::create(
        &ctx,
        &repo.uid,
        new_hook("https://hooks.example.com/a", SecretChoice::Generate),
        &public(),
    )
    .await
    .unwrap();
    let old = issued.generated_secret.unwrap().expose().to_string();
    let id = issued.webhook.id;

    // A copy archived by a delete made before deletes purged, the case
    // `fsck --archived-credentials` sweeps: the rotation sweeps it too.
    let collection = s3db::Collection::new_owned(format!("repos/{}/webhooks", repo.uid));
    let _ = collection
        .put(
            ctx.backend().as_ref(),
            &ctx.cipher,
            "ffffffffffffffff",
            &serde_json::json!({ "secret": OWN_SECRET }),
            None,
        )
        .await
        .unwrap();
    collection
        .delete(ctx.backend().as_ref(), &ctx.cipher, "ffffffffffffffff")
        .await
        .unwrap();
    assert!(!history_keys(&ctx, &repo.uid).await.is_empty());

    let rotated = webhook::rotate_secret(&ctx, &repo.uid, &id, SecretChoice::Generate)
        .await
        .unwrap();
    let new = rotated.generated_secret.unwrap().expose().to_string();
    assert_ne!(new, old);
    assert_eq!(rotated.webhook.id, id);
    assert!(history_keys(&ctx, &repo.uid).await.is_empty());

    let own = webhook::rotate_secret(&ctx, &repo.uid, &id, SecretChoice::Own(OWN_SECRET))
        .await
        .unwrap();
    assert!(own.generated_secret.is_none());
    assert!(history_keys(&ctx, &repo.uid).await.is_empty());
    for secret in [&old, &new] {
        assert!(!bucket_holds(dir.path(), secret));
    }
}

#[tokio::test]
async fn delete_leaves_no_archived_copy() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = repo(&ctx).await;
    let mut ids = Vec::new();
    for url in ["https://hooks.example.com/a", "https://hooks.example.com/b"] {
        let issued = webhook::create(&ctx, &repo.uid, new_hook(url, SecretChoice::Generate), &public())
            .await
            .unwrap();
        ids.push(issued.webhook.id);
    }

    webhook::delete(&ctx, &repo.uid, &ids[0]).await.unwrap();

    assert!(history_keys(&ctx, &repo.uid).await.is_empty());
    let left = webhook::list(&ctx, &repo.uid).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, ids[1]);
}

/// Still configured means still delivering, so it can't be reported deleted.
#[tokio::test]
async fn a_webhook_the_bucket_keeps_is_not_reported_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::undeletable::refusing_deletes(gitquarry_test_support::ctx(dir.path()), "repos/");
    let repo = repo(&ctx).await;
    let hook = new_hook("https://hooks.example.com/a", SecretChoice::Generate);
    let id = webhook::create(&ctx, &repo.uid, hook, &public())
        .await
        .unwrap()
        .webhook
        .id;

    let refused = webhook::delete(&ctx, &repo.uid, &id).await;

    assert!(matches!(refused, Err(WebhookError::Storage(_))), "{refused:?}");
    webhook::get(&ctx, &repo.uid, &id).await.unwrap();
}

#[tokio::test]
async fn purging_a_repo_takes_its_webhooks_and_their_history() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = repo(&ctx).await;
    for url in ["https://hooks.example.com/a", "https://hooks.example.com/b"] {
        webhook::create(&ctx, &repo.uid, new_hook(url, SecretChoice::Generate), &public())
            .await
            .unwrap();
    }
    let first = webhook::list(&ctx, &repo.uid).await.unwrap()[0].id.clone();
    webhook::delete(&ctx, &repo.uid, &first).await.unwrap();

    repo::delete(&ctx, &repo, "alice/proj").await.unwrap();
    // Soft-deleted: restorable within the grace window, webhooks included.
    assert_eq!(webhook::list(&ctx, &repo.uid).await.unwrap().len(), 1);
    repo::purge(&ctx, &repo, "alice/proj").await.unwrap();

    assert!(webhook_keys(&ctx, &repo.uid).await.is_empty());
}

#[tokio::test]
async fn a_fork_doesnt_inherit_the_sources_webhooks() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let source = repo(&ctx).await;
    webhook::create(
        &ctx,
        &source.uid,
        new_hook("https://hooks.example.com/a", SecretChoice::Generate),
        &public(),
    )
    .await
    .unwrap();

    let fork = repo::fork(
        &ctx,
        &source,
        "bob/proj",
        None,
        OwnerRef::User(Uid::from("u-bob".to_string())),
        "bob",
        gitquarry_i18n::Locale::DEFAULT,
    )
    .await
    .unwrap()
    .unwrap();

    assert!(webhook_keys(&ctx, &fork.uid).await.is_empty());
    assert_eq!(webhook::list(&ctx, &source.uid).await.unwrap().len(), 1);
}
