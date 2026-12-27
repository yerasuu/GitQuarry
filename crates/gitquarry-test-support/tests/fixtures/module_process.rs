//! `ModuleProcess::start` hands out a module only once that very process
//! listens: a test that signals or asks one that lost its port to somebody
//! else would blame the module for it.

#![cfg(target_os = "linux")]

use gitquarry_test_support::module_process::{ModuleProcess, free_port};
use gitquarry_test_support::private_file::write_private;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Takes the port of every config written to `dir` before its module can, and
/// says so in a `stolen-<port>` file.
fn steal_ports(dir: &Path) {
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        loop {
            let config = std::fs::read_to_string(dir.join("module.toml")).unwrap_or_default();
            let port = config
                .lines()
                .find_map(|line| line.strip_prefix("listen = \"127.0.0.1:")?.strip_suffix('"'));
            if let Some(port) = port
                && !dir.join(format!("stolen-{port}")).exists()
                && let Ok(listener) = std::net::TcpListener::bind(format!("127.0.0.1:{port}"))
            {
                held.push(listener);
                std::fs::write(dir.join(format!("stolen-{port}")), "").unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });
}

fn script(dir: &Path, text: &str) -> PathBuf {
    let exe = dir.join("module.sh");
    write_private(&exe, text).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    exe
}

fn start(exe: &Path, dir: &Path) {
    let core = "http://127.0.0.1:1/_internal";
    ModuleProcess::start(exe.to_str().unwrap(), "STOLEN_CONFIG", dir, core, "");
}

#[test]
#[should_panic(expected = "the module never came up")]
fn a_port_another_process_answers_on_is_not_taken_for_the_module() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), "#!/bin/sh\nexec sleep 1\n");
    steal_ports(dir.path());

    start(&exe, dir.path());
}

/// Like a module that is slow to start and then finds its port in use.
const LOSES_ITS_PORT: &str = r#"#!/bin/sh
port=$(sed -n 's/^listen = "127.0.0.1:\([0-9]*\)"$/\1/p' "$STOLEN_CONFIG")
until [ -e "$(dirname "$STOLEN_CONFIG")/stolen-$port" ]; do sleep 0.02; done
sleep 0.4
echo "Address already in use" >&2
exit 1
"#;

#[test]
#[should_panic(expected = "the module never came up")]
fn a_module_that_loses_its_port_is_not_taken_for_the_one_that_holds_it() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), LOSES_ITS_PORT);
    steal_ports(dir.path());

    start(&exe, dir.path());
}

/// Linux refuses to exec a file open for writing, which a script just written
/// can still be: a child forked by another test holds the descriptor until it
/// execs.
#[test]
#[should_panic(expected = "the module never came up")]
fn a_script_still_open_for_writing_is_launched_once_it_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), "#!/bin/sh\nexit 1\n");
    let writer = std::fs::OpenOptions::new().write(true).open(&exe).unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(writer);
    });

    start(&exe, dir.path());
}

/// Other tests of a process spawn children all the time, and each holds the
/// parent's descriptors until it execs.
#[test]
fn a_port_free_port_hands_out_can_be_listened_on_while_processes_are_spawned() {
    let done = Arc::new(AtomicBool::new(false));
    let spawners: Vec<_> = (0..8)
        .map(|_| {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    Command::new("true").status().unwrap();
                }
            })
        })
        .collect();

    // Every port picked keeps a descriptor open, so stay well under the usual limit of 1024.
    let taken = (0..400)
        .filter(|_| std::net::TcpListener::bind(("127.0.0.1", free_port())).is_err())
        .count();

    done.store(true, Ordering::Relaxed);
    for spawner in spawners {
        spawner.join().unwrap();
    }
    assert_eq!(taken, 0, "ports still held after free_port returned them");
}
