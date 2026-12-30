//! The real server with `[web] enabled = false`: a first start never opens the
//! setup wizard but names the commands that replace it, and once they ran it
//! serves programs and no page.

use crate::instance::{Instance, Server, ssh_key};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::list_all_keys;
use gitquarry_test_support::module_process::free_port;
use gitquarry_test_support::{Work, files_backend};

const NO_UI: &str = "[web]\nenabled = false\n";

/// A start that must fail by itself: with a wizard it would serve for ever.
fn failed_start(instance: &Instance, args: &[&str], env: &[(&str, &str)]) -> String {
    let web = format!("127.0.0.1:{}", free_port());
    let mut command = std::process::Command::new("timeout");
    command.arg("300").arg(env!("CARGO_BIN_EXE_gitquarry"));
    let out = command
        .args(["--web-bind", &web])
        .args(args)
        .env("GITQUARRY_CONFIG", instance.config())
        .env("XDG_DATA_HOME", instance.root.join("data"))
        .env("XDG_CACHE_HOME", instance.root.join("cache"))
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let log = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{log}");
    assert!(!log.contains("/_setup"), "the wizard started: {log}");
    log
}

#[tokio::test]
async fn a_first_start_names_the_commands_instead_of_opening_the_wizard() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), NO_UI);

    let log = failed_start(&instance, &[], &[]);
    assert!(log.contains("bucket 'main' is not initialised"), "{log}");
    assert!(
        log.contains("`gitquarry init`") && log.contains("`gitquarry admin create NAME`"),
        "{log}"
    );
    let keys = list_all_keys(files_backend(&instance.bucket()).as_ref(), "")
        .await
        .unwrap();
    assert!(keys.is_empty(), "the refused start wrote {keys:?}");

    instance.ok(&["init"], "");
    let log = failed_start(&instance, &[], &[]);
    assert!(log.contains("bucket 'main' has no user yet"), "{log}");
    assert!(log.contains("`gitquarry admin create NAME`"), "{log}");
}

/// The key has to count before there is a file to put it in, or a container
/// started without its config would open the wizard after all.
#[test]
fn without_a_config_file_the_flag_and_the_variable_count() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    std::fs::remove_file(instance.config()).unwrap();
    for (args, env) in [
        (&["--set", "web.enabled=false"][..], &[][..]),
        (&[], &[("GITQUARRY__WEB__ENABLED", "false")]),
    ] {
        let log = failed_start(&instance, args, env);
        assert!(log.contains("there is no config at"), "{log}");
        assert!(log.contains("`gitquarry init`"), "{log}");
        assert!(!instance.config().exists());
    }
}

/// Until the wizard has written a file nothing else would tell the operator
/// that what they set for new repos isn't what is in force.
#[test]
fn without_a_config_file_a_bad_override_of_who_may_create_repos_stops_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    std::fs::remove_file(instance.config()).unwrap();
    for (key, value, named) in [
        ("GITQUARRY__PUSH_CREATE_VISIBILITY", "secret", "push_create"),
        ("GITQUARRY__ALLOW_PUSH_CREATE", "never", "push_create"),
        ("GITQUARRY__MAX_REPOS_PER_ACCOUNT", "many", "max_repos_per_account"),
    ] {
        let log = failed_start(&instance, &[], &[(key, value)]);
        assert!(log.contains(named), "{log}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn after_the_commands_the_server_serves_programs_and_no_page() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), NO_UI);
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let create = [
        "token",
        "create",
        "--user",
        "root",
        "--label",
        "t",
        "--scope",
        "admin:read",
        "--show",
    ];
    let token = instance.ok(&create, "");

    let server = Server::start(&instance, free_port());
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let get = |path: &str| http.get(format!("{}{path}", server.url()));

    assert_eq!(get("/_healthz").send().await.unwrap().status(), 200);
    assert_eq!(get("/_metrics").send().await.unwrap().status(), 200);
    let whoami = get("/_api/v1/whoami").bearer_auth(token.trim()).send().await.unwrap();
    assert_eq!(whoami.status(), 200);
    assert!(whoami.text().await.unwrap().contains("root"));
    for page in ["/", "/_login", "/_setup", "/_bootstrap", "/_users", "/_assets/app.js"] {
        assert_eq!(get(page).send().await.unwrap().status(), 404, "{page}");
    }
    assert_eq!(get("/_license").send().await.unwrap().status(), 200);
    let log = std::fs::read_to_string(instance.root.join("server.log")).unwrap();
    assert!(!log.contains("_bootstrap"), "{log}");
    assert!(log.contains("without the web UI"), "{log}");
}

/// Pushes one commit over ssh to `repo`, as whoever `key` belongs to.
async fn push(server: &Server, key: &std::path::Path, repo: &str) -> std::process::Output {
    let work = Work::new().await;
    work.commit(&[("README", "first\n")], "first").await;
    std::process::Command::new("timeout")
        .args(["300", "git", "push"])
        .arg(format!("ssh://git@127.0.0.1:{}/{repo}", server.ssh_port))
        .arg("HEAD:refs/heads/main")
        .current_dir(work.path())
        .env(
            "GIT_SSH_COMMAND",
            format!(
                "ssh -F /dev/null -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
                key.display()
            ),
        )
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_creates_a_repo_only_where_allowed_and_private_unless_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), NO_UI);
    let key = dir.path().join("key");
    let pubkey = ssh_key(&key);
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root", "--pubkey-file", &pubkey], "pw");

    for (repo, set, expected) in [
        ("root/refused", &[][..], None),
        (
            "root/allowed",
            &["--set", "allow_push_create=true"],
            Some(Visibility::Private),
        ),
        (
            "root/chosen",
            &[
                "--set",
                "allow_push_create=true",
                "--set",
                "push_create_visibility=limited",
            ],
            Some(Visibility::Limited),
        ),
    ] {
        let server = Server::start_with(&instance, free_port(), set);
        let out = push(&server, &key, repo).await;
        drop(server);

        let log = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), expected.is_some(), "{repo}: {log}");
        let created = instance.ctx().await.resolve_repo(repo).await.unwrap();
        let visibility = match created {
            Some(created) => Some(created.remote.get_repo_config().await.unwrap().0.visibility),
            None => None,
        };
        assert_eq!(visibility, expected, "{repo}");
        if expected.is_none() {
            // Not an auth or transport failure: OpenSSH drops the reason itself.
            assert!(log.contains("exec request failed"), "{log}");
        }
    }
}

/// The way to a first repo that docs/operations.md gives: a repo-bound token
/// needs a repo to name, so it can't be the token that creates the first one.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_instance_reaches_its_first_repo_without_a_page() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), NO_UI);
    let config = std::fs::read_to_string(instance.config()).unwrap();
    std::fs::write(instance.config(), format!("allow_push_create = true\n{config}")).unwrap();
    let key = dir.path().join("key");
    let pubkey = ssh_key(&key);
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root", "--pubkey-file", &pubkey], "pw");

    let server = Server::start(&instance, free_port());
    let push = push(&server, &key, "root/first").await;
    assert!(push.status.success(), "{}", String::from_utf8_lossy(&push.stderr));

    let create = [
        "token",
        "create",
        "--user",
        "root",
        "--label",
        "setup",
        "--scope",
        "repo:admin",
        "--repo",
        "root/first:owner",
        "--show",
    ];
    let token = instance.ok(&create, "");
    let second = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("{}/_api/v1/repos", server.url()))
        .bearer_auth(token.trim())
        .header("content-type", "application/json")
        .body(serde_json::json!({"name": "second"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 201, "{}", second.text().await.unwrap());
}

/// The key has to get from the command line to where repos are created, for a
/// user who is no admin.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_server_holds_an_account_to_the_repo_limit_it_was_given() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), NO_UI);
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    gitquarry_test_support::account(&instance.ctx().await, "alice", None).await;
    // The operator's own commands have no limit, but what they make counts.
    instance.ok(&["repo", "create", "alice/first"], "");
    let create = [
        "token",
        "create",
        "--user",
        "alice",
        "--label",
        "t",
        "--scope",
        "repo:write",
        "--repo",
        "alice/first:owner",
        "--show",
    ];
    let token = instance.ok(&create, "");
    let server = Server::start_with(&instance, free_port(), &["--set", "max_repos_per_account=2"]);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let repo = instance
        .ctx()
        .await
        .resolve_repo("alice/first")
        .await
        .unwrap()
        .unwrap()
        .uid;

    for (name, status) in [("second", 201), ("third", 403)] {
        let answer = http
            .post(format!("{}/_api/v1/repos/{repo}/forks", server.url()))
            .bearer_auth(token.trim())
            .header("content-type", "application/json")
            .body(serde_json::json!({"name": name}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), status, "{name}: {}", answer.text().await.unwrap());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_misspelt_config_key_is_logged_and_the_server_starts() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), &format!("{NO_UI}[hooks]\nlog_max_mb = 1\n"));
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");

    let _server = Server::start(&instance, free_port());

    let log = std::fs::read_to_string(instance.root.join("server.log")).unwrap();
    let warned = |line: &str| line.contains("WARN") && line.contains("hooks.log_max_mb");
    assert!(log.lines().any(warned), "{log}");
}
