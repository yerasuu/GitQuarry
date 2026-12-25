//! `gitquarry fsck` run as the real binary on a bucket where accounts hold a
//! private GPG key: it names them, never prints the key and removes it only with
//! `--apply`.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{GpgKeyEntry, User};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::commit_sig::signing_epoch;
use gitquarry_core::storage::{Cas, audit};
use gitquarry_test_support::{account, ctx};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const LISTED: &str = "accounts whose stored GPG key is a private one";
/// Stands for the material no output may show.
const MATERIAL: &str = "lQOYBGVkeyMATERIALthatMUSTnotBEprinted";

/// Dropped before the binary runs: redb holds an exclusive lock.
async fn instance(dir: &Path) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        ..base
    }
}

fn key(kind: &str, fingerprint: &str) -> GpgKeyEntry {
    GpgKeyEntry {
        armored: format!("-----BEGIN PGP {kind} BLOCK-----\n\n{MATERIAL}\n-----END PGP {kind} BLOCK-----\n"),
        fingerprint: fingerprint.to_string(),
    }
}

async fn stored(ctx: &AppContext, name: &str) -> (User, Option<String>) {
    let (user, etag) = access::get_user(ctx.backend.as_ref(), &ctx.cipher, name).await.unwrap();
    (user.unwrap(), etag)
}

/// Stored directly: adding a private key is refused now.
async fn hold_keys(ctx: &AppContext, name: &str, keys: Vec<GpgKeyEntry>) {
    account(ctx, name, Some(&format!("{name}@example.com"))).await;
    let (mut user, etag) = stored(ctx, name).await;
    user.gpg_keys = keys;
    let written = access::put_user(ctx.backend.as_ref(), &ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
    assert!(matches!(written, Cas::Ok));
}

async fn damage(ctx: &AppContext, name: &str) {
    let key = format!(".conf/users/{name}.json");
    let (_, etag) = ctx.backend.get(&key).await.unwrap();
    let _ = ctx
        .backend
        .put_cas(&key, b"damaged".to_vec(), etag.as_deref())
        .await
        .unwrap();
}

fn fsck(dir: &Path, args: &[&str]) -> (bool, String) {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("fsck")
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .env("GITQUARRY_ACTOR", "root-at-shell")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!text.contains(MATERIAL) && !text.contains("BEGIN PGP"), "{text}");
    (out.status.success(), text)
}

/// Every field of the record, to tell that nothing else changed.
fn fields(user: &User) -> serde_json::Value {
    serde_json::to_value(user).unwrap()
}

#[tokio::test]
async fn private_keys_are_listed_by_default_and_only_they_are_removed_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let mut commented = key("PUBLIC KEY", "DDDD4444");
    commented.armored = commented
        .armored
        .replacen("\n\n", "\nComment: this is not my PRIVATE KEY\n\n", 1);
    let (before, epoch) = {
        let ctx = instance(dir.path()).await;
        // The same key was pasted both ways, so its fingerprint can't tell them apart.
        let alices = vec![
            key("PUBLIC KEY", "AAAA0000"),
            key("PRIVATE KEY", "AAAA1111"),
            key("PUBLIC KEY", "AAAA1111"),
        ];
        hold_keys(&ctx, "alice", alices).await;
        hold_keys(&ctx, "bob", vec![key("PUBLIC KEY", "BBBB2222"), commented]).await;
        hold_keys(&ctx, "carol", vec![key("SECRET KEY", "CCCC3333")]).await;
        let mut before = Vec::new();
        for name in ["alice", "bob", "carol"] {
            before.push(stored(&ctx, name).await);
        }
        let epoch = signing_epoch(ctx.backend.as_ref(), &ctx.cipher).await.unwrap();
        (before, epoch)
    };

    let (ok, out) = fsck(dir.path(), &[]);
    assert!(ok && out.contains(LISTED) && !out.contains("fsck clean"), "{out}");
    assert!(out.contains("- alice: AAAA1111") && !out.contains("AAAA0000"), "{out}");
    assert!(out.contains("- carol: CCCC3333") && !out.contains("bob"), "{out}");
    {
        let ctx = instance(dir.path()).await;
        for (user, etag) in &before {
            let (now, now_etag) = stored(&ctx, &user.username).await;
            assert_eq!((fields(&now), &now_etag), (fields(user), etag));
        }
        assert!(audit::list_recent(&ctx.backend, &ctx.cipher).await.unwrap().is_empty());
    }

    let (ok, out) = fsck(dir.path(), &["--apply"]);
    assert!(ok && out.contains("2 private GPG key(s) removed"), "{out}");
    {
        let ctx = instance(dir.path()).await;
        for (user, _) in &before {
            let mut kept = user.clone();
            kept.gpg_keys.retain(|key| key.armored.contains("PUBLIC KEY BLOCK"));
            assert_eq!(fields(&stored(&ctx, &user.username).await.0), fields(&kept));
        }
        assert_eq!(stored(&ctx, "alice").await.0.gpg_keys.len(), 2);
        assert_eq!(stored(&ctx, "bob").await.0.gpg_keys.len(), 2);
        assert!(signing_epoch(ctx.backend.as_ref(), &ctx.cipher).await.unwrap() > epoch);
        let mut trail: Vec<_> = audit::list_recent(&ctx.backend, &ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| (entry.actor, entry.action, entry.target, entry.detail.unwrap()))
            .collect();
        trail.sort();
        let removal = |name: &str, fingerprint: &str| {
            let action = "user.remove_gpg_key";
            ("root-at-shell".into(), action.into(), name.into(), fingerprint.into())
        };
        assert_eq!(trail, [removal("alice", "AAAA1111"), removal("carol", "CCCC3333")]);
    }

    let (ok, out) = fsck(dir.path(), &["--apply"]);
    assert!(ok && out.contains("fsck clean"), "{out}");
}

#[tokio::test]
async fn an_account_that_cannot_be_read_is_reported_and_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        for name in ["alice", "bob", "carol"] {
            hold_keys(&ctx, name, vec![key("PRIVATE KEY", "AAAA1111")]).await;
        }
        damage(&ctx, "bob").await;
    }

    let (ok, out) = fsck(dir.path(), &[]);
    assert!(
        ok && out.contains("the check of private GPG keys may lack some") && out.contains("- user bob: "),
        "{out}"
    );

    let (ok, out) = fsck(dir.path(), &["--apply"]);
    assert!(!ok && out.contains("2 private GPG key(s) removed"), "{out}");
    assert!(
        out.contains("- user bob: ") && out.contains("1 account(s) may still hold a private GPG key"),
        "{out}"
    );
    {
        let ctx = instance(dir.path()).await;
        for name in ["alice", "carol"] {
            assert!(stored(&ctx, name).await.0.gpg_keys.is_empty(), "{name}");
        }
        assert_eq!(ctx.backend.get(".conf/users/bob.json").await.unwrap().0, b"damaged");
    }

    // With nothing left to remove, it still can't say that there is none.
    let (ok, out) = fsck(dir.path(), &["--apply"]);
    assert!(!ok && out.contains("1 account(s) may still hold"), "{out}");
}

#[tokio::test]
async fn no_key_is_removed_in_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        hold_keys(&ctx, "alice", vec![key("PRIVATE KEY", "AAAA1111")]).await;
        let _ = ctx
            .backend
            .put_cas(replica_mark::KEY, b"{}".to_vec(), None)
            .await
            .unwrap();
    }

    let (ok, out) = fsck(dir.path(), &["--apply"]);

    assert!(!ok && out.contains("no private GPG key is removed from it"), "{out}");
    let ctx = instance(dir.path()).await;
    assert_eq!(stored(&ctx, "alice").await.0.gpg_keys.len(), 1);
}

/// The decode error of such a record quotes what it holds (#1055).
#[tokio::test]
async fn an_account_whose_record_has_a_key_out_of_place_is_reported_without_it() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        hold_keys(&ctx, "bob", vec![key("PRIVATE KEY", "AAAA1111")]).await;
        let users = s3db::Collection::new(".conf/users");
        let (record, etag) = users
            .get::<serde_json::Value>(ctx.backend.as_ref(), &ctx.cipher, "bob")
            .await
            .unwrap();
        let mut record = record.unwrap();
        record["gpg_keys"] = record["gpg_keys"][0]["armored"].take();
        let _ = users
            .put(ctx.backend.as_ref(), &ctx.cipher, "bob", &record, etag.as_deref())
            .await
            .unwrap();
    }

    for args in [&[][..], &["--apply"]] {
        let (_, out) = fsck(dir.path(), args);
        for check in ["the check of private GPG keys", "the check of names, emails and keys"] {
            let reported = out.split(check).nth(1).unwrap_or_else(|| panic!("no {check}: {out}"));
            let reported = reported.lines().nth(1).unwrap();
            assert!(
                reported.contains("- user bob: ") && reported.contains("isn't a valid record"),
                "{out}"
            );
        }
    }
}
