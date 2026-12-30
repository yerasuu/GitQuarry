//! `scripts/deploy/verify-release.sh` with throwaway ssh keys and a temp
//! git repo, the release made by `make-provenance.sh` and `sign-release.sh`:
//! the good release passes, and each way a release can be forged or
//! replayed fails with its own reason before the deploy would touch
//! anything. Nothing here reads the user's `~/.ssh`, agent or git config.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

const SCRIPTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/deploy");
const BASE_IMAGE: &str = "rust@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn tools_available() -> bool {
    [("ssh-keygen", "-?"), ("git", "--version"), ("sh", "-c")]
        .iter()
        .all(|(tool, arg)| Command::new(tool).arg(arg).output().is_ok())
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

struct Fixture {
    dir: TempDir,
    repo: PathBuf,
    signers: PathBuf,
    owner: PathBuf,
    outsider: PathBuf,
}

impl Fixture {
    /// Two keys, only `owner` in the signers list (restricted to the
    /// release namespaces, as `deploy/release-signers` documents), and an
    /// empty repo.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let owner = dir.path().join("owner");
        let outsider = dir.path().join("outsider");
        let signers = dir.path().join("release-signers");
        let repo = dir.path().join("repo");
        let fixture = Fixture {
            dir,
            repo,
            signers,
            owner,
            outsider,
        };
        let owner_pub = fixture.keygen(&fixture.owner);
        fixture.keygen(&fixture.outsider);
        let mut parts = owner_pub.split_whitespace();
        let (kind, key) = (parts.next().unwrap(), parts.next().unwrap());
        std::fs::write(
            &fixture.signers,
            format!("# test signers\nowner@test namespaces=\"git,gitquarry-release-v*\" {kind} {key}\n"),
        )
        .unwrap();
        std::fs::create_dir(&fixture.repo).unwrap();
        fixture.git(&["init", "-q"]);
        fixture
    }

    /// Every tool runs with the temp dir as `HOME`, no git config and no
    /// ssh agent, so the user's keys can't sign or verify anything here.
    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("HOME", self.dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("SSH_AUTH_SOCK")
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, mut cmd: Command) -> Run {
        let out = cmd.output().unwrap();
        Run {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn keygen(&self, path: &Path) -> String {
        let mut cmd = self.command("ssh-keygen");
        cmd.args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
            .arg(path);
        let run = self.run(cmd);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        std::fs::read_to_string(path.with_extension("pub")).unwrap()
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = self.command("git");
        cmd.current_dir(&self.repo)
            .args(["-c", "user.name=release", "-c", "user.email=release@invalid"])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args);
        let run = self.run(cmd);
        assert_eq!(run.code, Some(0), "git {args:?}: {}", run.stderr);
        run.stdout.trim().to_owned()
    }

    /// A commit whose Cargo.lock differs from its parent's; returns its sha.
    fn commit(&self, content: &str) -> String {
        std::fs::write(self.repo.join("Cargo.lock"), content).unwrap();
        self.git(&["add", "Cargo.lock"]);
        self.git(&["commit", "-q", "-m", content]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// An annotated tag at HEAD, ssh-signed with `key` or unsigned.
    fn tag(&self, name: &str, key: Option<&Path>) {
        match key {
            Some(key) => {
                let signing_key = format!("user.signingkey={}", key.display());
                self.git(&[
                    "-c",
                    "gpg.format=ssh",
                    "-c",
                    &signing_key,
                    "tag",
                    "-s",
                    "-m",
                    name,
                    name,
                ]);
            }
            None => {
                self.git(&["tag", "-a", "-m", name, name]);
            }
        }
    }

    fn script(&self, name: &str) -> Command {
        let mut cmd = self.command("sh");
        cmd.arg(format!("{SCRIPTS}/{name}"));
        cmd
    }

    /// A release dir for `tag` holding a binary and the provenance record,
    /// with no sums yet.
    fn build(&self, name: &str, tag: &str) -> PathBuf {
        let release = self.dir.path().join(name);
        std::fs::create_dir(&release).unwrap();
        std::fs::write(release.join("gitquarry"), b"\x7fELF release binary").unwrap();
        let mut cmd = self.script("make-provenance.sh");
        cmd.args(["--tag", tag, "--base-image", BASE_IMAGE, "--rustc", "rustc 1.98.0"])
            .arg("--repo")
            .arg(&self.repo)
            .arg("--out")
            .arg(release.join("provenance.txt"));
        let run = self.run(cmd);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        release
    }

    /// `sign-release.sh` with `key`: writes SHA256SUMS and its signature,
    /// then verifies the result itself.
    fn sign(&self, release: &Path, tag: &str, key: &Path) -> Run {
        let mut cmd = self.script("sign-release.sh");
        cmd.arg("--release-dir")
            .arg(release)
            .args(["--tag", tag])
            .arg("--repo")
            .arg(&self.repo)
            .arg("--key")
            .arg(key)
            .arg("--signers")
            .arg(&self.signers);
        self.run(cmd)
    }

    /// What gq-release.yml publishes: tarballs and `gq-SHA256SUMS`, no
    /// provenance record.
    fn build_gq(&self, name: &str) -> PathBuf {
        let release = self.dir.path().join(name);
        std::fs::create_dir(&release).unwrap();
        for target in ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"] {
            std::fs::write(release.join(format!("gq-1.0.0-{target}.tar.gz")), target).unwrap();
        }
        self.ci_sums(&release, "gq-SHA256SUMS", "./gq-*.tar.gz");
        release
    }

    /// The `Checksums` step of the release workflows, over `globs`.
    fn ci_sums(&self, release: &Path, sums: &str, globs: &str) {
        let mut cmd = self.command("sh");
        cmd.current_dir(release)
            .arg("-c")
            .arg(format!("sha256sum {globs} | sed 's# \\./# #' > {sums}"));
        let run = self.run(cmd);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
    }

    fn sign_gq(&self, release: &Path) -> Run {
        self.gq_script("sign-release.sh", release, &["--key", self.owner.to_str().unwrap()])
    }

    fn verify_gq(&self, release: &Path) -> Run {
        self.gq_script("verify-release.sh", release, &[])
    }

    fn gq_script(&self, script: &str, release: &Path, extra: &[&str]) -> Run {
        let mut cmd = self.script(script);
        cmd.args(["--component", "gq", "--tag", "v1.0.0", "--release-dir"])
            .arg(release)
            .arg("--repo")
            .arg(&self.repo)
            .arg("--signers")
            .arg(&self.signers)
            .args(extra);
        self.run(cmd)
    }

    fn verify(&self, release: &Path, tag: &str) -> Run {
        let mut cmd = self.script("verify-release.sh");
        cmd.arg("--release-dir")
            .arg(release)
            .args(["--tag", tag])
            .arg("--repo")
            .arg(&self.repo)
            .arg("--signers")
            .arg(&self.signers);
        self.run(cmd)
    }
}

fn assert_rejected(run: &Run, reason: &str) {
    assert_eq!(run.code, Some(1), "stdout: {}\nstderr: {}", run.stdout, run.stderr);
    assert!(run.stdout.is_empty(), "{}", run.stdout);
    assert_eq!(run.stderr.lines().count(), 1, "{}", run.stderr);
    assert!(
        run.stderr.starts_with("verify-release: FAIL ") && run.stderr.contains(reason),
        "expected {reason:?}, got {}",
        run.stderr
    );
}

#[test]
fn a_release_signed_by_a_listed_key_is_accepted() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    let commit = f.commit("lock 1");
    f.tag("v1.0.0", Some(&f.owner));
    let release = f.build("release", "v1.0.0");
    let signed = f.sign(&release, "v1.0.0", &f.owner);
    assert_eq!(signed.code, Some(0), "{}", signed.stderr);

    let run = f.verify(&release, "v1.0.0");
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, format!("verify-release: OK v1.0.0 commit {commit}\n"));

    let provenance = std::fs::read_to_string(release.join("provenance.txt")).unwrap();
    assert!(
        provenance.starts_with("format: gitquarry-provenance 1\ntag: v1.0.0\n"),
        "{provenance}"
    );
    assert!(provenance.contains(&format!("commit: {commit}\n")), "{provenance}");
    assert!(
        provenance.contains(&format!("base-image: {BASE_IMAGE}\n")),
        "{provenance}"
    );
    assert!(provenance.contains("rustc: rustc 1.98.0\n"), "{provenance}");
    assert!(provenance.contains("cargo-lock-sha256: "), "{provenance}");
}

#[test]
fn an_unsigned_tag_is_rejected() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    f.commit("lock 1");
    f.tag("v1.0.0", None);
    let release = f.build("release", "v1.0.0");
    // The signer's own check already refuses it.
    assert_eq!(f.sign(&release, "v1.0.0", &f.owner).code, Some(1));
    assert_rejected(&f.verify(&release, "v1.0.0"), "carries no SSH signature");

    f.git(&["tag", "v1.1.0"]);
    let light = f.build("light", "v1.1.0");
    f.sign(&light, "v1.1.0", &f.owner);
    assert_rejected(&f.verify(&light, "v1.1.0"), "not an annotated tag");
}

#[test]
fn a_signer_outside_the_list_is_rejected() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    f.commit("lock 1");
    f.tag("v1.0.0", Some(&f.outsider));
    let release = f.build("tag-by-outsider", "v1.0.0");
    f.sign(&release, "v1.0.0", &f.owner);
    assert_rejected(
        &f.verify(&release, "v1.0.0"),
        "tag v1.0.0 signature is not from a key in the signers list",
    );

    f.commit("lock 2");
    f.tag("v1.1.0", Some(&f.owner));
    let release = f.build("sums-by-outsider", "v1.1.0");
    assert_eq!(f.sign(&release, "v1.1.0", &f.outsider).code, Some(1));
    assert_rejected(
        &f.verify(&release, "v1.1.0"),
        "SHA256SUMS signature is not from a key in the signers list",
    );
}

#[test]
fn an_altered_or_added_file_is_rejected() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    f.commit("lock 1");
    f.tag("v1.0.0", Some(&f.owner));
    let release = f.build("release", "v1.0.0");
    assert_eq!(f.sign(&release, "v1.0.0", &f.owner).code, Some(0));

    let binary = release.join("gitquarry");
    let original = std::fs::read(&binary).unwrap();
    let mut altered = original.clone();
    altered[0] ^= 1;
    std::fs::write(&binary, &altered).unwrap();
    assert_rejected(
        &f.verify(&release, "v1.0.0"),
        "gitquarry does not match its SHA256SUMS entry",
    );

    std::fs::write(&binary, &original).unwrap();
    std::fs::write(release.join("backdoor.so"), b"x").unwrap();
    assert_rejected(
        &f.verify(&release, "v1.0.0"),
        "backdoor.so is in the release dir but not in SHA256SUMS",
    );
}

#[test]
fn a_signature_made_for_another_version_is_rejected() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    f.commit("lock 1");
    f.tag("v1.0.0", Some(&f.owner));
    f.commit("lock 2");
    f.tag("v1.1.0", Some(&f.owner));

    // The genuine v1.0.0 release replayed as v1.1.0.
    let old = f.build("old", "v1.0.0");
    assert_eq!(f.sign(&old, "v1.0.0", &f.owner).code, Some(0));
    assert_rejected(&f.verify(&old, "v1.1.0"), "signed for another version");

    // A v1.1.0 release whose sums carry a signature the owner made in the
    // v1.0.0 namespace: the namespace alone binds it to its version.
    let new = f.build("new", "v1.1.0");
    assert_eq!(f.sign(&new, "v1.1.0", &f.owner).code, Some(0));
    std::fs::remove_file(new.join("SHA256SUMS.sig")).unwrap();
    let mut cmd = f.command("ssh-keygen");
    cmd.args(["-q", "-Y", "sign", "-n", "gitquarry-release-v1.0.0", "-f"])
        .arg(&f.owner)
        .arg(new.join("SHA256SUMS"));
    assert_eq!(f.run(cmd).code, Some(0));
    assert_rejected(&f.verify(&new, "v1.1.0"), "signed for another version");
}

#[test]
fn a_tag_pointing_at_another_commit_than_the_build_is_rejected() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    let tagged = f.commit("lock 1");
    f.tag("v1.0.0", Some(&f.owner));
    let built = f.commit("lock 2");
    let release = f.build("release", "v1.0.0");
    let provenance = release.join("provenance.txt");
    let text = std::fs::read_to_string(&provenance).unwrap().replace(&tagged, &built);
    std::fs::write(&provenance, text).unwrap();
    assert_eq!(f.sign(&release, "v1.0.0", &f.owner).code, Some(1));
    assert_rejected(
        &f.verify(&release, "v1.0.0"),
        &format!("tag v1.0.0 points at {tagged}, provenance records {built}"),
    );
}

#[test]
fn the_server_is_signed_as_ci_published_it_and_without_gq() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    f.commit("lock 1");
    f.tag("v1.0.0", Some(&f.owner));
    let release = f.build("release", "v1.0.0");
    std::fs::write(release.join("a.sbom.spdx.json"), "{}").unwrap();
    // CI's order isn't alphabetical, and the owner adds provenance.txt later.
    f.ci_sums(&release, "SHA256SUMS", "./gitquarry ./a.sbom.spdx.json");

    let gq = release.join("gq-1.0.0-x86_64-unknown-linux-gnu.tar.gz");
    std::fs::write(&gq, b"gq").unwrap();
    let mixed = f.sign(&release, "v1.0.0", &f.owner);
    assert_eq!(mixed.code, Some(1), "{}", mixed.stdout);
    assert!(mixed.stderr.contains("--component gq"), "{}", mixed.stderr);
    assert!(!release.join("SHA256SUMS.sig").exists());

    std::fs::remove_file(&gq).unwrap();
    let signed = f.sign(&release, "v1.0.0", &f.owner);
    assert_eq!(signed.code, Some(0), "{}", signed.stderr);
    assert!(
        signed.stderr.contains("gq-* files are NOT covered"),
        "{}",
        signed.stderr
    );
}

#[test]
fn gq_is_signed_apart_and_its_documented_check_accepts_it() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    f.commit("lock 1");
    f.tag("v1.0.0", Some(&f.owner));
    let gq = f.build_gq("gq");
    let published = std::fs::read(gq.join("gq-SHA256SUMS")).unwrap();
    let signed = f.sign_gq(&gq);
    assert_eq!(signed.code, Some(0), "{}", signed.stderr);
    assert_eq!(std::fs::read(gq.join("gq-SHA256SUMS")).unwrap(), published);
    assert_eq!(f.verify_gq(&gq).code, Some(0));

    // docs/cli.md: what a user without the repo runs.
    let check = |namespace: &str| {
        let mut cmd = f.command("ssh-keygen");
        cmd.args(["-Y", "verify", "-I", "owner@test", "-n", namespace, "-f"])
            .arg(&f.signers)
            .arg("-s")
            .arg(gq.join("gq-SHA256SUMS.sig"))
            .stdin(std::fs::File::open(gq.join("gq-SHA256SUMS")).unwrap());
        f.run(cmd).code
    };
    assert_eq!(check("gitquarry-release-v1.0.0-gq"), Some(0));
    assert_ne!(check("gitquarry-release-v1.0.0"), Some(0));
    assert_ne!(check("gitquarry-release-v1.1.0-gq"), Some(0));

    std::fs::write(gq.join("gq-1.0.0-aarch64-apple-darwin.tar.gz"), b"x").unwrap();
    assert_rejected(&f.verify_gq(&gq), "does not match its gq-SHA256SUMS entry");
}

#[test]
fn an_incomplete_gq_release_is_not_signed() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    f.commit("lock 1");
    f.tag("v1.0.0", Some(&f.owner));

    let refused = |dir: &Path, reason: &str| {
        let run = f.sign_gq(dir);
        assert_eq!(run.code, Some(1), "{}", run.stdout);
        assert!(run.stderr.contains(reason), "expected {reason:?}, got {}", run.stderr);
        assert!(!dir.join("gq-SHA256SUMS.sig").exists());
    };
    let missing = f.build_gq("missing");
    std::fs::remove_file(missing.join("gq-1.0.0-aarch64-apple-darwin.tar.gz")).unwrap();
    refused(&missing, "differs from the files");

    let extra = f.build_gq("extra");
    std::fs::write(extra.join("gq-1.0.0-unlisted.tar.gz"), b"x").unwrap();
    refused(&extra, "differs from the files");

    let no_sums = f.build_gq("no-sums");
    std::fs::remove_file(no_sums.join("gq-SHA256SUMS")).unwrap();
    refused(&no_sums, "gq-SHA256SUMS missing");

    let server = f.build_gq("server");
    std::fs::write(server.join("gitquarry"), b"x").unwrap();
    refused(&server, "is not a gq file");
}

#[test]
fn bad_usage_exits_two_and_checks_nothing() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new();
    let release = f.dir.path().join("release");
    std::fs::create_dir(&release).unwrap();
    for tag in ["", "1.0.0", "v1.0", "v1.0.0;rm", "v1..0.0", "--tag"] {
        let run = f.verify(&release, tag);
        assert_eq!(run.code, Some(2), "{tag:?}: {}", run.stderr);
    }
    let run = f.run(f.script("verify-release.sh"));
    assert_eq!(run.code, Some(2), "{}", run.stderr);
}
