//! `scripts/check-practices.sh` over the manifest of a workspace member.

use std::path::Path;
use std::process::Command;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/check-practices.sh");

/// Whether the script passes a repository whose one member has `manifest`, and
/// what it says.
fn check(manifest: &str) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let member = dir.path().join("crates/one");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(member.join("Cargo.toml"), manifest).unwrap();
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "."]);
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    git(
        dir.path(),
        &[&identity[..], &["commit", "-q", "--no-gpg-sign", "-m", "member"]].concat(),
    );

    let out = Command::new("bash")
        .arg(SCRIPT)
        .arg("--all")
        .current_dir(dir.path())
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
}

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git").args(args).current_dir(dir).status().unwrap();
    assert!(done.success(), "git {args:?}");
}

#[test]
fn a_member_that_inherits_its_dependencies_passes() {
    let (passed, said) = check(
        r#"[package]
name = "one"
version = "1.0.0"

[dependencies]
serde = { workspace = true }
tokio.workspace = true
russh = { workspace = true, features = [
    "aws-lc-rs",
] }

[dev-dependencies.toml]
workspace = true
features = ["parse"]

[[bin]]
name = "one"
path = "src/main.rs"

[features]
default = []
"#,
    );

    assert!(passed, "{said}");
}

#[test]
fn a_member_that_declares_where_a_dependency_comes_from_is_refused() {
    for own in [
        "[dependencies]\nserde = \"1\"\n",
        "[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n",
        "[dev-dependencies]\ntwo = { path = \"../two\" }\n",
        "[build-dependencies]\ntwo = { git = \"https://example.com/two\" }\n",
        "[target.'cfg(unix)'.dependencies]\nrustix = \"1\"\n",
        "[dependencies]\nserde.version = \"1\"\n",
        "[dependencies.serde]\nversion = \"1\"\n",
        "[target.'cfg(unix)'.dev-dependencies.serde]\npath = \"../serde\"\n",
    ] {
        let (passed, said) = check(own);

        assert!(!passed, "passed:\n{own}");
        assert!(
            said.contains("dependency-outside-workspace): crates/one/Cargo.toml:2"),
            "{own}\n{said}"
        );
    }
}
