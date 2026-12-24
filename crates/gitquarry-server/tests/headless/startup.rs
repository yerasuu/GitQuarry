//! The real server with `[web] enabled = false`: a first start never opens the
//! setup wizard but names the commands that replace it, and once they ran it
//! serves programs and no page.

use crate::instance::{Instance, Server};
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

/// The way to a first repo that docs/operations.md gives: a repo-bound token
/// needs a repo to name, so it can't be the token that creates the first one.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_instance_reaches_its_first_repo_without_a_page() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), NO_UI);
    let config = std::fs::read_to_string(instance.config()).unwrap();
    std::fs::write(instance.config(), format!("allow_push_create = true\n{config}")).unwrap();
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let token = |user: &str, rest: &[&str]| {
        let mut args = vec!["token", "create", "--user", user, "--label", "setup"];
        args.extend_from_slice(rest);
        instance.ok(&args, "").trim().to_string()
    };
    let users = token("root", &["--scope", "admin:write"]);

    let key = dir.path().join("key");
    let keygen = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "alice", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(keygen.success());
    let pubkey = std::fs::read_to_string(key.with_extension("pub")).unwrap();

    let server = Server::start(&instance, free_port());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let post = |path: &str, token: &str, body: serde_json::Value| {
        http.post(format!("{}{path}", server.url()))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };
    let alice = serde_json::json!({"username": "alice", "is_admin": true, "pubkey": pubkey.trim()});
    let created = post("/_api/v1/users", &users, alice).await.unwrap();
    assert_eq!(created.status(), 201, "{}", created.text().await.unwrap());

    let work = Work::new().await;
    work.commit(&[("README", "first\n")], "first").await;
    let push = std::process::Command::new("timeout")
        .args(["300", "git", "push"])
        .arg(format!("ssh://git@127.0.0.1:{}/alice/first", server.ssh_port))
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
        .unwrap();
    assert!(push.status.success(), "{}", String::from_utf8_lossy(&push.stderr));

    let repos = token("alice", &["--scope", "repo:admin", "--repo", "alice/first:owner"]);
    let second = post("/_api/v1/repos", &repos, serde_json::json!({"name": "second"}))
        .await
        .unwrap();
    assert_eq!(second.status(), 201, "{}", second.text().await.unwrap());
}
