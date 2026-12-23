#![cfg(target_os = "linux")]

use gitquarry_test_support::module_process::ModuleProcess;
use gitquarry_test_support::private_file::write_private;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

/// Takes every port the config under `dir` names, as a process that won the
/// race for it would.
fn steal_ports(dir: &Path) {
    let config = dir.join("module.toml");
    std::thread::spawn(move || {
        let mut held = Vec::new();
        loop {
            let port = std::fs::read_to_string(&config).ok().and_then(|text| {
                let (_, rest) = text.split_once("listen = \"127.0.0.1:")?;
                rest.split_once('"')?.0.parse::<u16>().ok()
            });
            if let Some(listener) = port.and_then(|port| TcpListener::bind(("127.0.0.1", port)).ok()) {
                held.push(listener);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });
}

#[test]
#[should_panic(expected = "the module never came up")]
fn a_port_another_process_answers_on_is_not_taken_for_the_module() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("never-listens");
    write_private(&exe, "#!/bin/sh\nexec sleep 1\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    steal_ports(dir.path());

    ModuleProcess::start(
        exe.to_str().unwrap(),
        "UNUSED_CONFIG",
        dir.path(),
        "http://127.0.0.1:1/_internal",
        "",
    );
}
