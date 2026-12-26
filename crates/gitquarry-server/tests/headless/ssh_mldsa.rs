//! The real server and commands against the system's OpenSSH, with
//! `ssh-mldsa44-ed25519` as user and host key. Skipped (not failed) before
//! OpenSSH 10.6, which doesn't have that type.

use crate::instance::{Instance, Server, ssh_key};
use gitquarry_test_support::Work;
use gitquarry_test_support::module_process::free_port;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const NO_UI: &str = "[web]\nenabled = false\n";
const HYBRID: &str = "ssh-mldsa44-ed25519";

fn openssh_has_the_type() -> bool {
    Command::new("ssh")
        .args(["-Q", "key"])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).lines().any(|name| name == HYBRID))
}

/// An ssh client that knows only the hosts in its own `known_hosts` and
/// refuses any other.
struct Client {
    root: PathBuf,
    key: PathBuf,
    port: u16,
}

impl Client {
    /// Records the server's host key of type `kind`, as `ssh-keyscan` sees it.
    fn pin(&self, kind: &str) -> String {
        let scan = Command::new("ssh-keyscan")
            .args(["-T", "60", "-t", kind, "-p", &self.port.to_string(), "127.0.0.1"])
            .output()
            .unwrap();
        let scanned = String::from_utf8(scan.stdout).unwrap();
        // It also prints the server's banner, as a comment.
        let line = scanned
            .lines()
            .find(|line| line.contains(&format!(" {kind} ")))
            .unwrap();
        std::fs::write(self.root.join("known_hosts"), format!("{line}\n")).unwrap();
        line.to_string()
    }

    fn ssh_command(&self, host_key_types: &str) -> String {
        format!(
            "ssh -vv -F /dev/null -i {} -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes \
             -o StrictHostKeyChecking=yes -o UserKnownHostsFile={} -o GlobalKnownHostsFile=/dev/null \
             -o HostKeyAlgorithms={host_key_types}",
            self.key.display(),
            self.root.join("known_hosts").display(),
        )
    }

    fn git(&self, dir: &Path, host_key_types: &str, args: &[&str]) -> Output {
        Command::new("timeout")
            .args(["300", "git"])
            .args(args)
            .current_dir(dir)
            .env("HOME", &self.root)
            .env("GIT_SSH_COMMAND", self.ssh_command(host_key_types))
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// [`Self::git`], which must succeed, and what ssh logged of it.
    #[track_caller]
    fn git_ok(&self, dir: &Path, host_key_types: &str, args: &[&str]) -> String {
        let out = self.git(dir, host_key_types, args);
        let log = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{args:?}: {log}");
        log
    }

    fn url(&self) -> String {
        format!("ssh://git@127.0.0.1:{}/root/first", self.port)
    }
}

fn hybrid_key(path: &Path) -> String {
    let generated = Command::new("ssh-keygen")
        .args(["-q", "-t", "mldsa44-ed25519", "-N", "", "-C", "test", "-f"])
        .arg(path)
        .status()
        .unwrap();
    assert!(generated.success());
    path.with_extension("pub").to_string_lossy().into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn openssh_pushes_and_clones_with_a_hybrid_user_key_and_host_key() {
    if !openssh_has_the_type() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), NO_UI);
    let key = dir.path().join("hybrid");
    let pubkey = hybrid_key(&key);
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root", "--pubkey-file", &pubkey], "pw");
    let server = Server::start_with(&instance, free_port(), &["--set", "allow_push_create=true"]);
    let client = Client {
        root: dir.path().to_path_buf(),
        key,
        port: server.ssh_port,
    };
    client.pin(HYBRID);

    let work = Work::new().await;
    work.commit(&[("README", "first\n")], "first").await;
    let log = client.git_ok(work.path(), HYBRID, &["push", &client.url(), "HEAD:refs/heads/main"]);
    assert!(log.contains(&format!("kex: host key algorithm: {HYBRID}")), "{log}");
    assert!(log.contains("Server accepts key"), "{log}");
    let announced = log.lines().find(|line| line.contains("server-sig-algs=")).unwrap();
    assert!(
        announced.contains(HYBRID) && !announced.contains("mldsa87"),
        "{announced}"
    );

    client.git_ok(dir.path(), HYBRID, &["clone", "-b", "main", &client.url(), "cloned"]);
    let cloned = std::fs::read_to_string(dir.path().join("cloned/README")).unwrap();
    assert_eq!(cloned, "first\n");

    // Pinned to another host's key, the client leaves before it signs in.
    let known_hosts = dir.path().join("known_hosts");
    let other = std::fs::read_to_string(hybrid_key(&dir.path().join("other"))).unwrap();
    std::fs::write(known_hosts, format!("[127.0.0.1]:{} {other}", server.ssh_port)).unwrap();
    let out = client.git(dir.path(), HYBRID, &["ls-remote", &client.url()]);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{log}");
    assert!(log.contains("Host key verification failed"), "{log}");
}

/// What is in everybody's `known_hosts` has to go on working, whichever way
/// the switch is, and a client that has both types keeps to the one it knows.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_with_the_ed25519_key_in_known_hosts_sees_no_change() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), NO_UI);
    let key = dir.path().join("classic");
    let pubkey = ssh_key(&key);
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root", "--pubkey-file", &pubkey], "pw");

    let mut pinned = None;
    for set in ["ssh.hybrid_host_key=false", "ssh.hybrid_host_key=true"] {
        let server = Server::start_with(
            &instance,
            free_port(),
            &["--set", "allow_push_create=true", "--set", set],
        );
        let client = Client {
            root: dir.path().to_path_buf(),
            key: key.clone(),
            port: server.ssh_port,
        };
        let line = client.pin("ssh-ed25519");
        let host_key = line.split(' ').nth(2).unwrap().to_string();
        assert_eq!(*pinned.get_or_insert(host_key.clone()), host_key, "{set}");

        let work = Work::new().await;
        work.commit(&[("README", set)], set).await;
        let branch = format!("HEAD:refs/heads/{}", set.replace('=', "-"));
        client.git_ok(work.path(), "ssh-ed25519", &["push", &client.url(), &branch]);
        // Added to what is already in it, so OpenSSH's own list.
        let log = client.git_ok(dir.path(), "+ssh-ed25519", &["ls-remote", &client.url()]);
        assert!(log.contains("kex: host key algorithm: ssh-ed25519"), "{log}");

        if openssh_has_the_type() {
            let out = client.git(dir.path(), HYBRID, &["ls-remote", &client.url()]);
            let log = String::from_utf8_lossy(&out.stderr);
            let expected = match set {
                "ssh.hybrid_host_key=false" => "no matching host key type found",
                _ => "Host key verification failed",
            };
            assert!(!out.status.success() && log.contains(expected), "{set}: {log}");
        }
    }
}
