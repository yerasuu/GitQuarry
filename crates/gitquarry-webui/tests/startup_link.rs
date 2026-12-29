//! The file that holds a startup link: private, never written over or through
//! what somebody else put at its path, and gone with its owner.

use gitquarry_webui::webui::startup_link::LinkFile;
use std::os::unix::fs::{PermissionsExt, symlink};

const LINK: &str = "http://0.0.0.0:8080/_setup?token=0123abcd";

#[test]
fn the_link_is_private_and_goes_with_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing/link");
    let file = LinkFile::create(&path, LINK).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{LINK}\n"));
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    drop(file);
    assert!(!path.exists());
}

#[test]
fn a_stale_link_is_replaced_without_keeping_its_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("link");
    std::fs::write(&path, "http://0.0.0.0:8080/_bootstrap?token=ffff\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let _file = LinkFile::create(&path, LINK).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{LINK}\n"));
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn somebody_elses_file_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("link");
    for contents in ["", "notes\n", "http://example.com/?token=ffff\n", &"x".repeat(5000)] {
        std::fs::write(&path, contents).unwrap();
        assert!(LinkFile::create(&path, LINK).is_err(), "{contents:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }
}

#[test]
fn a_symlink_is_neither_followed_nor_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("link");
    let target = dir.path().join("target");
    symlink(&target, &path).unwrap();
    assert!(LinkFile::create(&path, LINK).is_err());
    assert!(!target.exists(), "wrote through a dangling symlink");

    let stale = "http://0.0.0.0:8080/_setup?token=ffff\n";
    std::fs::write(&target, stale).unwrap();
    assert!(LinkFile::create(&path, LINK).is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), stale);
}

/// Two servers started on one path: the first to stop must not take away the
/// link of the other.
#[test]
fn an_owner_deletes_only_its_own_link() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("link");
    let first = LinkFile::create(&path, LINK).unwrap();
    let _second = LinkFile::create(&path, "http://0.0.0.0:8080/_setup?token=beef").unwrap();
    drop(first);
    assert!(std::fs::read_to_string(&path).unwrap().contains("beef"));
}
