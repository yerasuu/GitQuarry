//! `gitquarry init`, `admin create` and `token`: a bucket set up, and access
//! given and taken back, without ever opening the web UI.

use crate::instance::{Instance, ssh_key};
use gitquarry_core::auth::access;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::audit::{self, AuditEntry};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::PASSWORD;
use gitquarry_test_support::namespaces::{group_of, set_role};

async fn audit_entries(instance: &Instance) -> Vec<AuditEntry> {
    let ctx = instance.ctx().await;
    audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap()
}

#[tokio::test]
async fn init_then_admin_create_leaves_an_admin_who_can_log_in() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");

    let error = instance.refused(&["admin", "create", "root"], "secret\n");
    assert!(error.contains("gitquarry init"), "{error}");

    assert_eq!(instance.ok(&["init"], ""), "bucket 'main' initialised\n");
    assert_eq!(instance.ok(&["init"], ""), "bucket 'main' was already initialised\n");

    let done = instance.ok(
        &["admin", "create", "root", "--email", "root@example.com"],
        &format!("{PASSWORD}\n"),
    );
    assert_eq!(done, "admin 'root' created\n");

    let ctx = instance.ctx().await;
    let (root, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "root")
        .await
        .unwrap();
    let root = root.unwrap();
    assert!(root.is_admin);
    assert_eq!(root.email.as_deref(), Some("root@example.com"));
    // The real login form takes the password, final line break left out.
    let app = gitquarry_webui::webui::router(std::sync::Arc::new(ctx));
    gitquarry_test_support::Session::login(&app, "root").await;

    let entries = audit_entries(&instance).await;
    let added = entries.iter().find(|e| e.action == "user.add_user").unwrap();
    assert_eq!((added.actor.as_str(), added.target.as_str()), ("operator", "root"));
    assert_eq!(added.detail.as_deref(), Some("is_admin=true"));
}

#[tokio::test]
async fn a_password_comes_from_stdin_or_a_file_and_never_from_an_argument() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");

    let error = instance.refused(&["admin", "create", "root", "s3cret"], "");
    assert!(!error.contains("s3cret"), "{error}");
    let error = instance.refused(&["admin", "create", "root", "--password", "s3cret"], "");
    assert!(!error.contains("s3cret"), "{error}");
    let error = instance.refused(&["admin", "create", "root"], "\n");
    assert!(error.contains("can't be empty"), "{error}");

    let file = dir.path().join("password");
    std::fs::write(&file, "from a file\r\n").unwrap();
    instance.ok(
        &["admin", "create", "root", "--password-file", &file.to_string_lossy()],
        "",
    );
    let ctx = instance.ctx().await;
    let (root, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "root")
        .await
        .unwrap();
    let hash = root.unwrap().password_hash.unwrap();
    assert!(gitquarry_auth_crypto::password::verify_password("from a file", &hash));
}

#[tokio::test]
async fn admin_create_refuses_what_the_users_page_would() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");

    let error = instance.refused(&["admin", "create", "root"], "pw");
    assert!(error.contains("already taken"), "{error}");
    let error = instance.refused(&["admin", "create", "a/b"], "pw");
    assert!(error.contains("invalid username"), "{error}");
    let error = instance.refused(&["admin", "create", "eve", "--email", "nowhere"], "pw");
    assert!(error.contains("invalid email"), "{error}");
    let ctx = instance.ctx().await;
    assert_eq!(access::list_usernames(ctx.backend().as_ref()).await.unwrap(), ["root"]);
}

#[tokio::test]
async fn admin_create_refuses_a_name_whose_deleted_account_left_repos() {
    use gitquarry_core::storage::entities::OwnerRef;
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let ctx = instance.ctx().await;
    let ana = gitquarry_test_support::account(&ctx, "ana", None).await;
    let owner = Some(OwnerRef::User(ana.uid));
    let created = repo::create(&ctx, "ana/secret", None, owner, None, Visibility::Private).await;
    assert!(created.unwrap().is_some());
    gitquarry_core::auth::domain::user::delete(&ctx, "ana").await.unwrap();

    let error = instance.refused(&["admin", "create", "ana"], "pw");
    assert!(error.contains("left repos under 'ana/'"), "{error}");
    let ctx = instance.ctx().await;
    assert_eq!(access::list_usernames(ctx.backend().as_ref()).await.unwrap(), ["root"]);
}

#[tokio::test]
async fn admin_create_takes_one_public_key_and_says_nothing_of_a_private_one() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    let private = dir.path().join("key");
    let public = ssh_key(&private);
    let line = std::fs::read_to_string(&public).unwrap();
    let create = |name: &str, rest: &[&str]| {
        let mut args = vec!["admin", "create", name];
        args.extend_from_slice(rest);
        instance.refused(&args, "pw")
    };

    let error = create("root", &["--pubkey-file", &private.to_string_lossy()]);
    let secret = std::fs::read_to_string(&private).unwrap();
    let body = secret.lines().nth(1).unwrap();
    assert!(error.contains("not one OpenSSH public key"), "{error}");
    assert!(!error.contains(body), "{error}");
    let error = create("root", &["--pubkey", &line, "--pubkey-file", &public]);
    assert!(error.contains("given once"), "{error}");

    instance.ok(&["admin", "create", "root", "--pubkey", &line], "pw");
    let ctx = instance.ctx().await;
    let (root, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "root")
        .await
        .unwrap();
    assert_eq!(root.unwrap().pubkeys, [line.trim()]);
    let error = create("other", &["--pubkey", &line]);
    assert!(error.contains("ssh key is already taken"), "{error}");
}

#[tokio::test]
async fn tokens_are_created_listed_and_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let ctx = instance.ctx().await;
    gitquarry_test_support::user(&ctx, "bob", false).await;
    let owner = repo::resolve_owner_ref(&ctx, "root").await.unwrap();
    repo::create(&ctx, "root/hidden", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();

    let git_token = [
        "token",
        "create",
        "--user",
        "root",
        "--label",
        "ci",
        "--repo",
        "root/hidden:developer",
        "--show",
    ];
    let out = instance.run(&git_token, "");
    let secret = String::from_utf8(out.stdout).unwrap();
    assert!(secret.starts_with("gqpat_") && secret.lines().count() == 1, "{secret}");
    let shown = String::from_utf8(out.stderr).unwrap();
    assert!(!shown.contains(secret.trim()), "the token is in the log too: {shown}");
    let api_token = [
        "token",
        "create",
        "--user",
        "root",
        "--label",
        "agent",
        "--scope",
        "repo:read",
        "--repo",
        "root/hidden:reporter",
        "--path",
        "root/hidden:docs",
        "--expires-days",
        "7",
        "--show",
    ];
    instance.ok(&api_token, "");

    let list = instance.ok(&["token", "list", "--user", "root"], "");
    let rows: Vec<Vec<&str>> = list.lines().skip(1).map(|line| line.split('\t').collect()).collect();
    assert_eq!(rows.len(), 2, "{list}");
    assert!(!list.contains(secret.trim()), "{list}");
    let ci = rows.iter().find(|row| row[2] == "ci").unwrap();
    assert_eq!(ci[1..5], ["git", "ci", "-", "root/hidden:developer"]);
    let agent = rows.iter().find(|row| row[2] == "agent").unwrap();
    let read = "contents:read,merge_requests:read,releases:read";
    assert_eq!(agent[1..5], ["api", "agent", read, "root/hidden:reporter"]);

    // Someone else's token is not bob's to lose.
    let error = instance.refused(&["token", "revoke", ci[0], "--user", "bob"], "");
    assert!(error.contains("has no token"), "{error}");
    instance.ok(&["token", "revoke", ci[0], "--user", "root"], "");
    let list = instance.ok(&["token", "list", "--user", "root"], "");
    assert!(!list.contains(ci[0]) && list.contains(agent[0]), "{list}");

    let entries = audit_entries(&instance).await;
    let of = |action: &str| entries.iter().filter(|e| e.action == action).count();
    assert_eq!((of("pat.create"), of("pat.revoke")), (2, 1));
    assert!(entries.iter().all(|e| !format!("{:?}", e.detail).contains("gqpat_")));
    let made = entries
        .iter()
        .find(|e| e.action == "pat.create" && e.target == agent[0])
        .unwrap();
    let hidden = settings::resolve_repo_name(ctx.backend().as_ref(), &ctx.cipher, "root/hidden").await;
    let hidden = hidden.unwrap().unwrap();
    let detail = made.detail.as_deref().unwrap();
    for part in [
        " by=operator; grant: kind=api label=\"agent\" class=normal ".to_string(),
        " permissions=contents:read,merge_requests:read,releases:read create_in=none ".to_string(),
        format!(" repos=[{hidden}:reporter in {{\"docs\"}}] "),
        format!(" expires_at={}", agent[6]),
    ] {
        assert!(detail.contains(&part), "no {part:?} in {detail}");
    }
    let revoked = entries.iter().find(|e| e.action == "pat.revoke").unwrap();
    let detail = revoked.detail.as_deref().unwrap();
    for part in [
        format!("token={} owner=", ci[0]),
        " by=operator; grant: kind=git label=\"ci\" class=normal ".to_string(),
        format!(" repos=[{hidden}:developer] namespaces=[] expires_at={}", ci[6]),
    ] {
        assert!(detail.contains(&part), "no {part:?} in {detail}");
    }
}

#[tokio::test]
async fn token_create_refuses_what_the_account_page_would() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let ctx = instance.ctx().await;
    gitquarry_test_support::user(&ctx, "bob", false).await;
    let owner = repo::resolve_owner_ref(&ctx, "root").await.unwrap();
    repo::create(&ctx, "root/hidden", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();

    let create = |user: &str, rest: &[&str]| {
        let mut args = vec!["token", "create", "--user", user, "--label", "t", "--show"];
        args.extend_from_slice(rest);
        instance.refused(&args, "")
    };
    // A repo bob can't open reads like one that doesn't exist.
    let hidden = create("bob", &["--repo", "root/hidden:reporter"]);
    let missing = create("bob", &["--repo", "root/missing:reporter"]);
    assert!(
        hidden.contains("there is no repo 'root/hidden' that 'bob' can open"),
        "{hidden}"
    );
    assert!(
        missing.contains("there is no repo 'root/missing' that 'bob' can open"),
        "{missing}"
    );

    for (rest, why) in [
        (&["--repo", "root/hidden:reporter", "--no-expiry"][..], "must expire"),
        (
            &["--repo", "root/hidden:reporter", "--expires-days", "9999"],
            "at most 365 days",
        ),
        (
            &[
                "--repo",
                "root/hidden:owner",
                "--scope",
                "repo:admin",
                "--expires-days",
                "91",
            ],
            "at most 90 days",
        ),
        (&["--scope", "admin:read", "--expires-days", "31"], "at most 30 days"),
        (&["--scope", "admin:read", "--no-expiry"], "at most 30 days"),
        (&["--repo", "root/hidden:king"], "invalid permission"),
        (
            &["--repo", "root/hidden:reporter", "--path", "root/hidden:docs"],
            "needs an API token",
        ),
        (&["--scope", "repo:read"], "needs at least one repo"),
        (&["--scope", "repo:everything"], "unknown scope"),
        (&[], "needs at least one repo scope"),
    ] {
        let error = create("root", rest);
        assert!(error.contains(why), "{rest:?}: {error}");
    }
    let error = create("nobody", &["--scope", "account:read"]);
    assert!(error.contains("no account is called 'nobody'"), "{error}");
}

/// It names no repo, so it can be made on an instance that has none.
#[tokio::test]
async fn a_token_that_only_creates_repos_is_made_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let ctx = instance.ctx().await;
    gitquarry_test_support::user(&ctx, "bob", false).await;
    let backend = ctx.backend();
    let (bob, _) = access::get_user(backend.as_ref(), &ctx.cipher, "bob").await.unwrap();
    group_of(&ctx, &bob.unwrap().uid, "team", None).await;
    let (root, _) = access::get_user(backend.as_ref(), &ctx.cipher, "root").await.unwrap();
    group_of(&ctx, &root.unwrap().uid, "ops", None).await;

    let args = |rest: &str| {
        let line = format!("token create --user bob --show {rest}");
        line.split(' ').map(str::to_string).collect::<Vec<_>>()
    };
    let run = |rest: &str| {
        let args = args(rest);
        instance.ok(&args.iter().map(String::as_str).collect::<Vec<_>>(), "")
    };
    run("--label a --scope repo:create");
    run("--label b --scope repo:create --create-in team --create-in bob");
    run("--label c --scope repo:create --scope repo:write --add-created");
    let list = || instance.ok(&["token", "list", "--user", "bob"], "");
    let rows = |list: &str| {
        let row = |line: &str| line.split('\t').map(str::to_string).collect::<Vec<_>>();
        let mut rows: Vec<_> = list.lines().skip(1).map(row).collect();
        rows.sort_by(|a, b| a[2].cmp(&b[2]));
        rows
    };
    let table = list();
    assert!(
        table
            .lines()
            .next()
            .unwrap()
            .ends_with("\tcreates_in\tpackages_in\tgroups_in\tgroups"),
        "{table}"
    );
    let made = rows(&table);
    assert_eq!((made[0][3].as_str(), made[0][8].as_str()), ("repo:create", "own"));
    let mut places: Vec<_> = made[1][8].split(',').collect();
    places.sort_unstable();
    assert_eq!(places, ["bob", "team"]);
    let wrote = "contents:write,merge_requests:write,releases:write,fork:write,repo:create";
    assert_eq!(made[2][3], wrote);

    for (rest, why) in [
        (
            "--label d --scope repo:create --create-in ops",
            "'bob' owns no namespace called 'ops'",
        ),
        (
            "--label d --scope repo:create --create-in none",
            "'bob' owns no namespace called 'none'",
        ),
        (
            "--label d --scope repo:read --create-in team",
            "--create-in needs the permission repo:create",
        ),
        ("--label d --add-created", "--add-created needs the permission"),
        ("--label d --scope repo:create --scope repo:write", "at least one repo"),
        ("--label d --scope repo:create --expires-days 91", "at most 90 days"),
    ] {
        let args = args(rest);
        let error = instance.refused(&args.iter().map(String::as_str).collect::<Vec<_>>(), "");
        assert!(error.contains(why), "{rest}: {error}");
    }

    let uid = made[1][0].as_str();
    let edit = ["token", "edit", uid, "--user", "bob", "--scope", "repo:create"];
    let error = instance.refused(&edit, "");
    assert!(error.contains("--yes"), "{error}");
    instance.ok(&[&edit[..], &["--create-in", "team"]].concat(), "");
    assert_eq!(rows(&list())[1][8], "team");
}

#[tokio::test]
async fn a_packages_token_is_told_whose_packages_it_reaches() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let ctx = instance.ctx().await;
    gitquarry_test_support::user(&ctx, "bob", false).await;
    let (root, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "root")
        .await
        .unwrap();
    let root = root.unwrap().uid;
    let team = group_of(&ctx, &root, "team", None).await;
    set_role(&ctx, &team, "bob", Some("developer")).await;
    group_of(&ctx, &root, "ops", None).await;

    let line = |line: &str| line.split(' ').map(str::to_string).collect::<Vec<_>>();
    let create = |rest: &str| line(&format!("token create --user bob --show --label t --scope {rest}"));
    let ok = |args: Vec<String>| instance.ok(&args.iter().map(String::as_str).collect::<Vec<_>>(), "");
    let refused = |args: Vec<String>| instance.refused(&args.iter().map(String::as_str).collect::<Vec<_>>(), "");
    let rows = || {
        let table = ok(line("token list --user bob"));
        let row = |line: &str| line.split('\t').map(str::to_string).collect::<Vec<_>>();
        table.lines().skip(1).map(row).collect::<Vec<_>>()
    };

    for (rest, why) in [
        (
            "packages:write",
            "needs --packages-in NAMESPACE, or --packages-anywhere",
        ),
        (
            "packages:write --packages-in team --packages-anywhere",
            "one and not the other",
        ),
        (
            "packages:read --packages-in ops",
            "'bob' is in no namespace called 'ops'",
        ),
        (
            "packages:read --packages-in none",
            "'bob' is in no namespace called 'none'",
        ),
        (
            "packages:read --packages-in root",
            "'bob' is in no namespace called 'root'",
        ),
        ("account:read --packages-in team", "need packages:read"),
        ("account:read --packages-anywhere", "need packages:read"),
    ] {
        let error = refused(create(rest));
        assert!(error.contains(why), "{rest}: {error}");
    }
    assert!(rows().is_empty());

    ok(create("packages:write --packages-in team --packages-in bob"));
    let made = rows().remove(0);
    let mut places: Vec<_> = made[9].split(',').collect();
    places.sort_unstable();
    assert_eq!((made[3].as_str(), places), ("packages:write", vec!["bob", "team"]));

    let edit = |rest: &str| {
        line(&format!(
            "token edit {} --user bob --scope packages:write {rest}",
            made[0]
        ))
    };
    ok(edit("--packages-in team"));
    assert_eq!(rows()[0][9], "team");
    let error = refused(edit("--packages-anywhere"));
    assert!(error.contains("--yes"), "{error}");
    ok(edit("--packages-anywhere --yes"));
    assert_eq!(rows()[0][9], "own");
}

#[tokio::test]
async fn token_edit_changes_what_is_given_and_asks_before_giving_more() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let ctx = instance.ctx().await;
    let owner = repo::resolve_owner_ref(&ctx, "root").await.unwrap();
    repo::create(&ctx, "root/proj", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let create = "token create --user root --label agent --scope repo:write --repo root/proj:developer --path root/proj:src --show";
    let secret = instance.ok(&create.split(' ').collect::<Vec<_>>(), "");
    let row = || {
        let list = instance.ok(&["token", "list", "--user", "root"], "");
        let row: Vec<String> = list.lines().nth(1).unwrap().split('\t').map(str::to_string).collect();
        row
    };
    let uid = row()[0].clone();
    let edit = |rest: &'static str| {
        let mut args = vec!["token", "edit", uid.as_str(), "--user", "root"];
        args.extend(rest.split(' '));
        args
    };

    let done = instance.ok(&edit("--label ci --scope repo:read --repo root/proj:reporter"), "");
    let read = "contents:read,merge_requests:read,releases:read";
    let write = "contents:write,merge_requests:write,releases:write,fork:write";
    assert!(done.contains(&format!("permissions: {write} -> {read}")), "{done}");
    assert_eq!(row()[2..5], ["ci", read, "root/proj:reporter"]);

    for wider in ["--scope repo:write", "--whole-repo root/proj", "--expires-days 200"] {
        let error = instance.refused(&edit(wider), "");
        assert!(error.contains("--yes") && error.contains(" -> "), "{wider}: {error}");
    }
    assert_eq!(row()[3], read);
    instance.ok(&edit("--scope repo:write --whole-repo root/proj --yes"), "");
    assert_eq!(row()[3], write);

    let ctx = instance.ctx().await;
    let token = access::resolve_by_secret(ctx.backend().as_ref(), &ctx.cipher, secret.trim())
        .await
        .unwrap()
        .expect("the same secret");
    assert!(token.api.unwrap().paths.is_empty());

    for (rest, why) in [
        ("--expires-days 9999 --yes", "at most 365 days"),
        ("--no-expiry --yes", "must expire"),
        ("--scope repo:admin --expires-days 91 --yes", "at most 90 days"),
        ("--scope admin:write --expires-days 31 --yes", "at most 30 days"),
        ("--repo root/none:reporter", "there is no repo"),
        ("--path root/proj:docs --whole-repo root/proj", "one of them"),
    ] {
        let error = instance.refused(&edit(rest), "");
        assert!(error.contains(why), "{rest}: {error}");
    }
    let error = instance.refused(&["token", "revoke", &uid, "--user", "root", "--yes"], "");
    assert!(error.contains("unexpected argument"), "{error}");

    let entries = audit_entries(&instance).await;
    let edits: Vec<_> = entries.iter().filter(|e| e.action == "pat.edit").collect();
    assert_eq!(edits.len(), 2);
    let widened = |entry: &&AuditEntry| entry.detail.as_deref().unwrap().contains("widened=true by=operator ");
    assert_eq!(edits.iter().copied().filter(|e| widened(e)).count(), 1);
    assert!(edits.iter().all(|e| e.actor == "operator" && e.target == uid));
    assert!(
        edits
            .iter()
            .all(|e| e.detail.as_deref().unwrap().contains("; grant: kind=api label=\"ci\" "))
    );
}

/// The command has checked the name by the time it reserves it, and checks it
/// again once the account exists: a repo that takes it in between undoes the
/// creation. Another process can't be stopped there, so a name whose repo came
/// too late is followed by another try.
#[tokio::test(flavor = "multi_thread")]
async fn the_tokens_an_undone_admin_create_revoked_are_audited() {
    const TRIES: usize = 20;
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    let ctx = instance.ctx().await;
    let tokens = s3db::Collection::new(".conf/tokens").without_history();
    for attempt in 0..TRIES {
        let name = format!("root{attempt}");
        let token = serde_json::json!({ "uid": name, "owner": name, "token_hash": "0".repeat(64) });
        let stored = tokens.put(ctx.backend.as_ref(), &ctx.cipher, &name, &token, None).await;
        assert_eq!(stored.unwrap(), gitquarry_core::storage::Cas::Ok);
        let reservation = access::namespace_reservation_key(&name).unwrap();
        let (bucket, cipher, taken) = (ctx.backend(), std::sync::Arc::clone(&ctx.cipher), name.clone());
        let repo = tokio::spawn(async move {
            while bucket.get(&reservation).await.unwrap().1.is_none() {
                tokio::task::yield_now().await;
            }
            let uid = Uid::new();
            let live = |_: &_| std::future::ready(Ok(true));
            settings::claim_repo_name_self_healing(bucket.as_ref(), &cipher, &taken, &uid, live).await
        });

        let out = instance.run(&["admin", "create", &name], "pw");
        assert!(repo.await.unwrap().unwrap());
        if out.status.success() {
            continue;
        }

        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("already taken"), "{error}");
        let entries = audit_entries(&instance).await;
        let revoked = entries
            .iter()
            .find(|e| e.action == "federation_token.revoke" && e.target == name);
        let revoked = revoked.unwrap_or_else(|| panic!("{entries:?}"));
        assert_eq!(revoked.actor, "operator");
        assert_eq!(revoked.detail.as_deref(), Some(format!("owner={name}").as_str()));
        return;
    }
    panic!("no repo took a name in time in {TRIES} tries");
}

#[tokio::test]
async fn the_config_flag_names_the_file_for_init_admin_and_token() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    let config = instance.config().to_string_lossy().into_owned();
    let joined = format!("--config={config}");
    let password = dir.path().join("password");
    std::fs::write(&password, PASSWORD).unwrap();
    let password = password.to_string_lossy().into_owned();
    // Only the flag leads to the config: the variable names a file that isn't there.
    let run = |args: &[&str]| {
        let out = instance
            .command(args)
            .env("GITQUARRY_CONFIG", dir.path().join("absent.toml"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    run(&["init", "--config", &config]);
    run(&["admin", "create", "root", "--password-file", &password, &joined]);
    let token = run(&[
        "token",
        "create",
        "--user",
        "root",
        "--label",
        "ci",
        "--scope",
        "account:read",
        "--show",
        "--config",
        &config,
    ]);
    assert!(!token.trim().is_empty());

    let error = instance.refused(&["init", "--config"], "");
    assert!(error.contains("--config needs a path"), "{error}");
    let error = instance.refused(&["init", "--config", &config, &joined], "");
    assert!(error.contains("given twice"), "{error}");
}
