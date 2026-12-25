//! `gitquarry fsck` run as the real binary on a bucket where users and groups
//! lost the reservation of their name, addresses or keys.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::{group, user};
use gitquarry_core::auth::entities::{User, UserIndexes};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::{Backend, list_all_keys, put_json, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{account, ctx};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const LOST: &str = "no longer reserved";
const CONTESTED: &str = "held by more than one";
const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl alice@laptop";

const NAMES: &str = ".conf/index/namespace/";
const SUBGROUPS: &str = ".conf/index/group-path/";
const KEYS: &str = ".conf/index/pubkey/";
const SECONDARY: &str = ".conf/index/secondary-email/";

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

/// User alice with one of everything that is reserved, and `acme/team`.
async fn seed(ctx: &AppContext) {
    let alice = account(ctx, "alice", Some("alice@example.com")).await;
    let _ = user::add_pubkey(ctx, "alice", KEY, Locale::En).await.unwrap();
    let _ = user::add_secondary_email(ctx, "alice", "alice@work.example", Locale::En)
        .await
        .unwrap();
    let create = async |segment: &str, parent: Option<&_>| {
        let _ = group::create(ctx, segment, None, alice.uid.clone(), parent, Locale::En)
            .await
            .unwrap()
            .unwrap();
    };
    create("acme", None).await;
    let (acme, _etag) = access::get_group(ctx.backend.as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap();
    create("team", acme.as_ref()).await;
}

fn primary_emails() -> String {
    let key = User::EMAIL_INDEX.key("x").unwrap();
    key[..=key.rfind('/').unwrap()].to_string()
}

async fn keys_under(backend: &dyn Backend, prefixes: &[&str]) -> Vec<String> {
    let mut keys = Vec::new();
    for prefix in prefixes {
        keys.extend(list_all_keys(backend, prefix).await.unwrap());
    }
    keys
}

async fn lose(ctx: &AppContext, prefixes: &[&str]) {
    for key in keys_under(ctx.backend.as_ref(), prefixes).await {
        let _ = ctx.backend.delete(&key).await.unwrap();
    }
}

async fn overwrite(ctx: &AppContext, key: &str, body: &[u8]) {
    let (_, etag) = ctx.backend.get(key).await.unwrap();
    let _ = ctx.backend.put_cas(key, body.to_vec(), etag.as_deref()).await.unwrap();
}

/// Adds `email` to `name`'s record and nowhere else.
async fn record_email(ctx: &AppContext, name: &str, email: &str) {
    let (record, etag) = access::get_user(ctx.backend.as_ref(), &ctx.cipher, name).await.unwrap();
    let mut record = record.unwrap();
    record.secondary_emails.insert(email.to_string());
    let _ = access::put_user(ctx.backend.as_ref(), &ctx.cipher, &record, etag.as_deref())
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
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8_lossy(&text).into_owned())
}

#[tokio::test]
async fn lost_reservations_are_reported_and_restored_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let emails = primary_emails();
    let all = [NAMES, SUBGROUPS, KEYS, SECONDARY, &emails];
    let before = {
        let ctx = instance(dir.path()).await;
        seed(&ctx).await;
        keys_under(ctx.backend.as_ref(), &all).await
    };
    assert_eq!(before.len(), 6, "{before:?}");
    let (ok, out) = fsck(dir.path(), &[]);
    assert!(ok && out.contains("fsck clean"), "{out}");
    lose(&instance(dir.path()).await, &all).await;

    let fingerprint = access::key_fingerprint(KEY).unwrap();
    for args in [&[][..], &["--apply"]] {
        let (ok, out) = fsck(dir.path(), args);
        assert!(ok && out.contains(LOST), "{out}");
        for line in [
            "- user alice: its name",
            "- user alice: email alice@example.com",
            "- user alice: additional email alice@work.example",
            &format!("- user alice: key {fingerprint}"),
            "- group acme: its name",
            "- group acme/team: its name",
        ] {
            assert!(out.contains(line), "no {line:?} in {out}");
        }
        assert_eq!(out.contains("6 reservation(s) restored"), !args.is_empty(), "{out}");
        let ctx = instance(dir.path()).await;
        let now = keys_under(ctx.backend.as_ref(), &all).await;
        assert_eq!(now, if args.is_empty() { Vec::new() } else { before.clone() });
    }

    let (ok, out) = fsck(dir.path(), &[]);
    assert!(ok && out.contains("fsck clean"), "{out}");
    let ctx = instance(dir.path()).await;
    let (backend, cipher) = (ctx.backend.as_ref(), &ctx.cipher);
    let by_key = access::resolve_by_fingerprint(backend, cipher, &fingerprint)
        .await
        .unwrap();
    assert_eq!(by_key.unwrap().username, "alice");
    for email in ["alice@example.com", "alice@work.example"] {
        let found = access::resolve_by_any_email(backend, cipher, email).await.unwrap();
        assert_eq!(found.unwrap().username, "alice", "{email}");
    }
}

#[tokio::test]
async fn a_claim_left_by_an_account_without_the_value_is_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        seed(&ctx).await;
        account(&ctx, "bob", None).await;
        let claim = &keys_under(ctx.backend.as_ref(), &[KEYS]).await[0];
        let (_, etag) = ctx.backend.get(claim).await.unwrap();
        let bobs = serde_json::json!({ "username": "bob" });
        let _ = put_json(ctx.backend.as_ref(), claim, &bobs, etag.as_deref(), &ctx.cipher)
            .await
            .unwrap();
    }

    let (ok, out) = fsck(dir.path(), &["--apply"]);
    assert!(ok && out.contains("1 reservation(s) restored"), "{out}");
    let (ok, out) = fsck(dir.path(), &[]);
    assert!(ok && out.contains("fsck clean"), "{out}");
}

#[tokio::test]
async fn what_somebody_else_has_too_is_reported_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        seed(&ctx).await;
        account(&ctx, "bob", None).await;
        account(&ctx, "carol", None).await;
        lose(&ctx, &[NAMES, SECONDARY]).await;
        record_email(&ctx, "bob", "alice@work.example").await;
        // The two names a lost reservation let others take.
        let alice = access::get_user(ctx.backend.as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap()
            .0;
        let _ = group::create(&ctx, "bob", None, alice.unwrap().uid, None, Locale::En)
            .await
            .unwrap()
            .unwrap();
        settings::claim_repo_name_self_healing(
            ctx.backend.as_ref(),
            &ctx.cipher,
            "carol",
            &"some-uid".to_string().into(),
            |_| async { Ok(true) },
        )
        .await
        .unwrap();
        lose(&ctx, &[NAMES]).await;
    }

    for args in [&[][..], &["--apply"]] {
        let (ok, out) = fsck(dir.path(), args);
        assert!(ok && out.contains(CONTESTED), "{out}");
        assert!(
            out.contains("- email alice@work.example: user alice, user bob"),
            "{out}"
        );
        assert!(out.contains("- name bob: user bob, group bob"), "{out}");
        assert!(out.contains("- name carol: user carol, repo some-uid"), "{out}");
        assert_eq!(out.contains("2 reservation(s) restored"), !args.is_empty(), "{out}");
    }
    let ctx = instance(dir.path()).await;
    assert_eq!(
        keys_under(ctx.backend.as_ref(), &[NAMES, SECONDARY]).await,
        [format!("{NAMES}acme.json"), format!("{NAMES}alice.json")]
    );
}

#[tokio::test]
async fn nothing_that_fails_to_decrypt_is_rewritten_or_guessed_around() {
    let dir = tempfile::tempdir().unwrap();
    let emails = primary_emails();
    let (damaged_name, damaged_key) = {
        let ctx = instance(dir.path()).await;
        seed(&ctx).await;
        account(&ctx, "bob", Some("bob@example.com")).await;
        lose(&ctx, &[SECONDARY, &emails, &format!("{NAMES}bob")]).await;
        let name = format!("{NAMES}alice.json");
        let key = keys_under(ctx.backend.as_ref(), &[KEYS]).await.remove(0);
        for damaged in [name.as_str(), &key, ".conf/users/bob.json"] {
            overwrite(&ctx, damaged, b"damaged").await;
        }
        (name, key)
    };

    let (ok, out) = fsck(dir.path(), &["--apply"]);
    assert!(!ok, "{out}");
    assert!(out.contains("- user bob: "), "{out}");
    assert!(out.contains("- user alice: its name: "), "{out}");
    assert!(out.contains("may be theirs"), "{out}");
    // Bob's name is known from where his record is.
    assert!(out.contains("1 reservation(s) restored"), "{out}");

    let ctx = instance(dir.path()).await;
    assert!(keys_under(ctx.backend.as_ref(), &[SECONDARY, &emails]).await.is_empty());
    for damaged in [damaged_name.as_str(), &damaged_key, ".conf/users/bob.json"] {
        assert_eq!(ctx.backend.get(damaged).await.unwrap().0, b"damaged", "{damaged}");
    }
}

#[tokio::test]
async fn no_reservation_is_restored_in_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        seed(&ctx).await;
        lose(&ctx, &[NAMES]).await;
        let _ = ctx
            .backend
            .put_cas(replica_mark::KEY, b"{}".to_vec(), None)
            .await
            .unwrap();
    }
    let (ok, out) = fsck(dir.path(), &["--apply"]);
    assert!(!ok && out.contains("no reservation is restored in it"), "{out}");
    let ctx = instance(dir.path()).await;
    assert!(keys_under(ctx.backend.as_ref(), &[NAMES]).await.is_empty());
}
