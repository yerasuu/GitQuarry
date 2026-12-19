//! `gitquarry rotate internal-token` run as the real binary.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

fn rotate(args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("rotate")
        .args(args)
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn generate(out: &Path) -> (Output, String) {
    let run = rotate(&["internal-token", "--out", out.to_str().unwrap()]);
    let token = std::fs::read_to_string(out).unwrap_or_default();
    (run, token)
}

#[test]
fn writes_a_private_token_file_and_never_prints_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("token");

    let (run, token) = generate(&out);

    assert_eq!(run.status.code(), Some(0), "{}", text(&run));
    assert_eq!(std::fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o600);
    // 32 bytes as URL-safe base64 without padding.
    assert_eq!(token.len(), 43, "{token:?}");
    assert!(
        token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "{token:?}"
    );
    assert!(!text(&run).contains(&token));
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.contains(&format!("internal_token_previous = \"file:{}\"", out.display())),
        "{stdout}"
    );

    let (_, other) = generate(&dir.path().join("other"));
    assert_ne!(token, other);
}

#[test]
fn an_existing_file_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("token");
    std::fs::write(&out, "keep me").unwrap();

    let (run, kept) = generate(&out);

    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    assert!(text(&run).contains("refusing to overwrite"), "{}", text(&run));
    assert_eq!(kept, "keep me");
}

#[test]
fn bad_arguments_exit_two() {
    for args in [
        &[][..],
        &["internal-token"],
        &["passphrase", "--out", "x"],
        &["internal-token", "--out"],
    ] {
        let run = rotate(args);
        assert_eq!(run.status.code(), Some(2), "{args:?}: {}", text(&run));
    }
}
