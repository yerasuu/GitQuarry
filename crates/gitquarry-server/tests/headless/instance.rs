//! An instance run as its operator would without the web UI: the real binary,
//! its commands and its server, over a config file and a local bucket. The
//! bucket uses the `files` engine, which more than one process can open.

use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::bootstrap;
use gitquarry_test_support::private_file::write_private;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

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
            .env("NO_COLOR", "1");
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
