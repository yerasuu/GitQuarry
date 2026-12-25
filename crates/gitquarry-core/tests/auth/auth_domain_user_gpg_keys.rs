//! `auth::domain::user::{add_gpg_key, remove_gpg_key, remove_private_gpg_keys}`. Skipped (not
//! failed) if `gpg` isn't on `PATH` — same tolerance the standalone `gpg`
//! module tests already have.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::{GpgKeyEntry, User};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{GpgHome, account};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn gpg_available() -> bool {
    std::process::Command::new("gpg").arg("--version").output().is_ok()
}

fn generate_key() -> String {
    let homedir = GpgHome::new();
    let batch = "\
%no-protection
Key-Type: eddsa
Key-Curve: ed25519
Name-Real: Test User
Name-Email: test@example.com
Expire-Date: 0
%commit
";
    let batch_path = homedir.path().join("batch");
    std::fs::write(&batch_path, batch).unwrap();
    let status = std::process::Command::new("gpg")
        .arg("--homedir")
        .arg(homedir.path())
        .args(["--batch", "--yes", "--no-tty", "--gen-key"])
        .arg(&batch_path)
        .status()
        .unwrap();
    assert!(status.success());
    let out = std::process::Command::new("gpg")
        .arg("--homedir")
        .arg(homedir.path())
        .args(["--batch", "--armor", "--export", "test@example.com"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

#[tokio::test]
async fn add_gpg_key_rejects_garbage() {
    if !gpg_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    account(&ctx, "alice", None).await;

    assert!(user::add_gpg_key(&ctx, "alice", "not a key", Locale::En).await.is_err());
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert!(user.unwrap().gpg_keys.is_empty());
}

#[tokio::test]
async fn add_gpg_key_then_remove_by_fingerprint_roundtrips() {
    if !gpg_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    account(&ctx, "alice", None).await;
    let key = generate_key();

    let _ = user::add_gpg_key(&ctx, "alice", &key, Locale::En).await.unwrap();
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let user = user.unwrap();
    assert_eq!(user.gpg_keys.len(), 1);
    assert_eq!(user.gpg_keys[0].fingerprint.len(), 40);
    let fingerprint = user.gpg_keys[0].fingerprint.clone();

    let _ = user::remove_gpg_key(&ctx, "alice", &fingerprint, Locale::En)
        .await
        .unwrap();
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert!(user.unwrap().gpg_keys.is_empty());
}

#[tokio::test]
async fn a_gpg_key_is_stored_once_and_an_unknown_one_is_not_removed() {
    if !gpg_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    account(&ctx, "alice", None).await;
    let key = generate_key();
    let _ = user::add_gpg_key(&ctx, "alice", &key, Locale::En).await.unwrap();

    let error = user::add_gpg_key(&ctx, "alice", &key, Locale::En).await.unwrap_err();
    assert!(error.to_string().contains("already has"), "{error:#}");
    let error = user::remove_gpg_key(&ctx, "alice", "0000000000000000000000000000000000000000", Locale::En)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no GPG key"), "{error:#}");
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert_eq!(user.unwrap().gpg_keys.len(), 1);
}

fn entry(kind: &str, fingerprint: &str) -> GpgKeyEntry {
    GpgKeyEntry {
        armored: format!("-----BEGIN PGP {kind} KEY BLOCK-----\n\nAAAA\n-----END PGP {kind} KEY BLOCK-----\n"),
        fingerprint: fingerprint.to_string(),
    }
}

async fn edit(backend: &dyn Backend, cipher: &Cipher, change: impl FnOnce(&mut User)) {
    let (user, etag) = access::get_user(backend, cipher, "alice").await.unwrap();
    let mut user = user.unwrap();
    change(&mut user);
    let written = access::put_user(backend, cipher, &user, etag.as_deref()).await.unwrap();
    assert!(matches!(written, Cas::Ok));
}

/// An account with a private and a public key, stored directly because adding a
/// private one is refused.
async fn holder(root: &Path) -> AppContext {
    let ctx = gitquarry_test_support::ctx(root);
    account(&ctx, "alice", None).await;
    edit(ctx.backend.as_ref(), &ctx.cipher, |user| {
        user.gpg_keys = vec![entry("PRIVATE", "1111"), entry("PUBLIC", "2222")];
    })
    .await;
    ctx
}

fn fingerprints(user: &User) -> Vec<&str> {
    user.gpg_keys.iter().map(|key| key.fingerprint.as_str()).collect()
}

/// The bucket it wraps, where the account is edited from elsewhere right before
/// the first write of its record: it gets another key and another email.
#[derive(Debug)]
struct EditedMeanwhile {
    inner: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
    edited: AtomicBool,
}

#[async_trait::async_trait]
impl Backend for EditedMeanwhile {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if key == ".conf/users/alice.json" && !self.edited.swap(true, Ordering::SeqCst) {
            edit(self.inner.as_ref(), &self.cipher, |user| {
                user.gpg_keys.push(entry("PUBLIC", "3333"));
                user.secondary_emails.insert("new@example.com".to_string());
            })
            .await;
        }
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn removing_the_private_keys_keeps_what_was_edited_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = holder(dir.path()).await;
    let racing = EditedMeanwhile {
        inner: Arc::clone(&ctx.backend),
        cipher: Arc::clone(&ctx.cipher),
        edited: AtomicBool::new(false),
    };

    let removed = user::remove_private_gpg_keys(&racing, &ctx.cipher, "alice")
        .await
        .unwrap();

    assert_eq!(removed, ["1111"]);
    assert!(racing.edited.load(Ordering::SeqCst));
    let (user, _etag) = access::get_user(ctx.backend.as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let user = user.unwrap();
    assert_eq!(fingerprints(&user), ["2222", "3333"]);
    assert!(user.secondary_emails.contains("new@example.com"));
}

#[tokio::test]
async fn private_keys_that_could_not_be_removed_are_not_told_as_removed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = holder(dir.path()).await;
    let contested = Undeletable::contested(Arc::clone(&ctx.backend), ".conf/users/alice");

    let error = user::remove_private_gpg_keys(contested.as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap_err();

    assert!(error.to_string().contains("kept changing"), "{error:#}");
    let (user, _etag) = access::get_user(ctx.backend.as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert_eq!(fingerprints(&user.unwrap()), ["1111", "2222"]);
}
