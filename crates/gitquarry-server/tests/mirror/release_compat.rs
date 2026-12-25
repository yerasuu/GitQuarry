//! `gitquarry release-compat` as the deploy script runs it: stdout and the
//! exit status, nothing else.

use std::process::{Command, Output};

fn release_compat(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("release-compat")
        .args(args)
        // A config the command must not need: it reads only the file.
        .env("GITQUARRY_CONFIG", "/nonexistent/gitquarry.toml")
        .output()
        .unwrap()
}

fn notes(dir: &tempfile::TempDir, text: &str) -> String {
    let path = dir.path().join("v9.9.9.md");
    std::fs::write(&path, text).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn a_valid_declaration_prints_its_value_and_exits_0() {
    let dir = tempfile::tempdir().unwrap();
    for (text, value) in [
        ("# v9.9.9\n\ncompat: rolling\n", "rolling\n"),
        ("# v9.9.9\n\ncompat: stop-the-world\n", "stop-the-world\n"),
    ] {
        let out = release_compat(&[&notes(&dir, text)]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), value);
    }
}

#[test]
fn an_invalid_declaration_exits_1_with_nothing_on_stdout() {
    let dir = tempfile::tempdir().unwrap();
    for text in [
        "# v9.9.9\n\nRange.\n",
        "# v9.9.9\n\ncompat: rolling\ncompat: rolling\n",
        "# v9.9.9\n\ncompat: sometimes\n",
    ] {
        let out = release_compat(&[&notes(&dir, text)]);
        assert_eq!(out.status.code(), Some(1), "{text:?}");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("release-compat: "));
    }
}

#[test]
fn bad_arguments_or_an_unreadable_file_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent.md");
    let first = notes(&dir, "# v9.9.9\n\ncompat: rolling\n");
    for args in [
        vec![],
        vec![missing.to_str().unwrap()],
        vec![first.as_str(), first.as_str()],
    ] {
        let out = release_compat(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty());
    }
}
