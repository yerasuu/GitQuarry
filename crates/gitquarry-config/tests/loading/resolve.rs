use gitquarry_config::ConfigFile;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const FILE: ConfigFile = ConfigFile {
    env_var: "GQ_CONFIG_TEST_PATH",
    local_name: "app.toml",
    global_name: "global.toml",
};

/// Set only in the re-executed child, naming the file it writes its result to.
const OUT_ENV: &str = "GQ_CONFIG_TEST_OUT";

/// Resolution reads the process's env and cwd, which tests in one binary
/// share, so each case re-runs this test alone in a child process with its
/// own. Outside a child it does nothing.
#[test]
fn resolve_path_in_child() {
    let Some(out) = std::env::var_os(OUT_ENV) else {
        return;
    };
    let resolved = FILE.resolve_path().unwrap();
    std::fs::write(out, resolved.as_os_str().as_encoded_bytes()).unwrap();
}

struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // getcwd and git report the real path; a symlinked TMPDIR would
        // otherwise make every comparison fail.
        let root = dir.path().canonicalize().unwrap();
        Sandbox { _dir: dir, root }
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let path = self.root.join(rel);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn git_repo(&self, rel: &str) -> PathBuf {
        let path = self.dir(rel);
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    fn xdg(&self) -> PathBuf {
        self.root.join("xdg")
    }

    fn resolve(&self, cwd: &Path, env: Option<&str>) -> PathBuf {
        let out = self.root.join("resolved");
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "resolve::resolve_path_in_child", "--test-threads=1"])
            .current_dir(cwd)
            .stdout(Stdio::null())
            .env(OUT_ENV, &out)
            .env("XDG_CONFIG_HOME", self.xdg())
            // Keeps git from finding a repository above the sandbox.
            .env("GIT_CEILING_DIRECTORIES", &self.root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        match env {
            Some(value) => cmd.env(FILE.env_var, value),
            None => cmd.env_remove(FILE.env_var),
        };
        let status = cmd.status().unwrap();
        assert!(status.success());
        PathBuf::from(std::fs::read_to_string(&out).unwrap())
    }
}

fn touch(path: &Path) -> PathBuf {
    std::fs::write(path, "").unwrap();
    path.to_path_buf()
}

#[test]
fn env_var_wins_over_every_file_and_is_made_absolute() {
    let sb = Sandbox::new();
    let repo = sb.git_repo("repo");
    let cwd = sb.dir("repo/sub");
    touch(&repo.join("app.toml"));
    touch(&cwd.join("app.toml"));

    assert_eq!(
        sb.resolve(&cwd, Some("elsewhere/named.toml")),
        cwd.join("elsewhere/named.toml")
    );
    assert_eq!(
        sb.resolve(&cwd, Some("/abs/named.toml")),
        PathBuf::from("/abs/named.toml")
    );
}

#[test]
fn cwd_file_wins_over_git_root_and_user_global() {
    let sb = Sandbox::new();
    let repo = sb.git_repo("repo");
    let cwd = sb.dir("repo/sub");
    touch(&repo.join("app.toml"));
    let expected = touch(&cwd.join("app.toml"));

    assert_eq!(sb.resolve(&cwd, None), expected);
}

#[test]
fn git_root_file_wins_over_user_global() {
    let sb = Sandbox::new();
    let repo = sb.git_repo("repo");
    let cwd = sb.dir("repo/sub");
    let expected = touch(&repo.join("app.toml"));

    assert_eq!(sb.resolve(&cwd, None), expected);
}

#[test]
fn falls_back_to_user_global_whether_or_not_it_exists() {
    let sb = Sandbox::new();
    let repo = sb.git_repo("repo");
    let outside = sb.dir("outside");
    let expected = sb.xdg().join("gitquarry").join("global.toml");

    assert_eq!(sb.resolve(&repo, None), expected);
    assert_eq!(sb.resolve(&outside, None), expected);
}

#[test]
fn a_directory_named_like_the_file_is_not_a_candidate() {
    let sb = Sandbox::new();
    let repo = sb.git_repo("repo");
    sb.dir("repo/app.toml");

    assert_eq!(sb.resolve(&repo, None), sb.xdg().join("gitquarry").join("global.toml"));
}
