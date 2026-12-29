//! `scripts/deploy/deploy.sh` with its compose adapter and a stand-in
//! `docker` that only records its arguments, so no container is involved.
//! Every deploy here fails at the fetch, which still records its outcome.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

const SCRIPTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/deploy");

fn write_mode(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Runs a deploy whose `deploy.conf` has `mode`, and returns its exit code,
/// its output and what reached `docker`, one argument per line.
fn deploy(mode: u32, env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    deploy_with(mode, env, "")
}

/// As `deploy`, with `extra` lines at the end of `deploy.conf`.
fn deploy_with(mode: u32, env: &[(&str, &str)], extra: &str) -> (Option<i32>, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shown = root.display();
    std::fs::create_dir(root.join("state")).unwrap();
    std::fs::write(root.join("state/active"), "blue\n").unwrap();
    std::fs::write(root.join("state/blue.tag"), "v1.0.0\n").unwrap();
    write_mode(
        &root.join("docker"),
        &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" >>{shown}/docker.args\n"),
        0o755,
    );
    write_mode(
        &root.join("deploy.conf"),
        &format!(
            "STATE_DIR={shown}/state\n\
             RUNTIME={SCRIPTS}/runtime-compose.sh\n\
             FETCH=/bin/false\n\
             RELEASE_REPO={shown}\n\
             SIGNERS={shown}/signers\n\
             SMOKE_REPO=deploy/canary\n\
             RUNTIME_COMPOSE_FILE={shown}/compose.yml\n\
             RUNTIME_TRAEFIK_FILE={shown}/traefik.yml\n\
             RUNTIME_HOST=git.example.com\n\
             {extra}"
        ),
        mode,
    );
    let path = format!("{shown}:{}", std::env::var("PATH").unwrap());
    let out = Command::new("sh")
        .arg(format!("{SCRIPTS}/deploy.sh"))
        .arg("--config")
        .arg(root.join("deploy.conf"))
        .args(["--tag", "v1.1.0"])
        .env("PATH", path)
        .env("TMPDIR", root)
        .env_remove("GITQUARRY_ACTOR")
        .env_remove("SUDO_USER")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let docker = std::fs::read_to_string(root.join("docker.args")).unwrap_or_default();
    (out.status.code(), text, docker)
}

fn user_name() -> String {
    let out = Command::new("id").arg("-un").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn a_config_readable_by_everyone_is_refused() {
    let (code, text, docker) = deploy(0o644, &[]);
    assert_eq!(code, Some(2), "{text}");
    assert!(text.contains("config file is readable by everyone"), "{text}");
    assert!(docker.is_empty(), "{docker}");
    for mode in [0o600, 0o640] {
        let (code, text, _) = deploy(mode, &[]);
        assert_eq!(code, Some(1), "{mode:o}: {text}");
    }
}

#[test]
fn a_bad_external_modules_list_is_refused_before_anything_runs() {
    let cases = [
        (
            "EXTERNAL_MODULES=tracker,ci\n",
            "EXTERNAL_MODULES may list only tracker, artifacts and federation",
        ),
        (
            "RUNTIME_MODULES=tracker,artifacts\nEXTERNAL_MODULES=artifacts\n",
            "artifacts is in both RUNTIME_MODULES and EXTERNAL_MODULES",
        ),
    ];
    for (extra, error) in cases {
        let (code, text, docker) = deploy_with(0o600, &[], extra);
        assert_eq!(code, Some(2), "{text}");
        assert!(text.contains(error), "{text}");
        assert!(docker.is_empty(), "{docker}");
    }
    // A valid pair gets as far as the fetch.
    let (code, text, _) = deploy_with(0o600, &[], "RUNTIME_MODULES=tracker\nEXTERNAL_MODULES=federation\n");
    assert_eq!(code, Some(1), "{text}");
}

#[test]
fn the_record_in_the_container_names_who_ran_the_deploy() {
    let user = user_name();
    let cases: [(&[(&str, &str)], &str); 3] = [
        (&[], &user),
        (&[("SUDO_USER", "carol")], "carol"),
        (&[("SUDO_USER", "carol"), ("GITQUARRY_ACTOR", "nightly")], "nightly"),
    ];
    for (env, actor) in cases {
        let (code, text, docker) = deploy(0o600, env);
        assert_eq!(code, Some(1), "{text}");
        assert!(docker.contains("\nrecord-deploy\n"), "{text}\n{docker}");
        assert!(
            docker.contains(&format!("\n-e\nGITQUARRY_ACTOR={actor}\n")),
            "{env:?}:\n{docker}"
        );
    }
}
