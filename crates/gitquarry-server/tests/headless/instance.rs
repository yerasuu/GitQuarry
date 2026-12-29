//! An instance run as its operator would without the web UI: the real binary,
//! its commands and its server, over a config file and a local bucket. The
//! bucket uses the `files` engine, which more than one process can open.

use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::bootstrap;
use gitquarry_test_support::module_process::{free_port, listens};
use gitquarry_test_support::private_file::write_private;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The server derives its key before it serves or fails: seconds of CPU in a
/// debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

pub const PASSPHRASE: &str = "hunter2";

pub struct Instance {
    pub root: PathBuf,
}

impl Instance {
    /// A config for a bucket nobody has initialised, plus `extra` lines.
    pub fn new(root: &Path, extra: &str) -> Self {
        let instance = Instance {
            root: root.to_path_buf(),
        };
        std::fs::create_dir_all(instance.bucket()).unwrap();
        write_private(
            instance.config(),
            format!(
                "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n{extra}",
                instance.bucket().to_string_lossy()
            ),
        )
        .unwrap();
        instance
    }

    pub fn bucket(&self) -> PathBuf {
        self.root.join("bucket")
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("gitquarry.toml")
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gitquarry"));
        command
            .args(args)
            .env("GITQUARRY_CONFIG", self.config())
            .env(
                "GITQUARRY_FEDERATION_CONFIG",
                self.root.join("gitquarry-federation.toml"),
            )
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("NO_COLOR", "1")
            // `--copy` must never reach the clipboard of who runs the tests.
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY");
        command
    }

    /// Runs a command to its end with `stdin` as its input.
    pub fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // One refused before it reads its input has closed the pipe by now.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    /// What a command that must succeed printed on stdout.
    #[track_caller]
    pub fn ok(&self, args: &[&str], stdin: &str) -> String {
        let out = self.run(args, stdin);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// What a command that must fail printed on stderr.
    #[track_caller]
    pub fn refused(&self, args: &[&str], stdin: &str) -> String {
        let out = self.run(args, stdin);
        assert!(
            !out.status.success(),
            "{args:?} succeeded: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{args:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    /// This instance's initialised bucket, opened in the test's own process.
    pub async fn ctx(&self) -> AppContext {
        let backend = gitquarry_test_support::files_backend(&self.bucket());
        let cipher = bootstrap::open_cipher(backend.as_ref(), PASSPHRASE).await.unwrap();
        AppContext {
            bucket: "main".to_string(),
            config_path: self.config(),
            exe_path: env!("CARGO_BIN_EXE_gitquarry").into(),
            backend,
            cipher: Arc::new(cipher),
            ..gitquarry_test_support::ctx(&self.root)
        }
    }
}

/// Generates an ssh key at `path` and returns the path of its public half.
pub fn ssh_key(path: &Path) -> String {
    let generated = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
        .arg(path)
        .status()
        .unwrap();
    assert!(generated.success());
    path.with_extension("pub").to_string_lossy().into_owned()
}

/// The server, killed on drop.
pub struct Server {
    child: Child,
    pub web_port: u16,
    pub ssh_port: u16,
}

impl Server {
    /// Starts it on `web_port` and waits until it listens there and over ssh.
    pub fn start(instance: &Instance, web_port: u16) -> Self {
        Self::start_with(instance, web_port, &[])
    }

    /// [`Self::start`] with `args` added to the command line.
    pub fn start_with(instance: &Instance, web_port: u16, args: &[&str]) -> Self {
        let log = instance.root.join("server.log");
        let ssh_port = free_port();
        let child = instance
            .command(&[
                "--web-bind",
                &format!("127.0.0.1:{web_port}"),
                "--ssh-bind",
                &format!("127.0.0.1:{ssh_port}"),
                "--mirrors-dir",
            ])
            .arg(instance.root.join("server-mirrors"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut server = Server {
            child,
            web_port,
            ssh_port,
        };
        let log = || std::fs::read_to_string(&log).unwrap_or_default();
        let deadline = Instant::now() + STARTUP;
        while !(listens(server.child.id(), web_port) && listens(server.child.id(), ssh_port)) {
            let exited = server.child.try_wait().unwrap();
            assert!(exited.is_none(), "exited at startup:\n{}", log());
            assert!(Instant::now() < deadline, "never listened:\n{}", log());
            std::thread::sleep(Duration::from_millis(100));
        }
        server
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.web_port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
