//! What `cargo build -p gitquarry --no-default-features` leaves out, as cargo
//! resolves it: features add up over the graph, so one crate asking for a
//! default brings it back for the whole binary.

use std::process::Command;

fn features_of_core(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO"))
        .args(["tree", "--offline", "--locked", "--package", "gitquarry"])
        .args(["--edges", "normal", "--prefix", "none", "--format", "{p} [{f}]"])
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let tree = String::from_utf8(out.stdout).unwrap();
    let line = tree.lines().find(|line| line.starts_with("gitquarry-core ")).unwrap();
    // Without the package, which names the directory the workspace is in.
    line.rsplit_once('[').unwrap().1.to_string()
}

#[test]
fn a_server_without_the_tracker_has_none_in_core_either() {
    assert!(features_of_core(&[]).contains("tracker"));
    let minimal = features_of_core(&["--no-default-features"]);
    assert!(!minimal.contains("tracker"), "{minimal}");
}
