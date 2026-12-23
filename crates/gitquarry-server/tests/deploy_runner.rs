//! `deploy/runner/`'s examples against a real sshd on loopback: the restricted
//! key runs `deploy.sh` and opens nothing else. Only dry runs, so nothing is
//! ever deployed.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const SSHD: &str = "/usr/sbin/sshd";
const FORCED: &str = "/opt/gitquarry/scripts/deploy/deploy.sh --config /etc/gitquarry/deploy.conf --from-ssh";

fn example(name: &str) -> String {
    std::fs::read_to_string(Path::new(ROOT).join("deploy/runner").join(name)).unwrap()
}

/// Replaces what must be in the example, so one that drifts from what the
/// test runs fails here.
fn replace(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "{from:?} is not in:\n{text}");
    text.replace(from, to)
}

fn output(cmd: &mut Command) -> (Option<i32>, String) {
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code(), text)
}

/// The option that locks the key down, tested one at a time: with both in
/// place a hole in one would hide behind the other.
#[derive(Clone, Copy, Debug)]
enum Lock {
    AuthorizedKeys,
    SshdConfig,
}

struct Host {
    dir: tempfile::TempDir,
    port: u16,
    user: String,
    sshd: Child,
}

impl Host {
    /// `None` where this machine can't run an sshd as the current user.
    fn start(lock: Lock) -> Option<Self> {
        let tools = [SSHD, "ssh", "ssh-keygen", "sftp", "curl"];
        if tools.iter().any(|tool| Command::new(tool).arg("-V").output().is_err()) {
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for key in ["host_key", "deploy_key"] {
            let (code, text) = output(
                Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
                    .arg(root.join(key)),
            );
            assert_eq!(code, Some(0), "{text}");
        }
        let public = |key: &str| -> String {
            let text = std::fs::read_to_string(root.join(key)).unwrap();
            text.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
        };

        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("active"), "blue\n").unwrap();
        std::fs::write(state.join("blue.tag"), "v1.0.0\n").unwrap();
        let conf = replace(
            &example("deploy.conf.example"),
            "STATE_DIR=/var/lib/gitquarry-deploy\n",
            &format!("STATE_DIR={}\n", state.display()),
        );
        let conf_path = root.join("deploy.conf");
        std::fs::write(&conf_path, conf).unwrap();
        std::fs::set_permissions(&conf_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let forced = format!(
            "{ROOT}/scripts/deploy/deploy.sh --config {}/deploy.conf --from-ssh",
            root.display()
        );

        let key = public("deploy_key.pub");
        let authorized = root.join("authorized_keys");
        let entry = replace(
            &example("authorized_keys.example"),
            "ssh-ed25519 REPLACE_WITH_THE_RUNNERS_PUBLIC_KEY",
            &key,
        );
        let entry = replace(&entry, FORCED, &forced);
        let (_, user) = output(Command::new("id").arg("-un"));
        let user = user.trim().to_owned();
        let block = replace(
            &example("sshd_config.example"),
            "/etc/ssh/authorized_keys.d/gitquarry-deploy",
            authorized.to_str().unwrap(),
        );
        let block = replace(&block, "User gitquarry-deploy", &format!("User {user}"));
        let block = replace(&block, FORCED, &forced);
        let (entry, block) = match lock {
            Lock::AuthorizedKeys => (entry, format!("AuthorizedKeysFile {}\n", authorized.display())),
            Lock::SshdConfig => (format!("{key} no-options\n"), block),
        };
        std::fs::write(&authorized, entry).unwrap();

        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = root.join("sshd_config");
        // StrictModes off because a temp dir's parents are not this user's;
        // PATH because sshd's default one misses tools kept elsewhere.
        std::fs::write(
            &config,
            format!(
                "ListenAddress 127.0.0.1:{port}\nHostKey {}\nPidFile none\nUsePAM no\nStrictModes no\n\
                 PasswordAuthentication no\nKbdInteractiveAuthentication no\nSubsystem sftp internal-sftp\n\
                 SetEnv PATH={}\n{block}",
                root.join("host_key").display(),
                std::env::var("PATH").unwrap(),
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("known_hosts"),
            format!("[127.0.0.1]:{port} {}\n", public("host_key.pub")),
        )
        .unwrap();
        let sshd = Command::new(SSHD)
            .args(["-D", "-e", "-f"])
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(root.join("sshd.log")).unwrap())
            .spawn()
            .unwrap();
        let mut host = Host { dir, port, user, sshd };
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            if host.sshd.try_wait().unwrap().is_some() || Instant::now() > deadline {
                eprintln!("skipped, sshd did not start: {}", host.log());
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Some(host)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("sshd.log")).unwrap_or_default()
    }

    fn run_deploy(&self, args: &[&str]) -> (Option<i32>, String) {
        output(
            Command::new(Path::new(ROOT).join("deploy/runner/run-deploy.sh"))
                .args(args)
                .env("DEPLOY_TARGET", format!("{}@127.0.0.1", self.user))
                .env("DEPLOY_PORT", self.port.to_string())
                .env("DEPLOY_KEY", self.path("deploy_key"))
                .env("DEPLOY_KNOWN_HOSTS", self.path("known_hosts")),
        )
    }

    /// `program` (ssh or sftp) with the deploy key, as someone who stole it
    /// would call it.
    fn stolen_key(&self, program: &str) -> Command {
        let mut cmd = Command::new("timeout");
        cmd.args(["20", program, "-F", "/dev/null", "-i"])
            .arg(self.path("deploy_key"))
            .args([
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-o",
                "BatchMode=yes",
            ])
            .args(["-o", "StrictHostKeyChecking=yes", "-o"])
            .arg(format!("UserKnownHostsFile={}", self.path("known_hosts").display()))
            .args(["-o", &format!("Port={}", self.port)]);
        cmd
    }

    fn target(&self) -> String {
        format!("{}@127.0.0.1", self.user)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.sshd.kill();
        let _ = self.sshd.wait();
    }
}

fn the_key_only_runs_the_deploy_script(lock: Lock) {
    let Some(host) = Host::start(lock) else { return };

    let (code, text) = host.run_deploy(&["v1.1.0", "--approved-by", "alice", "--dry-run"]);
    assert_eq!(code, Some(0), "{lock:?}: {text}\n{}", host.log());
    assert!(
        text.contains("plan for v1.1.0 (rolling), now serving blue on v1.0.0"),
        "{lock:?}: {text}"
    );
    let (code, text) = host.run_deploy(&["v1.1.0;id", "--dry-run"]);
    assert_eq!(code, Some(2), "{lock:?}: {text}");

    let proof = host.path("proof");
    let touch = format!("touch {}", proof.display());
    for command in [None, Some(touch.as_str())] {
        let mut cmd = host.stolen_key("ssh");
        cmd.arg("-T").arg(host.target()).args(command);
        let (code, text) = output(&mut cmd);
        assert_eq!(code, Some(2), "{lock:?} {command:?}: {text}");
        assert!(text.contains("deploy"), "{lock:?} {command:?}: {text}");
    }
    let mut pty = host.stolen_key("ssh");
    pty.arg("-tt").arg(host.target());
    let (code, text) = output(&mut pty);
    assert_ne!(code, Some(0), "{lock:?}: {text}");
    assert!(text.contains("PTY allocation request failed"), "{lock:?}: {text}");
    assert!(!proof.exists(), "{lock:?}: the key ran a command of its own");

    let mut sftp = host.stolen_key("sftp");
    sftp.arg(host.target());
    let (code, text) = output(&mut sftp);
    assert_ne!(code, Some(0), "{lock:?}: sftp opened: {text}");

    // -W asks sshd for a TCP connection from the host: here back to its own
    // port, whose banner would come through.
    let mut forward = host.stolen_key("ssh");
    forward
        .args(["-W", &format!("127.0.0.1:{}", host.port)])
        .arg(host.target());
    let (code, text) = output(&mut forward);
    assert_ne!(code, Some(0), "{lock:?}: {text}");
    assert!(
        text.contains("administratively prohibited"),
        "{lock:?}: the forward was not refused: {text}"
    );
}

#[test]
fn the_authorized_keys_example_opens_no_shell() {
    the_key_only_runs_the_deploy_script(Lock::AuthorizedKeys);
}

#[test]
fn the_sshd_example_opens_no_shell_for_a_key_without_options() {
    the_key_only_runs_the_deploy_script(Lock::SshdConfig);
}

#[test]
fn the_scripts_the_examples_name_are_executable() {
    for script in ["deploy/runner/run-deploy.sh", "scripts/deploy/deploy.sh"] {
        let mode = std::fs::metadata(Path::new(ROOT).join(script))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "{script} is not executable");
    }
}
