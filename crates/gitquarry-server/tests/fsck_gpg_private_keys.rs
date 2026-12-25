//! `gitquarry fsck` run as the real binary on a bucket where accounts hold a
//! private GPG key: it names them, never prints the key and changes nothing.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::GpgKeyEntry;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::Cas;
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

/// Stored directly: adding a private key is refused now.
async fn hold_key(ctx: &AppContext, name: &str, kind: &str, fingerprint: &str) {
    account(ctx, name, None).await;
    let (user, etag) = access::get_user(ctx.backend.as_ref(), &ctx.cipher, name).await.unwrap();
    let mut user = user.unwrap();
    user.gpg_keys.push(GpgKeyEntry {
        armored: format!("-----BEGIN PGP {kind} BLOCK-----\n\n{MATERIAL}\n-----END PGP {kind} BLOCK-----\n"),
        fingerprint: fingerprint.to_string(),
    });
    let written = access::put_user(ctx.backend.as_ref(), &ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
    assert!(matches!(written, Cas::Ok));
}

fn fsck(dir: &Path, args: &[&str]) -> String {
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
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    text
}

#[tokio::test]
async fn accounts_that_hold_a_private_key_are_listed_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        hold_key(&ctx, "alice", "PRIVATE KEY", "AAAA1111").await;
        hold_key(&ctx, "bob", "PUBLIC KEY", "BBBB2222").await;
        hold_key(&ctx, "carol", "SECRET KEY", "CCCC3333").await;
    }

    for args in [&[][..], &["--apply"]] {
        let out = fsck(dir.path(), args);
        assert!(out.contains(LISTED) && !out.contains("fsck clean"), "{out}");
        assert!(out.contains("- alice: AAAA1111"), "{out}");
        assert!(out.contains("- carol: CCCC3333"), "{out}");
        assert!(!out.contains("bob"), "{out}");
        assert!(!out.contains(MATERIAL) && !out.contains("BEGIN PGP"), "{out}");
    }

    let ctx = instance(dir.path()).await;
    for name in ["alice", "carol"] {
        let (user, _etag) = access::get_user(ctx.backend.as_ref(), &ctx.cipher, name).await.unwrap();
        assert!(
            user.unwrap().gpg_keys[0].armored.contains(MATERIAL),
            "{name}'s key is gone"
        );
    }
}

#[tokio::test]
async fn an_account_that_cannot_be_read_is_not_taken_for_a_clean_one() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        account(&ctx, "alice", None).await;
        let key = ".conf/users/alice.json";
        let (_, etag) = ctx.backend.get(key).await.unwrap();
        ctx.backend
            .put_cas(key, b"damaged".to_vec(), etag.as_deref())
            .await
            .unwrap();
    }

    let out = fsck(dir.path(), &[]);
    assert!(
        out.contains("the check of private GPG keys may lack some") && out.contains("- user alice: "),
        "{out}"
    );
}
