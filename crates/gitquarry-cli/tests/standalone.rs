//! `gq` with no server to talk to: the tests that also run on Windows, where
//! the server the rest of the suite starts doesn't compile.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

/// `gq args` with its configuration under `home` and nothing of the
/// developer's own.
fn gq(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gq"));
    command
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"));
    // Windows' own libraries don't load without it.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command.output().unwrap()
}

/// A hosts file with a token for each of two servers.
fn logged_in() -> (TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("config").join("gq");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hosts.toml");
    std::fs::write(
        &file,
        "default = \"https://one.example\"\n\n\
         [hosts.\"https://one.example\"]\ntoken = \"gqpat_one\"\nuser = \"alice\"\n\n\
         [hosts.\"https://two.example\"]\ntoken = \"gqpat_two\"\nuser = \"alice\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    (home, file)
}

#[test]
fn it_says_its_version() {
    let home = tempfile::tempdir().unwrap();
    let out = gq(home.path(), &["--version"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn logout_rewrites_the_hosts_file_without_that_host_only() {
    let (home, file) = logged_in();
    let logout = ["auth", "logout", "--host", "https://one.example", "--json"];

    let out = gq(home.path(), &logout);
    assert!(out.status.success(), "{out:?}");
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["logged_out"], true);
    let left = std::fs::read_to_string(&file).unwrap();
    assert!(!left.contains("gqpat_one"), "{left}");
    assert!(left.contains("gqpat_two"), "{left}");
    let files = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
    assert_eq!(files, 1, "a temporary copy with tokens was left behind");

    let again = gq(home.path(), &logout);
    let answer: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(answer["logged_out"], false);
}

#[test]
fn a_command_without_a_login_fails_and_creates_nothing() {
    let home = tempfile::tempdir().unwrap();
    let out = gq(home.path(), &["auth", "status", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(!home.path().join("config").exists());
}
