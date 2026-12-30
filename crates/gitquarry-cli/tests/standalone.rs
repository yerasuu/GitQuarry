//! `gq` with no server to talk to: the tests that also run on Windows, where
//! the server the rest of the suite starts doesn't compile.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

/// `gq args` with its configuration under `home` and nothing of the
/// developer's own.
fn gq(home: &Path, args: &[&str]) -> Output {
    gq_in(&[("HOME", home), ("XDG_CONFIG_HOME", &home.join("config"))], args)
}

/// `gq args` with `folders` as the only variables that say where its
/// configuration is.
fn gq_in(folders: &[(&str, &Path)], args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gq"));
    command.args(args).env_clear().envs(folders.iter().copied());
    // Windows' own libraries don't load without it.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command.output().unwrap()
}

/// A hosts file with a token for each of two servers.
fn logged_in() -> (TempDir, PathBuf) {
    logged_in_under("config")
}

/// The same with the hosts file under `base` of the temporary home.
fn logged_in_under(base: &str) -> (TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(base).join("gq");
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

#[test]
fn without_xdg_config_home_the_hosts_file_is_in_the_systems_config_folder() {
    let (variable, base) = if cfg!(windows) {
        ("APPDATA", "Roaming")
    } else {
        ("HOME", ".config")
    };
    let (home, file) = logged_in_under(base);
    let folder = if cfg!(windows) {
        home.path().join(base)
    } else {
        home.path().to_path_buf()
    };

    let out = gq_in(&[(variable, &folder)], &["auth", "logout", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let left = std::fs::read_to_string(&file).unwrap();
    assert!(!left.contains("gqpat_one"), "{left}");
}

#[test]
fn without_any_config_folder_the_missing_variables_are_named() {
    let out = gq_in(&[], &["auth", "status", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["error"]["code"], "config");
    let message = answer["error"]["message"].as_str().unwrap();
    let variable = if cfg!(windows) { "APPDATA" } else { "HOME" };
    assert!(
        message.contains("XDG_CONFIG_HOME") && message.contains(variable),
        "{message}"
    );
}

/// `gq` can't check there who else can read the file.
#[cfg(windows)]
mod windows_keeps_tokens_out_of_the_hosts_file {
    use super::*;

    #[test]
    fn a_token_found_there_is_refused_without_printing_it() {
        let (home, _file) = logged_in();
        let out = gq(home.path(), &["auth", "status", "--json"]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let printed = String::from_utf8_lossy(&out.stdout);
        assert!(printed.contains("Credential Manager"), "{printed}");
        assert!(!format!("{out:?}").contains("gqpat_"), "{out:?}");
    }

    #[test]
    fn login_refuses_to_put_one_there() {
        let home = tempfile::tempdir().unwrap();
        let out = gq(
            home.path(),
            &[
                "auth",
                "login",
                "--host",
                "https://one.example",
                "--with-token",
                "--token-store",
                "file",
                "--json",
            ],
        );
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Credential Manager"),
            "{out:?}"
        );
        assert!(!home.path().join("config").exists());
    }
}
