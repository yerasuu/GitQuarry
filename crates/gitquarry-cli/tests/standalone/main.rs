//! `gq` with no GitQuarry server to talk to: the tests that also run on macOS
//! and Windows, where the server the rest of the suite starts doesn't. What
//! stands in for one here is [`http::serve`].

mod http;
mod proxy;
mod web_login;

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
    command(folders, args).output().unwrap()
}

fn command(folders: &[(&str, &Path)], args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gq"));
    command.args(args).env_clear().envs(folders.iter().copied());
    // Windows' own libraries don't load without it.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

/// The one JSON document `out` holds on its standard output.
fn json(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("not one JSON document ({e}): {out:?}"))
}

/// A hosts file with a token for each of two servers.
fn logged_in() -> (TempDir, PathBuf) {
    logged_in_under("config")
}

/// The same with the hosts file under `base` of the temporary home.
fn logged_in_under(base: &str) -> (TempDir, PathBuf) {
    hosts_file(
        base,
        "default = \"https://one.example\"\n\n\
         [hosts.\"https://one.example\"]\ntoken = \"gqpat_one\"\nuser = \"alice\"\n\n\
         [hosts.\"https://two.example\"]\ntoken = \"gqpat_two\"\nuser = \"alice\"\n",
    )
}

/// A private hosts file that says `content`, under `base` of a temporary home.
fn hosts_file(base: &str, content: &str) -> (TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(base).join("gq");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hosts.toml");
    std::fs::write(&file, content).unwrap();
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

#[cfg(unix)]
#[test]
fn a_hosts_file_others_can_read_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let (home, file) = logged_in();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

    let out = gq(home.path(), &["auth", "status", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(json(&out)["error"]["code"], "config");
    assert!(String::from_utf8_lossy(&out.stderr).contains("chmod 600"), "{out:?}");
}

/// The parser quotes the line it stops at, which here is a token's.
#[test]
fn a_broken_hosts_file_is_reported_without_its_tokens() {
    for token in ["\"hunter2-marker", "8675309"] {
        let content = format!("[hosts.\"https://git.example\"]\ntoken = {token}\n");
        let (home, _file) = hosts_file("config", &content);

        let out = gq(home.path(), &["auth", "status", "--json"]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(json(&out)["error"]["code"], "config");
        let printed = format!("{out:?}");
        assert!(!printed.contains(token.trim_matches('"')), "{printed}");
        assert!(printed.contains("line 2"), "{printed}");
    }
}

#[test]
fn an_entry_with_a_token_that_says_keyring_is_refused_without_printing_it() {
    let (home, _file) = hosts_file(
        "config",
        "default = \"https://git.example\"\n\n\
         [hosts.\"https://git.example\"]\nstore = \"keyring\"\ntoken = \"hunter2-marker\"\n",
    );

    let out = gq(home.path(), &["auth", "status", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(json(&out)["error"]["code"], "config");
    assert!(!format!("{out:?}").contains("hunter2-marker"), "{out:?}");
}

#[test]
fn completion_prints_a_script() {
    let home = tempfile::tempdir().unwrap();
    let out = gq(home.path(), &["completion", "bash"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("gq"), "{out:?}");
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

/// Against the real Credential Manager. Each credential is named after a
/// temporary hosts file, so the developer's own are never touched.
#[cfg(windows)]
mod windows_credentials_stay_on_this_machine {
    use super::*;
    use std::io::Write;
    use std::process::Stdio;
    use std::time::Duration;

    /// Deletes the credential also when the test fails.
    struct Credential(keyring::Entry);

    impl Credential {
        /// The one `gq` uses for `host` with its configuration under `home`,
        /// opened with the library's default persistence.
        fn of(home: &Path, host: &str) -> Credential {
            let hosts_file = home.join("config").join("gq").join("hosts.toml");
            let name = format!("{host} ({})", hosts_file.display());
            Credential(keyring::Entry::new("gq", &name).unwrap())
        }

        fn persistence(&self) -> String {
            self.0.inner.get_attributes().unwrap()["persistence"].clone()
        }

        /// Fails unless it holds `token` and stays on this machine. Says what
        /// is there now and a second later, which tells a credential that was
        /// left as it was from one Windows still had to change.
        #[track_caller]
        fn assert_local(&self, token: &str, gq: &Output) {
            let state = || (self.persistence(), self.0.get_password().unwrap());
            let now = state();
            if now != ("Local".to_string(), token.to_string()) {
                std::thread::sleep(Duration::from_secs(1));
                panic!("{now:?}, and a second later {:?}, after {gq:?}", state());
            }
        }
    }

    impl Drop for Credential {
        fn drop(&mut self) {
            let _ = self.0.delete_credential();
        }
    }

    /// A server that answers every request as `/whoami` would for `token`,
    /// and 401 when it is sent any other.
    fn whoami_server(token: &'static str) -> String {
        http::serve(move |head| {
            if head.contains(token) {
                ("200 OK", r#"{"user":{"username":"alice"},"token":{}}"#.to_string())
            } else {
                ("401 Unauthorized", "{}".to_string())
            }
        })
    }

    fn login(home: &Path, host: &str, token: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_gq"))
            .args(["auth", "login", "--host", host, "--with-token", "--json"])
            .env_clear()
            .env("XDG_CONFIG_HOME", home.join("config"))
            .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(token.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }

    /// The hosts file a login that stored its token as `credential` left.
    fn write_hosts(home: &Path, host: &str) {
        let dir = home.join("config").join("gq");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("hosts.toml"),
            format!("default = \"{host}\"\n\n[hosts.\"{host}\"]\nstore = \"keyring\"\n"),
        )
        .unwrap();
    }

    #[test]
    fn login_stores_one_that_does_not_roam_and_logout_deletes_it() {
        let home = tempfile::tempdir().unwrap();
        let host = whoami_server("gqpat_new");
        let credential = Credential::of(home.path(), &host);

        let out = login(home.path(), &host, "gqpat_new");
        assert!(out.status.success(), "{out:?}");
        credential.assert_local("gqpat_new", &out);
        let out = gq(home.path(), &["auth", "status", "--json"]);
        assert!(out.status.success(), "{out:?}");

        let out = gq(home.path(), &["auth", "logout", "--json"]);
        assert!(out.status.success(), "{out:?}");
        assert!(matches!(credential.0.get_password(), Err(keyring::Error::NoEntry)));
    }

    #[test]
    fn reading_a_roaming_one_uses_it_and_makes_it_local() {
        let home = tempfile::tempdir().unwrap();
        let host = whoami_server("gqpat_old");
        write_hosts(home.path(), &host);
        let credential = Credential::of(home.path(), &host);
        credential.0.set_password("gqpat_old").unwrap();
        assert_eq!(credential.persistence(), "Enterprise");

        for _ in 0..2 {
            let out = gq(home.path(), &["auth", "status", "--json"]);
            assert!(out.status.success(), "{out:?}");
            credential.assert_local("gqpat_old", &out);
        }
    }

    /// Several times: Windows was once seen to leave the credential roaming.
    #[test]
    fn login_replaces_a_roaming_one() {
        let home = tempfile::tempdir().unwrap();
        let host = whoami_server("gqpat_new");
        write_hosts(home.path(), &host);
        let credential = Credential::of(home.path(), &host);

        for _ in 0..10 {
            let _ = credential.0.delete_credential();
            credential.0.set_password("gqpat_old").unwrap();
            assert_eq!(credential.persistence(), "Enterprise");

            let out = login(home.path(), &host, "gqpat_new");
            assert!(out.status.success(), "{out:?}");
            credential.assert_local("gqpat_new", &out);
        }
    }

    #[test]
    fn logout_deletes_a_roaming_one() {
        let home = tempfile::tempdir().unwrap();
        let host = "https://one.example";
        write_hosts(home.path(), host);
        let credential = Credential::of(home.path(), host);
        credential.0.set_password("gqpat_old").unwrap();

        let out = gq(home.path(), &["auth", "logout", "--json"]);
        assert!(out.status.success(), "{out:?}");
        assert!(matches!(credential.0.get_password(), Err(keyring::Error::NoEntry)));
    }
}
