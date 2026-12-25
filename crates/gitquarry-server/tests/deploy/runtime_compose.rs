//! `scripts/deploy/runtime-compose.sh` with a stand-in `podman` that records
//! each call, so no container is involved.

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

const SCRIPTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/deploy");
const COMPOSE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/docker-compose.bluegreen.yml");
const ALL_GREEN: &str = "gitquarry-tracker-green gitquarry-artifacts-green gitquarry-federation-green";

/// Runs one adapter verb with `RUNTIME_MODULES=modules`, and returns its exit
/// code and the engine calls, one per line: the image it was given (`-` for
/// none), then the arguments after `compose -p PROJECT -f FILE`.
fn adapter(modules: &str, args: &[&str]) -> (Option<i32>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let engine = dir.path().join("podman");
    std::fs::write(
        &engine,
        "#!/bin/sh\nshift 5\nprintf '%s %s\\n' \"${GITQUARRY_IMAGE:--}\" \"$*\" >>\"$CALLS\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o755)).unwrap();
    let calls = dir.path().join("calls");
    let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap());
    let out = Command::new("sh")
        .arg(format!("{SCRIPTS}/runtime-compose.sh"))
        .args(args)
        .env("PATH", path)
        .env("CALLS", &calls)
        .env("RUNTIME_ENGINE", "podman")
        .env("RUNTIME_COMPOSE_FILE", COMPOSE)
        .env("RUNTIME_TRAEFIK_FILE", dir.path().join("traefik.yml"))
        .env("RUNTIME_HOST", "git.example.com")
        .env("RUNTIME_MODULES", modules)
        .env_remove("RUNTIME_PROJECT")
        .env_remove("GITQUARRY_IMAGE")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let calls = std::fs::read_to_string(calls).unwrap_or_default();
    (out.status.code(), calls.lines().map(str::to_owned).collect())
}

#[test]
fn start_removes_a_colours_old_modules_before_its_core_and_recreates_the_configured_ones() {
    let (code, calls) = adapter("tracker,federation", &["start", "green", "v1.2.3"]);
    assert_eq!(code, Some(0));
    let profiles = "--profile green --profile modules-green";
    assert_eq!(
        calls,
        [
            // Podman refuses to recreate the core while these exist.
            format!("- {profiles} rm -f -s {ALL_GREEN}"),
            "gitquarry:1.2.3 --profile green up -d --no-deps gitquarry-green".to_owned(),
            format!(
                "gitquarry:1.2.3 {profiles} up -d --no-deps --force-recreate \
                 gitquarry-tracker-green gitquarry-federation-green"
            ),
        ]
    );
}

#[test]
fn start_without_modules_still_removes_the_ones_left_over() {
    let (code, calls) = adapter("", &["start", "green", "v1.2.3"]);
    assert_eq!(code, Some(0));
    assert_eq!(
        calls,
        [
            format!("- --profile green --profile modules-green rm -f -s {ALL_GREEN}"),
            "gitquarry:1.2.3 --profile green up -d --no-deps gitquarry-green".to_owned(),
        ]
    );
}

#[test]
fn stopping_reaches_every_module_and_the_core_first() {
    let modules = format!("- --profile green --profile modules-green stop {ALL_GREEN}");
    let (code, calls) = adapter("tracker", &["stop", "green"]);
    assert_eq!(code, Some(0));
    assert_eq!(
        calls,
        ["- --profile green stop gitquarry-green".to_owned(), modules.clone()]
    );
    let (code, calls) = adapter("tracker", &["stop-modules", "green"]);
    assert_eq!(code, Some(0));
    assert_eq!(calls, [modules]);
}

#[test]
fn start_modules_leaves_the_core_alone() {
    let (code, calls) = adapter("federation", &["start-modules", "blue", "v1.2.3"]);
    assert_eq!(code, Some(0));
    assert_eq!(
        calls,
        ["gitquarry:1.2.3 --profile blue --profile modules-blue up -d --no-deps gitquarry-federation-blue"]
    );
}

#[test]
fn an_unknown_module_reaches_no_container() {
    let (code, calls) = adapter("tracker,cicd", &["stop", "blue"]);
    assert_eq!(code, Some(2));
    assert!(calls.is_empty(), "{calls:?}");
}

#[test]
fn the_compose_file_has_every_service_the_adapter_names() {
    let compose = std::fs::read_to_string(COMPOSE).unwrap();
    for colour in ["blue", "green"] {
        let (_, calls) = adapter("tracker,artifacts,federation", &["stop", colour]);
        let services: Vec<&str> = calls
            .iter()
            .flat_map(|call| call.split(' '))
            .filter(|word| word.starts_with("gitquarry-"))
            .collect();
        assert_eq!(services.len(), 4, "{calls:?}");
        for service in services {
            assert!(compose.contains(&format!("\n  {service}:\n")), "{service}");
        }
    }
}
