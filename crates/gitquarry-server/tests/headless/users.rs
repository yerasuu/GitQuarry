//! `gitquarry user`: keys, passwords, 2FA, addresses and permissions of an
//! account that exists, without `/_users` or its own pages.

use crate::instance::{Instance, ssh_key};
use gitquarry_auth_crypto::{password, webauthn};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, User};
use gitquarry_core::storage::audit;
use gitquarry_test_support::authenticator::{Authenticator, Key, UP, UV, live_code};
use gitquarry_test_support::{GpgHome, PASSWORD, namespaces::owned_repo, stored_by_names};
use std::collections::{BTreeMap, BTreeSet};

/// An initialised instance with the account `bob`.
async fn with_bob(dir: &std::path::Path) -> Instance {
    let instance = Instance::new(dir, "");
    instance.ok(&["init"], "");
    gitquarry_test_support::user(&instance.ctx().await, "bob", false).await;
    instance
}

async fn bob(instance: &Instance) -> User {
    let ctx = instance.ctx().await;
    let (user, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "bob")
        .await
        .unwrap();
    user.unwrap()
}

/// What is audited of bob, oldest first.
async fn audited(instance: &Instance) -> Vec<(String, Option<String>)> {
    let ctx = instance.ctx().await;
    let mut entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    entries.reverse();
    entries
        .into_iter()
        .filter(|entry| entry.actor == "operator" && entry.target == "bob")
        .map(|entry| (entry.action, entry.detail))
        .collect()
}

#[tokio::test]
async fn the_sessions_of_every_account_end_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    gitquarry_test_support::user(&instance.ctx().await, "alice", false).await;
    let app = gitquarry_webui::webui::router(std::sync::Arc::new(instance.ctx().await));
    let bobs = gitquarry_test_support::Session::login(&app, "bob").await;
    let alices = gitquarry_test_support::Session::login(&app, "alice").await;

    instance.refused(&["user", "sessions", "revoke", "--all", "bob"], "");
    assert_eq!(bobs.get(&app, "/_account/profile").await.status, 200);
    instance.ok(&["user", "sessions", "revoke", "--all"], "");

    for session in [&bobs, &alices] {
        assert_ne!(session.get(&app, "/_account/profile").await.status, 200);
    }
    let ctx = instance.ctx().await;
    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    let entry = entries.iter().find(|entry| entry.action == "user.revoke_all_sessions");
    assert_eq!(entry.unwrap().detail.as_deref(), Some("accounts=2, failed=0"));

    let _ = ctx
        .backend()
        .put_cas(".conf/users/carol.json", b"damaged".to_vec(), None)
        .await
        .unwrap();
    let error = instance.refused(&["user", "sessions", "revoke", "--all"], "");
    assert!(
        error.contains("carol") && error.contains("2 account(s) ended"),
        "{error}"
    );
}

#[tokio::test]
async fn a_password_is_changed_and_removed_and_ends_the_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    let app = gitquarry_webui::webui::router(std::sync::Arc::new(instance.ctx().await));
    let session = gitquarry_test_support::Session::login(&app, "bob").await;
    assert_eq!(session.get(&app, "/_account/profile").await.status, 200);

    let error = instance.refused(&["user", "password", "set", "bob", "s3cret"], "");
    assert!(!error.contains("s3cret"), "{error}");
    let error = instance.refused(&["user", "password", "set", "bob"], "\n");
    assert!(error.contains("can't be empty"), "{error}");
    instance.ok(&["user", "password", "set", "bob"], "new one\n");
    let hash = bob(&instance).await.password_hash.unwrap();
    assert!(password::verify_password("new one", &hash));
    assert!(!password::verify_password(PASSWORD, &hash));
    let page = session.get(&app, "/_account/profile").await;
    assert_ne!(page.status, 200, "the old session still works");

    instance.ok(&["user", "password", "remove", "bob"], "");
    assert_eq!(bob(&instance).await.password_hash, None);
    let error = instance.refused(&["user", "password", "remove", "bob"], "");
    assert!(error.contains("has no password"), "{error}");
    let error = instance.refused(&["user", "password", "set", "nobody"], "pw");
    assert!(error.contains("no account is called 'nobody'"), "{error}");
    let actions: Vec<_> = audited(&instance).await.into_iter().map(|(action, _)| action).collect();
    assert_eq!(actions, ["user.set_password", "user.set_password"]);
}

#[tokio::test]
async fn ssh_keys_are_added_listed_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    gitquarry_test_support::user(&instance.ctx().await, "eve", false).await;
    let private = dir.path().join("key");
    let public = ssh_key(&private);
    let line = std::fs::read_to_string(&public).unwrap();

    let private = private.to_string_lossy();
    let error = instance.refused(&["user", "ssh-key", "add", "bob", "--pubkey-file", &private], "");
    assert!(error.contains("not one OpenSSH public key"), "{error}");
    instance.ok(&["user", "ssh-key", "add", "bob", "--pubkey-file", &public], "");
    let error = instance.refused(&["user", "ssh-key", "add", "eve", "--pubkey", line.trim()], "");
    assert!(error.contains("already"), "{error}");

    let list = instance.ok(&["user", "ssh-key", "list", "bob"], "");
    let (fingerprint, comment) = list.lines().nth(1).unwrap().split_once('\t').unwrap();
    assert!(fingerprint.starts_with("SHA256:"), "{list}");
    assert_eq!(comment, "test");
    let error = instance.refused(&["user", "ssh-key", "remove", "eve", fingerprint], "");
    assert!(error.contains("no ssh key with that fingerprint"), "{error}");
    instance.ok(&["user", "ssh-key", "remove", "bob", fingerprint], "");
    assert!(bob(&instance).await.pubkeys.is_empty());
    // The key is free again, not still claimed by bob.
    instance.ok(&["user", "ssh-key", "add", "eve", "--pubkey", &line], "");
    let detail = Some(fingerprint.to_string());
    assert_eq!(
        audited(&instance).await,
        [
            ("user.add_pubkey".to_string(), detail.clone()),
            ("user.remove_pubkey".to_string(), detail)
        ]
    );
}

#[tokio::test]
async fn gpg_keys_are_added_once_and_a_private_one_never() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    let home = GpgHome::new();
    let gpg = |args: &[&str]| {
        let out = std::process::Command::new("gpg")
            .args([
                "--batch",
                "--no-tty",
                "--pinentry-mode",
                "loopback",
                "--passphrase",
                "",
                "--homedir",
            ])
            .arg(home.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    gpg(&["--quick-gen-key", "bob@example.com", "ed25519", "sign", "never"]);
    let private = gpg(&["--armor", "--export-secret-keys"]);
    let public = gpg(&["--armor", "--export"]);

    let error = instance.refused(&["user", "gpg-key", "add", "bob"], &private);
    assert!(error.contains("not an armored OpenPGP public key"), "{error}");
    assert!(!error.contains(private.lines().nth(2).unwrap()), "{error}");
    instance.ok(&["user", "gpg-key", "add", "bob"], &public);
    let error = instance.refused(&["user", "gpg-key", "add", "bob"], &public);
    assert!(error.contains("already has the GPG key"), "{error}");
    let list = instance.ok(&["user", "gpg-key", "list", "bob"], "");
    let fingerprint = list.lines().nth(1).unwrap();
    assert_eq!(list.lines().count(), 2, "{list}");
    let error = instance.refused(&["user", "gpg-key", "remove", "bob", "ABCD"], "");
    assert!(error.contains("no GPG key with that fingerprint"), "{error}");
    instance.ok(&["user", "gpg-key", "remove", "bob", fingerprint], "");
    assert!(bob(&instance).await.gpg_keys.is_empty());
    assert_eq!(audited(&instance).await.len(), 2);
}

#[tokio::test]
async fn two_factor_is_started_confirmed_and_turned_off() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    let error = instance.refused(&["user", "2fa", "confirm", "bob", "--show"], "000000");
    assert!(error.contains("nothing to confirm"), "{error}");

    let uri = instance.ok(&["user", "2fa", "start", "bob", "--show"], "");
    assert!(uri.starts_with("otpauth://totp/") && uri.lines().count() == 1, "{uri}");
    let secret = bob(&instance).await.totp_secret.unwrap();
    assert!(uri.contains(&secret), "{uri}");
    assert!(!bob(&instance).await.totp_enabled);
    let error = instance.refused(&["user", "2fa", "confirm", "bob", "--show"], "abcdef");
    assert!(!error.contains("abcdef"), "{error}");

    let codes = instance.ok(
        &["user", "2fa", "confirm", "bob", "--show"],
        &format!("{}\n", live_code(&secret)),
    );
    assert_eq!(codes.lines().count(), 10, "{codes}");
    assert!(bob(&instance).await.totp_enabled);
    let error = instance.refused(&["user", "2fa", "start", "bob", "--show"], "");
    assert!(!error.contains(&secret), "{error}");
    let fresh = instance.ok(&["user", "2fa", "recovery-codes", "bob", "--show"], "");
    assert!(fresh.lines().all(|code| !codes.contains(code)), "{fresh}");
    let show = instance.ok(&["user", "show", "bob"], "");
    assert!(show.contains("2fa\ton") && !show.contains(&secret), "{show}");

    instance.ok(&["user", "2fa", "disable", "bob"], "");
    assert_eq!(bob(&instance).await.totp_secret, None);
    let error = instance.refused(&["user", "2fa", "disable", "bob"], "");
    assert!(error.contains("no 2FA to turn off"), "{error}");
    let audited = audited(&instance).await;
    let actions: Vec<_> = audited.iter().map(|(action, _)| action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "user.enable_totp",
            "user.confirm_totp",
            "user.regenerate_recovery_codes",
            "user.disable_totp"
        ]
    );
    assert!(audited.iter().all(|(_, detail)| detail.is_none()));
}

#[tokio::test]
async fn passkeys_are_listed_and_removed() {
    use gitquarry_core::auth::domain::passkey;
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    let ctx = instance.ctx().await;
    gitquarry_test_support::user(&ctx, "eve", false).await;
    let challenge = webauthn::new_challenge();
    let rp = webauthn::RelyingParty::from_public_url("https://git.example.com").unwrap();
    let registration = Authenticator::new(Key::p256(1), b"credential", &rp).register(&challenge, UP | UV);
    let credential = webauthn::verify_registration(
        &rp,
        &challenge,
        &registration.client_data_json,
        &registration.attestation_object,
        true,
    )
    .unwrap();
    passkey::register(&ctx, &bob(&instance).await, credential, "laptop")
        .await
        .unwrap();

    let list = instance.ok(&["user", "passkey", "list", "bob"], "");
    let row: Vec<&str> = list.lines().nth(1).unwrap().split('\t').collect();
    assert_eq!((row[1], row[3]), ("laptop", "never"), "{list}");
    for (name, id) in [("eve", row[0]), ("bob", "../users/bob")] {
        let error = instance.refused(&["user", "passkey", "remove", name, id], "");
        assert!(error.contains("no passkey with that id"), "{error}");
    }
    instance.ok(&["user", "passkey", "remove", "bob", row[0]], "");
    assert_eq!(instance.ok(&["user", "passkey", "list", "bob"], "").lines().count(), 1);
    assert_eq!(
        audited(&instance).await,
        [("passkey.remove".to_string(), Some(row[0].to_string()))]
    );
}

#[tokio::test]
async fn addresses_roles_quota_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    let ctx = instance.ctx().await;
    gitquarry_test_support::repo(&ctx, "team/app").await;
    let set = |args: &[&str]| {
        let mut all = vec!["user"];
        all.extend_from_slice(args);
        instance.ok(&all, "")
    };
    set(&["email", "set", "bob", "bob@example.com"]);
    set(&["email", "add", "bob", "bob@old.example"]);
    set(&["admin", "set", "bob", "on"]);
    set(&["admin", "set", "bob", "on"]);
    set(&["moderator", "set", "bob", "on"]);
    set(&["quota", "set", "bob", "2G"]);
    set(&["permission", "set", "bob", "team/app", "developer"]);
    set(&["permission", "set", "bob", "*", "reporter"]);

    let user = bob(&instance).await;
    assert_eq!(user.email.as_deref(), Some("bob@example.com"));
    assert!(user.secondary_emails.contains("bob@old.example"));
    assert!(user.is_admin && user.is_federation_moderator);
    assert_eq!(user.storage_quota_bytes, Some(2 << 30));
    assert_eq!(user.default_permission, Some(Permission::Reporter));
    assert_eq!(user.repos.values().collect::<Vec<_>>(), [&Permission::Developer]);
    let show = instance.ok(&["user", "show", "bob"], "");
    assert!(show.contains("permission\tteam/app developer\n"), "{show}");
    assert!(show.contains("permission\t* reporter\n"), "{show}");
    let list = instance.ok(&["user", "list"], "");
    assert!(list.contains("bob\tbob@example.com\ton\ton\ton\toff\t0\n"), "{list}");

    set(&["email", "set", "bob", ""]);
    set(&["email", "remove", "bob", "bob@old.example"]);
    set(&["admin", "set", "bob", "off"]);
    set(&["quota", "set", "bob", "none"]);
    set(&["permission", "set", "bob", "team/app", "none"]);
    set(&["permission", "set", "bob", "*", "none"]);
    let user = bob(&instance).await;
    assert!(user.email.is_none() && user.secondary_emails.is_empty() && !user.is_admin);
    assert!(user.storage_quota_bytes.is_none() && user.repos.is_empty() && user.default_permission.is_none());

    for (args, why) in [
        (&["email", "add", "bob", "nowhere"][..], "invalid email"),
        (
            &["email", "remove", "bob", "x@example.com"],
            "none of the additional addresses",
        ),
        (&["admin", "set", "bob", "maybe"], "neither on nor off"),
        (&["quota", "set", "bob", "lots"], "lots"),
        (&["permission", "set", "bob", "team/gone", "none"], "there is no repo"),
        (&["permission", "set", "bob", "team/app", "king"], "invalid permission"),
        (&["admin", "set", "bob"], "missing on or off"),
        (&["rename", "bob", "rob"], "unknown subcommand"),
    ] {
        let mut all = vec!["user"];
        all.extend_from_slice(args);
        let error = instance.refused(&all, "");
        assert!(error.contains(why), "{args:?}: {error}");
    }
    // The second `admin set on` had nothing to do, so it left no entry.
    let toggles = audited(&instance)
        .await
        .into_iter()
        .filter(|(a, _)| a == "user.toggle_admin");
    assert_eq!(toggles.count(), 2);
}

#[tokio::test]
async fn taking_the_admin_role_off_revokes_the_tokens_over_the_instance() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    instance.ok(&["user", "admin", "set", "bob", "on"], "");
    let ctx = instance.ctx().await;
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::AdminWrite]),
        ..ApiGrant::default()
    };
    let owner = bob(&instance).await.uid;
    let made = pat::create_api(&ctx, &owner, "agent", BTreeMap::new(), grant, Lifetime::Default).await;
    let token = made.unwrap().unwrap().0.uid;
    let repo = owned_repo(&ctx, "bob/app").await.uid;
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoAdmin]),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(repo, Permission::Owner)]);
    let made = pat::create_api(&ctx, &owner, "agent", repos, grant, Lifetime::Default).await;
    let anywhere = made.unwrap().unwrap().0.uid;

    let out = instance.run(&["user", "admin", "set", "bob", "off"], "");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && said.contains("2 token(s)"), "{said}");
    instance.ok(&["user", "admin", "set", "bob", "off"], "");

    let ctx = instance.ctx().await;
    for token in [&token, &anywhere] {
        let left = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, token.as_str()).await;
        assert!(left.unwrap().is_none());
    }
    let revoked = audit::list_recent_for(&ctx.backend(), &ctx.cipher, token.as_str())
        .await
        .unwrap();
    assert_eq!(revoked.len(), 1, "{revoked:?}");
    let detail = revoked[0].detail.as_deref().unwrap();
    assert_eq!(
        (revoked[0].action.as_str(), revoked[0].actor.as_str()),
        ("pat.revoke", "operator")
    );
    assert!(detail.contains(" by=operator"), "{detail}");
    let told = |on| ("user.toggle_admin".to_string(), Some(format!("is_admin={on}")));
    assert_eq!(audited(&instance).await, [told(true), told(false)]);
}

#[tokio::test]
async fn giving_the_admin_role_takes_the_creation_of_repos_off_an_older_repo_admin_token() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_bob(dir.path()).await;
    let ctx = instance.ctx().await;
    let owner = bob(&instance).await.uid;
    let repo = owned_repo(&ctx, "bob/app").await.uid;
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoAdmin]),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(repo, Permission::Owner)]);
    let made = pat::create_api(&ctx, &owner, "agent", repos, grant, Lifetime::Default).await;
    let token = made.unwrap().unwrap().0.uid;
    stored_by_names(ctx.backend().as_ref(), &ctx.cipher, &token, &[ApiScope::RepoAdmin]).await;

    let out = instance.run(&["user", "admin", "set", "bob", "on"], "");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && said.contains("1 repo:admin token(s) no longer create repos"),
        "{said}"
    );

    let ctx = instance.ctx().await;
    let left = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, token.as_str()).await;
    assert!(left.unwrap().unwrap().api.unwrap().create_in.is_none());
    let edited = audit::list_recent_for(&ctx.backend(), &ctx.cipher, token.as_str())
        .await
        .unwrap();
    assert_eq!(edited.len(), 1, "{edited:?}");
    let detail = edited[0].detail.as_deref().unwrap();
    assert_eq!(edited[0].action, "pat.edit");
    assert!(
        detail.contains(" by=operator") && detail.contains("create_in: instance -> none"),
        "{detail}"
    );
}
