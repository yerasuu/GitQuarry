//! `gq` with no GitQuarry server to talk to: the tests that also run on macOS
//! and Windows, where the server the rest of the suite starts doesn't. What
//! stands in for one here is [`http::serve`].

mod http;
mod proxy;
mod web_login;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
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

/// Logs in with the token kept in the hosts file, or in Credential Manager on
/// Windows, where the file may not hold it.
fn login(home: &Path, host: &str, token: &str) -> Output {
    let mut child = spawn_login(home, host);
    child.stdin.take().unwrap().write_all(token.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

/// The same, still waiting for the token on its standard input.
fn spawn_login(home: &Path, host: &str) -> Child {
    let mut args = vec!["auth", "login", "--host", host, "--with-token", "--json"];
    if cfg!(not(windows)) {
        args.extend(["--token-store", "file"]);
    }
    command(&[("XDG_CONFIG_HOME", &home.join("config"))], &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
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
fn what_is_not_a_duration_is_refused_before_anything_is_asked() {
    let home = tempfile::tempdir().unwrap();
    // No bare number, no sign, nothing after the minutes, no fraction of one.
    for wrong in ["90", "+1h", "1h30", "1m1h", "0.01h", "1.5h10m", "h", "", "99999999h"] {
        let out = gq(home.path(), &["issue", "time", "add", "-R", "a/b", "1", wrong]);
        assert_eq!(out.status.code(), Some(2), "{wrong}: {out:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("is not a duration"), "{wrong}: {said}");
    }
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
    assert_eq!(temporary_copies(&file), 0, "a copy with tokens was left behind");

    let again = gq(home.path(), &logout);
    let answer: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(answer["logged_out"], false);
}

fn temporary_copies(hosts_file: &Path) -> usize {
    std::fs::read_dir(hosts_file.parent().unwrap())
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().extension().is_some_and(|e| e == "tmp"))
        .count()
}

/// Each rewrites the whole file, so one that read it before another had
/// written it would drop that one's login, or bring back the token it removed.
#[test]
fn logins_and_logouts_of_different_hosts_at_the_same_time_all_last() {
    const EACH: usize = 6;
    let old: Vec<String> = (0..EACH).map(|n| format!("https://old{n}.example")).collect();
    let tables: String = old
        .iter()
        .map(|host| format!("[hosts.\"{host}\"]\ntoken = \"gqpat_old\"\n\n"))
        .collect();
    let (home, file) = hosts_file("config", &tables);
    let new: Vec<String> = (0..EACH).map(|_| whoami_server("gqpat_new")).collect();
    #[cfg(windows)]
    let _credentials: Vec<_> = new
        .iter()
        .map(|host| windows_credentials_stay_on_this_machine::Credential::of(home.path(), host))
        .collect();

    std::thread::scope(|scope| {
        let home = home.path();
        for host in &new {
            scope.spawn(move || {
                let out = login(home, host, "gqpat_new");
                assert!(out.status.success(), "{out:?}");
            });
        }
        for host in &old {
            scope.spawn(move || {
                let out = gq(home, &["auth", "logout", "--host", host, "--json"]);
                assert!(out.status.success(), "{out:?}");
                assert_eq!(json(&out)["logged_out"], true);
            });
        }
    });

    let left = std::fs::read_to_string(&file).unwrap();
    for host in &new {
        assert!(
            left.contains(&format!("[hosts.\"{host}\"]")),
            "{host} is missing: {left}"
        );
    }
    assert!(!left.contains("gqpat_old"), "{left}");
    assert_eq!(temporary_copies(&file), 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for entry in std::fs::read_dir(file.parent().unwrap()).unwrap() {
            let path = entry.unwrap().path();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
    }
}

/// Its name has the process id, which the system gives again to others.
#[test]
fn what_an_interrupted_login_left_is_deleted_and_stops_no_other() {
    let (home, file) = logged_in();
    let host = whoami_server("gqpat_new");
    #[cfg(windows)]
    let _credential = windows_credentials_stay_on_this_machine::Credential::of(home.path(), &host);

    let mut login = spawn_login(home.path(), &host);
    for id in [login.id(), login.id() + 1] {
        abandon_copy(&file, id);
    }
    login.stdin.take().unwrap().write_all(b"gqpat_new").unwrap();
    let out = login.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(temporary_copies(&file), 0);
    let left = std::fs::read_to_string(&file).unwrap();
    assert!(left.contains(&host) && left.contains("gqpat_one"), "{left}");
}

/// The login it is from may not have got as far as the hosts file.
#[test]
fn logout_deletes_what_an_interrupted_login_left_even_if_not_logged_in() {
    let (home, file) = logged_in();
    abandon_copy(&file, 1);
    let out = gq(
        home.path(),
        &["auth", "logout", "--host", "https://three.example", "--json"],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(json(&out)["logged_out"], false);
    assert_eq!(temporary_copies(&file), 0);
}

fn abandon_copy(hosts_file: &Path, process: u32) {
    let copy = hosts_file.with_file_name(format!(".hosts.toml.{process}.tmp"));
    std::fs::write(copy, "[hosts.\"https://git.example\"]\ntoken = \"gqpat_left\"\n").unwrap();
}

/// As a `gq` at the keyring's unlock prompt would, for as long as nobody
/// answers it.
#[test]
fn a_login_or_logout_gives_up_on_another_that_never_ends() {
    let (home, file) = logged_in();
    let before = std::fs::read_to_string(&file).unwrap();
    let lock = std::fs::File::create(file.with_file_name(".credentials.lock")).unwrap();
    lock.lock().unwrap();
    let host = whoami_server("gqpat_new");

    let mut login = spawn_login(home.path(), &host);
    login.stdin.take().unwrap().write_all(b"gqpat_new").unwrap();
    let logout = command(
        &[("XDG_CONFIG_HOME", &home.path().join("config"))],
        &["auth", "logout", "--host", "https://one.example", "--json"],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();

    let mut both = [login, logout];
    let deadline = Instant::now() + Duration::from_secs(90);
    while both.iter_mut().any(|child| child.try_wait().unwrap().is_none()) {
        if Instant::now() >= deadline {
            // Before the lock is released, or they would go on and store the token.
            both.iter_mut().for_each(|child| child.kill().unwrap());
            panic!("one still waits");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for child in both {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let error = &json(&out)["error"];
        assert_eq!(error["code"], "config");
        assert!(error["message"].as_str().unwrap().contains("another gq"), "{error}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
}

#[test]
fn a_logout_with_nothing_stored_creates_nothing() {
    let home = tempfile::tempdir().unwrap();
    let out = gq(
        home.path(),
        &["auth", "logout", "--host", "https://one.example", "--json"],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(json(&out)["logged_out"], false);
    assert!(!home.path().join("config").exists());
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

    /// Deletes the credential also when the test fails.
    pub struct Credential(keyring::Entry);

    impl Credential {
        /// The one `gq` uses for `host` with its configuration under `home`,
        /// opened with the library's default persistence.
        pub fn of(home: &Path, host: &str) -> Credential {
            let hosts_file = home.join("config").join("gq").join("hosts.toml");
            let name = format!("{host} ({})", hosts_file.display());
            Credential(keyring::Entry::new("gq", &name).unwrap())
        }

        /// Its persistence and token; `None` when there is no such credential.
        fn state(&self) -> Option<(String, String)> {
            let found = self.0.inner.get_attributes().and_then(|mut attributes| {
                let persistence = attributes.remove("persistence").unwrap();
                Ok((persistence, self.0.get_password()?))
            });
            match found {
                Ok(state) => Some(state),
                Err(keyring::Error::NoEntry) => None,
                Err(e) => panic!("{e}"),
            }
        }

        /// The first state that isn't `expected` in the next half second.
        /// Windows shows a change and then undoes it while other processes
        /// write credentials, so one look isn't enough.
        fn strays_from(&self, expected: Option<(&str, &str)>) -> Option<String> {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(500) {
                let state = self.state();
                if state.as_ref().map(|(kept, token)| (kept.as_str(), token.as_str())) != expected {
                    return Some(format!("{state:?} after {:?}", start.elapsed()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        }

        /// Deletes it until it stays deleted. Gives up quietly after a while, as
        /// it also runs when a test has failed.
        fn clear(&self) {
            for _ in 0..20 {
                let _ = self.0.delete_credential();
                if self.strays_from(None).is_none() {
                    return;
                }
            }
        }

        /// Stores `token` as an earlier `gq` did, long enough ago for Windows
        /// to have settled on it.
        #[track_caller]
        fn store_roaming(&self, token: &str) {
            for _ in 0..20 {
                // Never over another one: Windows would keep both.
                self.clear();
                self.0.set_password(token).unwrap();
                if self.strays_from(Some(("Enterprise", token))).is_none() {
                    return;
                }
            }
            panic!("Windows doesn't keep a roaming credential");
        }

        /// Fails unless it holds `token` and stays on this machine.
        #[track_caller]
        fn assert_local(&self, token: &str, gq: &Output) {
            if let Some(stray) = self.strays_from(Some(("Local", token))) {
                panic!("{stray}, after {gq:?}");
            }
        }

        #[track_caller]
        fn assert_gone(&self, gq: &Output) {
            if let Some(stray) = self.strays_from(None) {
                panic!("{stray}, after {gq:?}");
            }
        }
    }

    impl Drop for Credential {
        fn drop(&mut self) {
            self.clear();
        }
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
        credential.assert_gone(&out);
    }

    #[test]
    fn reading_a_roaming_one_uses_it_and_makes_it_local() {
        let home = tempfile::tempdir().unwrap();
        let host = whoami_server("gqpat_old");
        write_hosts(home.path(), &host);
        let credential = Credential::of(home.path(), &host);
        credential.store_roaming("gqpat_old");

        for _ in 0..2 {
            let out = gq(home.path(), &["auth", "status", "--json"]);
            assert!(out.status.success(), "{out:?}");
            credential.assert_local("gqpat_old", &out);
        }
    }

    #[test]
    fn login_replaces_a_roaming_one() {
        let home = tempfile::tempdir().unwrap();
        let host = whoami_server("gqpat_new");
        write_hosts(home.path(), &host);
        let credential = Credential::of(home.path(), &host);

        for _ in 0..3 {
            credential.store_roaming("gqpat_old");

            let out = login(home.path(), &host, "gqpat_new");
            assert!(out.status.success(), "{out:?}");
            credential.assert_local("gqpat_new", &out);
        }
    }

    #[test]
    fn logout_deletes_a_roaming_one() {
        logout_of_a_roaming_one();
    }

    fn logout_of_a_roaming_one() {
        let home = tempfile::tempdir().unwrap();
        let host = "https://one.example";
        write_hosts(home.path(), host);
        let credential = Credential::of(home.path(), host);
        credential.store_roaming("gqpat_old");

        let out = gq(home.path(), &["auth", "logout", "--json"]);
        assert!(out.status.success(), "{out:?}");
        credential.assert_gone(&out);
    }

    /// Windows loses updates when several processes write credentials, even
    /// different ones: a logout then said it was done with the token stored.
    #[test]
    fn logouts_at_the_same_time_all_delete_theirs() {
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| (0..3).for_each(|_| logout_of_a_roaming_one()));
            }
        });
    }

    #[test]
    fn logins_to_one_host_at_the_same_time_leave_the_token_of_one() {
        let home = tempfile::tempdir().unwrap();
        // The part of the token that both have in common.
        let host = whoami_server("gqpat_new");
        let credential = Credential::of(home.path(), &host);
        std::thread::scope(|scope| {
            for token in ["gqpat_new1", "gqpat_new2"] {
                let (home, host) = (home.path(), &host);
                scope.spawn(move || {
                    let out = login(home, host, token);
                    assert!(out.status.success(), "{out:?}");
                });
            }
        });
        let (_, token) = credential.state().unwrap();
        assert!(["gqpat_new1", "gqpat_new2"].contains(&token.as_str()), "{token}");
        assert_eq!(credential.strays_from(Some(("Local", &token))), None);
    }
}
