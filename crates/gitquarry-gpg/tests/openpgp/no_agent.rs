//! Checking a key or a signature needs no secret key, so it must leave no
//! `gpg-agent` behind: one started for a scratch keyring outlives it when the
//! keyring is never removed.

use gitquarry_test_support::GpgHome;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// Set for the second run of this binary, whose `gpg` is the wrapper.
const LAB: &str = "GITQUARRY_GPG_LAB";

fn run_gpg(home: &Path, args: &[&str]) -> String {
    let out = Command::new("gpg")
        .arg("--homedir")
        .arg(home)
        .args(["--batch", "--no-tty", "--pinentry-mode", "loopback", "--passphrase", ""])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// A `gpg` that runs the real one and then notes whether an agent answers for
/// the homedir it was given. The notes go to files, since the server clears the
/// environment of its children.
fn write_wrapper(dir: &Path) {
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("gpg"))
        .find(|p| p.is_file())
        .unwrap();
    let script = format!(
        "#!/bin/sh\n\
         '{real}' \"$@\"\n\
         rc=$?\n\
         echo run >>'{dir}/runs'\n\
         if gpg-connect-agent --homedir \"$2\" --no-autostart 'GETINFO pid' /bye 2>/dev/null | grep -q '^OK'; then\n\
         echo \"$2\" >>'{dir}/agents'\n\
         fi\n\
         exit $rc\n",
        real = real.display(),
        dir = dir.display(),
    );
    let path = dir.join("gpg");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn checking_a_key_or_a_signature_starts_no_agent() {
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    let key = GpgHome::new();
    run_gpg(
        key.path(),
        &["--quick-gen-key", "test@example.com", "ed25519", "sign", "never"],
    );
    let lab = tempfile::tempdir().unwrap();
    std::fs::write(
        lab.path().join("key.asc"),
        run_gpg(key.path(), &["--armor", "--export"]),
    )
    .unwrap();
    std::fs::write(lab.path().join("data"), "signed bytes").unwrap();
    let signature = run_gpg(
        key.path(),
        &[
            "--armor",
            "--detach-sign",
            "--output",
            "-",
            &lab.path().join("data").to_string_lossy(),
        ],
    );
    std::fs::write(lab.path().join("data.sig"), signature).unwrap();
    write_wrapper(lab.path());

    let path = std::env::join_paths(
        std::iter::once(lab.path().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "no_agent::check_under_the_wrapper"])
        .env("PATH", path)
        .env(LAB, lab.path())
        .output()
        .unwrap();

    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let runs = std::fs::read_to_string(lab.path().join("runs")).unwrap();
    assert_eq!(runs.lines().count(), 4, "import and list, then import and verify");
    let agents = std::fs::read_to_string(lab.path().join("agents")).unwrap_or_default();
    assert_eq!(agents, "", "an agent was left for these homedirs");
}

/// The half of [`checking_a_key_or_a_signature_starts_no_agent`] that needs the
/// wrapper on `PATH`; does nothing in the normal run.
#[tokio::test]
async fn check_under_the_wrapper() {
    let Some(lab) = std::env::var_os(LAB) else {
        return;
    };
    let lab = Path::new(&lab);
    let key = std::fs::read_to_string(lab.join("key.asc")).unwrap();
    gitquarry_gpg::fingerprint(&key).await.unwrap();
    let signature = std::fs::read_to_string(lab.join("data.sig")).unwrap();
    let data = std::fs::read(lab.join("data")).unwrap();
    assert!(
        gitquarry_gpg::verify_detached_signature(&data, &signature, &[key])
            .await
            .unwrap()
    );
}
